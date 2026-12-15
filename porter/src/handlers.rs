use crate::app_state::AppState;
use crate::config::Config;
use crate::content_encoding::entry_response;
use crate::inline_owt_referenced_models;
use crate::model_bundles;
use crate::tiles3d;
use crate::utils::{get_package_tileset, read_error_status, sniff_content_type};
use crate::vector_tiles;
use anyhow::Result;
use axum::http::{HeaderMap, HeaderValue, Method, header};
use axum::response::{IntoResponse, Response};
use axum::{Json, extract::Path, extract::Query, extract::State, http::StatusCode};
use iri_string::types::{UriAbsoluteStr, UriReferenceStr};
use metrics::counter;
use serde::{Deserialize, Serialize};

#[derive(Serialize)]
pub struct LayerItemEndpoint {
    r#type: String,
    uri: String,
    // Tells apart endpoints of the same type, like a layer's class rasters
    #[serde(skip_serializing_if = "Option::is_none")]
    name: Option<String>,
}

/// Where a layer's model bundles are: for each cell at `level`,
/// `{face}/{level}/{col}/{row}.models` beside its GeoJSON content
#[derive(Serialize)]
pub struct ModelBundles {
    level: i32,
}

/// Where a layer has data, as its config says: S2 cells, and the level of
/// the cells its content packages are
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Coverage {
    tokens: Vec<String>,
    package_level: i32,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerItem {
    id: String,
    description: String,
    /// The packages' source layer, as Group/Layer, for vector layers
    #[serde(skip_serializing_if = "Option::is_none")]
    source_layer: Option<String>,
    /// VECTOR or MESH, or OVERLAY for an overlay
    content_type: &'static str,
    /// The instance of a template the layer is from, if any
    #[serde(skip_serializing_if = "Option::is_none")]
    instance: Option<String>,
    /// Bundles of the models its points place, for layers that serve them
    #[serde(skip_serializing_if = "Option::is_none")]
    model_bundles: Option<ModelBundles>,
    /// Where it has data, for layers (not overlays)
    #[serde(skip_serializing_if = "Option::is_none")]
    coverage: Option<Coverage>,
    endpoints: Vec<LayerItemEndpoint>,
}

#[derive(Serialize)]
pub struct ListLayerItems {
    items: Vec<LayerItem>,
}

pub async fn get_layers(
    State(app_state): State<AppState>,
) -> Result<Json<ListLayerItems>, StatusCode> {
    let (layers, overlays) = app_state
        .get_layers_and_overlays()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let public_url = |path: &str| {
        app_state
            .config
            .public_url(path)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    };

    let mut items: Vec<LayerItem> = layers
        .iter()
        .map(|layer| -> Result<LayerItem, StatusCode> {
            let mut endpoints = vec![];

            endpoints.push(LayerItemEndpoint {
                name: None,
                r#type: "3d_tiles".to_string(),
                uri: public_url(&layer.id)?,
            });

            if layer.elevation_raster_content.is_some() {
                endpoints.push(LayerItemEndpoint {
                    name: None,
                    r#type: "elevation_mapzen_terrarium_rgb_png".to_string(),
                    uri: public_url(&format!("terrarium/{}", layer.id,))?,
                });
            }

            if layer.imagery_raster_content.is_some() {
                endpoints.push(LayerItemEndpoint {
                    name: None,
                    r#type: "imagery_wmts_simple_jpg".to_string(),
                    uri: public_url(&format!("wmts/{}", layer.id,))?,
                });
            }

            for name in layer.class_rasters.keys() {
                let hash = layer
                    .class_raster_hash(name)
                    .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
                endpoints.push(LayerItemEndpoint {
                    name: Some(name.clone()),
                    r#type: "classes_wmts_simple_png".to_string(),
                    uri: public_url(&format!("wmts/{}/{name}/{hash}", layer.id))?,
                });
            }

            if layer.source_s2_content_extension == "geojson" {
                endpoints.push(LayerItemEndpoint {
                    name: None,
                    r#type: "ogc_api_features".to_string(),
                    uri: public_url(&format!("features/collections/{}/items", layer.id,))?,
                });
            }

            if let Some(path) = vector_tiles::Archive::path_of(layer) {
                endpoints.push(LayerItemEndpoint {
                    name: None,
                    r#type: "features_pmtiles_mvt".to_string(),
                    uri: public_url(&path)?,
                });
            }

            Ok(LayerItem {
                id: layer.id.clone(),
                description: layer.description.clone().unwrap_or_default(),
                source_layer: layer.source_layer(),
                content_type: layer.content_type(),
                instance: layer.instance.clone(),
                model_bundles: layer.model_bundle_level.map(|level| ModelBundles { level }),
                coverage: Some(Coverage {
                    tokens: layer.source_s2_content_coverage_tokens.clone(),
                    package_level: layer.source_s2_content_package_level,
                }),
                endpoints,
            })
        })
        .collect::<Result<Vec<LayerItem>, StatusCode>>()?;
    for overlay in overlays {
        // Its tiles with names as its sources have them, then in each of
        // its languages
        let languages = overlay.languages.keys().map(Some);
        let endpoints = std::iter::once(None)
            .chain(languages)
            .map(|language| {
                let path = match language {
                    Some(language) => format!("{}/{language}", overlay.path()),
                    None => overlay.path(),
                };
                Ok(LayerItemEndpoint {
                    name: language.cloned(),
                    r#type: "overlay_wmts_simple_png".to_string(),
                    uri: public_url(&path)?,
                })
            })
            .collect::<Result<Vec<_>, StatusCode>>()?;
        items.push(LayerItem {
            id: overlay.id.clone(),
            description: overlay.description.clone().unwrap_or_default(),
            source_layer: None,
            content_type: "OVERLAY",
            instance: None,
            model_bundles: None,
            coverage: None,
            endpoints,
        });
    }
    items.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(Json(ListLayerItems { items }))
}

pub async fn get_root_tileset(
    State(app_state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<tiles3d::Tileset>, StatusCode> {
    let layer_def = app_state
        .get_layer_definition(&id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let heights = app_state
        .cell_heights(&layer_def, layer_def.face_cells())
        .await?;
    let tileset = layer_def.root_tileset(&heights);
    Ok(Json(tileset))
}

#[derive(Deserialize)]
pub struct GetRootTilesetTopNodePaths {
    pub id: String,
}

pub async fn get_root_tileset_top_node(
    State(app_state): State<AppState>,
    Path(paths): Path<GetRootTilesetTopNodePaths>,
) -> Result<Json<tiles3d::Tileset>, StatusCode> {
    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let heights = app_state
        .cell_heights(&layer_def, layer_def.face_cells())
        .await?;
    let tileset = layer_def.synthesize_s2_root(&heights);
    Ok(Json(tileset))
}

#[derive(Deserialize)]
pub struct GetChildTilesetPaths {
    pub id: String,
    pub face: u8,
    pub level: i32,
    pub col: i32,
    pub row: String,
}

pub async fn get_child_tileset(
    State(app_state): State<AppState>,
    Path(paths): Path<GetChildTilesetPaths>,
) -> Result<Json<tiles3d::Tileset>, StatusCode> {
    let row: i32 = paths
        .row
        .strip_suffix(".json")
        .ok_or(StatusCode::NOT_FOUND)?
        .parse()
        .map_err(|_| StatusCode::NOT_FOUND)?;
    if !crate::s2_utils::is_valid_cell(paths.face, paths.level, paths.col, row) {
        return Err(StatusCode::NOT_FOUND);
    }

    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    // From the package level down, tiles are the packages' own, at c/{token}/
    if !layer_def.builds_tile(paths.level) {
        return Err(StatusCode::NOT_FOUND);
    }

    // The client will soon ask for content from the packages under this tile.
    // Open their archives now, so those requests don't wait for the archive
    // index.
    for archive_uri in layer_def.packages_to_prefetch(paths.face, paths.level, paths.col, row) {
        let resource_loader = app_state.resource_loader.clone();
        counter!("porter_archive_prefetches_total").increment(1);
        tokio::spawn(async move {
            let Ok(uri) = UriAbsoluteStr::new(&archive_uri) else {
                return;
            };
            if let Err(e) = resource_loader.open_archive_async(uri).await {
                tracing::debug!("Could not prefetch archive {}: {:?}", archive_uri, e);
            }
        });
    }

    if let Some(options) = layer_def.inline_owt_referenced_models()
        && let Some(tileset) = inline_owt_referenced_models::tileset(
            &app_state,
            &layer_def,
            options,
            paths.face,
            paths.level,
            paths.col,
            row,
        )
        .await?
    {
        return Ok(Json(tileset));
    }

    let cells = layer_def.cells_for_heights(paths.face, paths.level, paths.col, row);
    let heights = app_state.cell_heights(&layer_def, cells).await?;
    let tileset = layer_def.synthesize_tileset(paths.face, paths.level, paths.col, row, &heights);
    Ok(Json(tileset))
}

#[derive(Deserialize)]
pub struct GetContentToplevelPaths {
    pub id: String,
    pub token: String,
}

/// A package's own tile for its cell, from which the package's tiles are
/// served as they are
pub async fn get_content_toplevel(
    State(app_state): State<AppState>,
    Path(paths): Path<GetContentToplevelPaths>,
) -> Result<Response, StatusCode> {
    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let content_root = layer_def
        .package_tileset_uri(&paths.token)
        .ok_or(StatusCode::NOT_FOUND)?;
    let uri = UriAbsoluteStr::new(&content_root).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let cell = s2::cellid::CellID::from_token(&paths.token);

    let tileset = get_package_tileset(app_state.resource_loader.clone(), uri, cell)
        .await
        .map_err(|e| match e.downcast_ref::<resource_io::Error>() {
            Some(e) => read_error_status(e),
            // The package's tileset JSON isn't a tileset
            None => {
                tracing::warn!("Package tileset {content_root} failed: {e:#}");
                StatusCode::BAD_GATEWAY
            }
        })?;
    let Some(tileset) = tileset else {
        return stand_in_package_tileset(&app_state, &layer_def, cell).await;
    };
    // The package says its features' properties schema is beside its
    // archive, which isn't served: point it at the layer's
    let mut tileset = tileset;
    if layer_def.properties_schema.is_some()
        && let Some(uri) = tileset
            .root_property
            .other
            .get_mut("metadata")
            .and_then(|m| m.pointer_mut("/extensions/MAXAR_content_geojson/propertiesSchemaUri"))
    {
        *uri = serde_json::json!("../../properties.schema.json");
    }
    counter!("porter_package_tilesets_total").increment(1);

    Ok(Json(tileset).into_response())
}

/// For a package that isn't there (see
/// `LayerDefinition::stand_in_package_tileset`). Cached as briefly as a 404,
/// so a package added later is served soon.
async fn stand_in_package_tileset(
    app_state: &AppState,
    layer_def: &crate::layer_definition::LayerDefinition,
    cell: s2::cellid::CellID,
) -> Result<Response, StatusCode> {
    let heights = app_state.cell_heights(layer_def, vec![cell]).await?;
    let base_globe_has_tile = match &layer_def.base_globe_terrain_uri {
        Some(base_globe_uri) => app_state
            .base_globe_heights
            .has_tile(base_globe_uri, cell)
            .await
            .map_err(|e| {
                tracing::warn!("Base globe {base_globe_uri} failed: {e:#}");
                StatusCode::BAD_GATEWAY
            })?,
        None => false,
    };
    counter!("porter_package_stand_ins_total").increment(1);
    let tileset = layer_def.stand_in_package_tileset(cell, &heights, base_globe_has_tile);
    Ok((
        [(header::CACHE_CONTROL, "public, max-age=60")],
        Json(tileset),
    )
        .into_response())
}

#[derive(Deserialize)]
pub struct GetPropertiesSchemaPaths {
    pub id: String,
    // Busts caches when the layer changes. Not checked.
    #[allow(dead_code)]
    pub hash: String,
}

/// A GeoJSON layer's features' properties schema, where its tileset
/// metadata's `propertiesSchemaUri` points
pub async fn get_properties_schema(
    State(app_state): State<AppState>,
    Path(paths): Path<GetPropertiesSchemaPaths>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    layer_def
        .properties_schema
        .clone()
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
pub struct GetContentPayloadPaths {
    pub id: String,
    pub token: String,
    pub rest: String,
}

// ..this is where content transform pipeline would run
// ..if there is no transform, we can just reframe deflated compressed entry from 3tz, or zstd
// note that means we probably want some helper on resource loader to get the compressed content and method
// TODO: If level < content level, read from one of the bg terrain files
pub async fn get_content_payload(
    State(app_state): State<AppState>,
    Path(paths): Path<GetContentPayloadPaths>,
    request_headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let content_root = layer_def
        .package_tileset_uri(&paths.token)
        .ok_or(StatusCode::NOT_FOUND)?;
    let root = UriAbsoluteStr::new(&content_root).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    let resolved = resolve_content_uri(root, &paths.rest).ok_or(StatusCode::NOT_FOUND)?;

    // Every model a cell's points place, in one response
    if layer_def.model_bundle_level.is_some() && model_bundles::is_bundle(&paths.rest) {
        let bytes =
            model_bundles::bundle(&app_state, &layer_def, &paths.token, root, &paths.rest).await?;
        let mut headers = HeaderMap::new();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/zip"),
        );
        // Its entries are compressed already: not again
        headers.insert(
            header::CONTENT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        return Ok((headers, bytes).into_response());
    }

    if let Some(options) = layer_def.inline_owt_referenced_models()
        && inline_owt_referenced_models::transforms_payload(&paths.rest)
    {
        let bytes = inline_owt_referenced_models::tile_payload(
            &app_state,
            &layer_def,
            options,
            root,
            &paths.rest,
            &resolved,
        )
        .await?;

        let content_type = sniff_content_type(&bytes);
        let mut headers = HeaderMap::new();
        headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));

        // TODO: Add s2_level
        counter!("porter_content_3dtiles_tiles_total").increment(1);

        return Ok((headers, bytes).into_response());
    }

    // Untransformed content is served as stored, still compressed if the client
    // accepts the archive's encoding
    let uri = UriAbsoluteStr::new(&resolved).map_err(|_| StatusCode::BAD_REQUEST)?;
    let entry = app_state
        .resource_loader
        .read_entry_async(uri)
        .await
        .map_err(|e| read_error_status(&e))?;

    // TODO: Add s2_level
    counter!("porter_content_3dtiles_tiles_total").increment(1);

    entry_response(&paths.rest, entry, &request_headers).await
}

/// The URI of `rest`, a content path from a request, inside the package whose
/// tileset is at `root`. `None` if it resolves outside the package: dot
/// segments, absolute paths and other schemes would otherwise reach any
/// object the source credentials can read.
fn resolve_content_uri(root: &UriAbsoluteStr, rest: &str) -> Option<String> {
    let relative = UriReferenceStr::new(rest).ok()?;
    let resolved = relative.resolve_against(root).to_string();
    let root = root.as_str();
    let package_dir = &root[..=root.rfind('/')?];
    resolved.starts_with(package_dir).then_some(resolved)
}

#[derive(Deserialize)]
pub struct GetBaseGlobeTerrainPayloadPaths {
    pub id: String,
    pub rest: String,
}

pub async fn get_base_globe_terrain_payload(
    State(app_state): State<AppState>,
    Path(paths): Path<GetBaseGlobeTerrainPayloadPaths>,
    request_headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    if layer_def.base_globe_terrain_uri.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }

    let glb_uri = format!(
        "{}/{}",
        layer_def.base_globe_terrain_uri.as_ref().unwrap(),
        paths.rest
    );
    let uri = UriAbsoluteStr::new(&glb_uri).map_err(|_| StatusCode::BAD_REQUEST)?;
    let entry = app_state
        .resource_loader
        .read_entry_async(uri)
        .await
        .map_err(|e| read_error_status(&e))?;

    // TODO: Would be nice to capture s2 level here
    counter!("porter_low_res_globe_passthrough_tiles_total").increment(1);

    entry_response(&paths.rest, entry, &request_headers).await
}

#[derive(Deserialize)]
pub struct GetOverlayTilePaths {
    pub id: String,
    // Busts caches when the overlay changes. Not checked.
    #[allow(dead_code)]
    pub hash: String,
    // One of the overlay's languages, for its names: left out of the path
    // for the names as its sources have them
    pub language: Option<String>,
    pub zoom: u8,
    pub x: u32,
    // `{row}.png`, or `{row}@2x.png` for twice the pixels
    pub y: String,
}

/// A tile of an overlay: lines and names from vector files, as a
/// transparent PNG
pub async fn get_overlay_tile(
    State(app_state): State<AppState>,
    Path(paths): Path<GetOverlayTilePaths>,
) -> Result<impl IntoResponse, StatusCode> {
    let row = paths.y.strip_suffix(".png").ok_or(StatusCode::NOT_FOUND)?;
    let (row, ratio) = match row.strip_suffix("@2x") {
        Some(row) => (row, 2),
        None => (row, 1),
    };
    let row: u32 = row.parse().map_err(|_| StatusCode::NOT_FOUND)?;
    let in_zoom = |index: u32| (index as u64) < 1u64 << paths.zoom;
    if paths.zoom > crate::overlay::MAX_ZOOM || !in_zoom(paths.x) || !in_zoom(row) {
        return Err(StatusCode::NOT_FOUND);
    }
    let overlay = app_state
        .get_overlay(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let language = paths.language.as_deref();
    if language.is_some_and(|language| !overlay.languages.contains_key(language)) {
        return Err(StatusCode::NOT_FOUND);
    }
    let tile = app_state
        .overlays
        .tile(
            &app_state,
            &overlay,
            language,
            (paths.zoom, paths.x, row),
            ratio,
        )
        .await?;
    counter!("porter_overlay_tiles_total", "zoom_level" => paths.zoom.to_string()).increment(1);
    Ok(([(header::CONTENT_TYPE, "image/png")], tile))
}

/// A page for picking packages to download: an instance, and S2 tokens
static DOWNLOAD_PAGE: &str = include_str!("../assets/download/index.html");
static DOWNLOAD_SCRIPT: &str = include_str!("../assets/download/download.js");

pub async fn get_download_page() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        DOWNLOAD_PAGE,
    )
}

pub async fn get_download_script() -> impl IntoResponse {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        DOWNLOAD_SCRIPT,
    )
}

/// An instance whose packages can be downloaded
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct DownloadInstance {
    id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    /// The S2 level of its packages
    package_level: i32,
    /// Where it has packages, as its config says
    coverage_tokens: Vec<String>,
}

/// The instances whose packages can be downloaded
pub async fn get_download_instances(
    State(app_state): State<AppState>,
) -> Result<Json<Vec<DownloadInstance>>, StatusCode> {
    let instances = app_state
        .get_instances()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(Json(
        instances
            .into_iter()
            .map(|(id, description, layer)| DownloadInstance {
                id,
                description,
                package_level: layer.source_s2_content_package_level,
                coverage_tokens: layer.source_s2_content_coverage_tokens,
            })
            .collect(),
    ))
}

#[derive(Deserialize)]
pub struct GetDownloadListParams {
    /// S2 tokens, or packages' names, separated by spaces, commas,
    /// semicolons or lines
    #[serde(default)]
    pub tokens: String,
    /// `txt` for the URLs alone, a line each
    #[serde(default)]
    pub format: Option<String>,
}

/// A package to download
#[derive(Serialize)]
pub struct DownloadPackage {
    token: String,
    /// What the archive is saved as: `S2L7_34694.tar`
    file: String,
    url: String,
}

#[derive(Serialize)]
pub struct DownloadList {
    instance: String,
    packages: Vec<DownloadPackage>,
    inputs: Vec<crate::download::Input>,
}

/// The packages of an instance's that a list of S2 tokens names, and their
/// URLs: any level of cell, or packages' names. By the instance's coverage,
/// as its config gives it: a package may not be there.
pub async fn get_download_list(
    State(app_state): State<AppState>,
    Path(id): Path<String>,
    Query(params): Query<GetDownloadListParams>,
) -> Result<Response, StatusCode> {
    let (source_root, layer) = app_state
        .get_instance_packages(&id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let resolved = crate::download::resolve_tokens(&params.tokens, &layer);
    let packages = resolved
        .packages
        .into_iter()
        .map(|token| {
            let folder = crate::download::package_folder(&source_root, &token)
                .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
            // Ending in the name it's saved as: tools name files by URLs
            let file = format!("{}.tar", folder.name);
            let url = app_state
                .config
                .public_url(&format!("download/{id}/{file}"))
                .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
            Ok(DownloadPackage { token, file, url })
        })
        .collect::<Result<Vec<_>, StatusCode>>()?;
    if params.format.as_deref() == Some("txt") {
        let urls: String = packages.iter().map(|p| format!("{}\n", p.url)).collect();
        return Ok(([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], urls).into_response());
    }
    let list = DownloadList {
        instance: id,
        packages,
        inputs: resolved.inputs,
    };
    Ok(Json(list).into_response())
}

#[derive(Deserialize)]
pub struct GetPackageDownloadPaths {
    /// An instance: its `sourceRoot` is where its packages are
    pub id: String,
    /// `{token}.tar`, or the archive's name: `S2L7_34694.tar`
    pub file: String,
}

/// A whole content package, as a tar archive of its folder: its files
/// streamed as they are, in any range of it asked for. See `download`.
pub async fn get_package_download(
    State(app_state): State<AppState>,
    Path(paths): Path<GetPackageDownloadPaths>,
    method: Method,
    request_headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let name = paths
        .file
        .strip_suffix(".tar")
        .ok_or(StatusCode::NOT_FOUND)?;
    let (source_root, layer) = app_state
        .get_instance_packages(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    // `34694.tar`, or as the archive's saved, `S2L7_34694.tar`
    let token = crate::download::token_in_name(&source_root, name).ok_or(StatusCode::NOT_FOUND)?;
    if !crate::download::is_package(&layer, token) {
        return Err(StatusCode::NOT_FOUND);
    }
    let folder =
        crate::download::package_folder(&source_root, token).ok_or(StatusCode::NOT_FOUND)?;
    let archive = app_state
        .downloads
        .archive(&app_state.resource_loader, folder)
        .await
        .map_err(|e| {
            tracing::warn!("Package {token} of {} couldn't be listed: {e}", paths.id);
            StatusCode::BAD_GATEWAY
        })?;
    if archive.is_empty() {
        return Err(StatusCode::NOT_FOUND);
    }

    let mut headers = HeaderMap::new();
    let header_value = |value: String| {
        HeaderValue::from_str(&value).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    };
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/x-tar"),
    );
    headers.insert(
        header::CONTENT_DISPOSITION,
        header_value(format!(
            "attachment; filename=\"{}.tar\"",
            archive.folder.name
        ))?,
    );
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(header::ETAG, header_value(archive.etag.clone())?);
    // Not kept by a CDN or a browser's cache: packages are gigabytes, each
    // downloaded once or twice, and a CDN that kept them would hold copies
    // for no one
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    let matches = |name: header::HeaderName| {
        request_headers
            .get(name)
            .and_then(|value| value.to_str().ok())
            .map(|value| {
                value
                    .split(',')
                    .any(|tag| tag.trim() == archive.etag || tag.trim() == "*")
            })
    };
    if matches(header::IF_NONE_MATCH) == Some(true) {
        return Ok((StatusCode::NOT_MODIFIED, headers).into_response());
    }

    // A range, unless it's of another version of the archive than this one
    let total = archive.len;
    let range = request_headers
        .get(header::RANGE)
        .filter(|_| matches(header::IF_RANGE) != Some(false));
    let (status, start, len) = match range {
        None => (StatusCode::OK, 0, total),
        Some(range) => {
            let Some((start, len)) = range
                .to_str()
                .ok()
                .and_then(|range| parse_byte_range(range, total))
            else {
                headers.insert(
                    header::CONTENT_RANGE,
                    header_value(format!("bytes */{total}"))?,
                );
                return Ok((StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response());
            };
            let end = start + len - 1;
            headers.insert(
                header::CONTENT_RANGE,
                header_value(format!("bytes {start}-{end}/{total}"))?,
            );
            (StatusCode::PARTIAL_CONTENT, start, len)
        }
    };
    headers.insert(header::CONTENT_LENGTH, header_value(len.to_string())?);
    if method == Method::HEAD {
        return Ok((status, headers).into_response());
    }
    let partial = (status == StatusCode::PARTIAL_CONTENT).to_string();
    counter!("porter_package_downloads_total", "partial" => partial).increment(1);
    let package = format!("{}/{token}", paths.id);
    let body = futures::StreamExt::inspect(
        archive.stream(app_state.resource_loader.clone(), start, len),
        move |chunk| match chunk {
            Ok(chunk) => {
                counter!("porter_package_download_bytes_total").increment(chunk.len() as u64)
            }
            Err(e) => tracing::warn!("Download of package {package} broke off: {e}"),
        },
    );
    Ok((status, headers, axum::body::Body::from_stream(body)).into_response())
}

#[derive(Deserialize)]
pub struct GetPmtilesPaths {
    pub id: String,
    // `{hash}.pmtiles`
    pub file: String,
}

/// The most bytes one request is answered with. A tile is at most
/// `pmtiles::TILE_SLOT` of them, and clients ask for a tile or less.
const PMTILES_MAX_RANGE_LEN: u64 = 2 * crate::pmtiles::TILE_SLOT;

/// The first range of a `Range` header, as a start and a length within a
/// file of `total` bytes. `None` if it isn't a range of bytes of the file.
pub(crate) fn parse_byte_range(range: &str, total: u64) -> Option<(u64, u64)> {
    let ranges = range.trim().strip_prefix("bytes=")?;
    let (start, end) = ranges.split(',').next()?.trim().split_once('-')?;
    if start.is_empty() {
        // The last so many bytes
        let len = end.parse::<u64>().ok().filter(|len| *len > 0)?.min(total);
        return Some((total - len, len));
    }
    let start = start.parse::<u64>().ok().filter(|start| *start < total)?;
    let end = match end {
        "" => total - 1,
        end => end.parse::<u64>().ok()?.min(total - 1),
    };
    (start <= end).then(|| (start, end - start + 1))
}

/// A GeoJSON layer's vector tiles, as a PMTiles archive read by byte range.
/// The archive isn't stored: each range is built as it's asked for (see
/// `pmtiles` and `vector_tiles`).
pub async fn get_pmtiles(
    State(app_state): State<AppState>,
    Path(paths): Path<GetPmtilesPaths>,
    method: Method,
    request_headers: HeaderMap,
) -> Result<Response, StatusCode> {
    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;
    let archive = vector_tiles::Archive::of(&layer_def)
        .ok_or(StatusCode::NOT_FOUND)?
        .map_err(|e| {
            tracing::warn!("Layer {} has no vector tiles: {e}", layer_def.id);
            StatusCode::INTERNAL_SERVER_ERROR
        })?;
    // Ranges only make sense within one version of the archive: a client
    // with directories of another would read tiles at the wrong lengths
    if paths.file.strip_suffix(".pmtiles") != Some(&archive.hash) {
        return Err(StatusCode::NOT_FOUND);
    }

    let total = archive.layout.total_len();
    let mut headers = HeaderMap::new();
    headers.insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/vnd.pmtiles"),
    );
    let header_value = |value: String| {
        HeaderValue::from_str(&value).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
    };
    headers.insert(header::ETAG, header_value(format!("\"{}\"", archive.hash))?);

    if method == Method::HEAD {
        headers.insert(header::CONTENT_LENGTH, header_value(total.to_string())?);
        return Ok(headers.into_response());
    }
    let Some(range) = request_headers.get(header::RANGE) else {
        // The whole file is petabytes of mostly nothing
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        );
        return Ok((
            StatusCode::BAD_REQUEST,
            headers,
            "A PMTiles archive Porter builds as it's read: ask for a range of bytes\n",
        )
            .into_response());
    };
    let Some((start, len)) = range
        .to_str()
        .ok()
        .and_then(|range| parse_byte_range(range, total))
    else {
        headers.insert(
            header::CONTENT_RANGE,
            header_value(format!("bytes */{total}"))?,
        );
        return Ok((StatusCode::RANGE_NOT_SATISFIABLE, headers).into_response());
    };

    let body = app_state
        .vector_tiles
        .read(
            &app_state,
            &layer_def,
            &archive,
            start,
            len.min(PMTILES_MAX_RANGE_LEN),
        )
        .await?;
    // A range can be answered with less than it asked for, and says so
    let end = start + body.bytes.len() as u64 - 1;
    headers.insert(
        header::CONTENT_RANGE,
        header_value(format!("bytes {start}-{end}/{total}"))?,
    );
    if !body.complete {
        // As briefly as a 404: a package that isn't there yet would change it
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static("public, max-age=60"),
        );
    }
    counter!("porter_pmtiles_ranges_total").increment(1);
    Ok((StatusCode::PARTIAL_CONTENT, headers, body.bytes).into_response())
}

#[derive(Debug, Deserialize)]
pub struct GetTerrariumTilePaths {
    pub id: String,
    pub zoom: i32,
    pub x: i32,
    pub y: String,
}

pub async fn get_terrarium_tile(
    State(app_state): State<AppState>,
    Path(paths): Path<GetTerrariumTilePaths>,
) -> Result<impl IntoResponse, StatusCode> {
    let actual_y: i32 = paths
        .y
        .strip_suffix(".png")
        .ok_or(StatusCode::NOT_FOUND)?
        .parse()
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    if layer_def.elevation_raster_content.is_none() {
        return Err(StatusCode::NOT_FOUND);
    }

    let raster_png_uri = format!(
        // HACK: This only works for a .3tz. We should probably push /tileset.json if it's .3tz,
        // then strip the path in any case to get the root "dir".
        "{}/{}",
        layer_def.source_uri_content_template,
        layer_def.elevation_raster_content.clone().unwrap()
    );

    let fallback_raster_png_uri = layer_def.base_globe_terrain_uri.as_ref().map(|uri| {
        format!(
            // HACK: This only works for a .3tz. We should probably push /tileset.json if it's .3tz,
            // then strip the path in any case to get the root "dir".
            "{}/{}",
            uri,
            layer_def.elevation_raster_content.clone().unwrap()
        )
    });

    let index = terrarium::MapzenTileIndex {
        zoom: paths.zoom,
        col: paths.x,
        row: actual_y,
    };
    if !index.is_valid() {
        return Err(StatusCode::NOT_FOUND);
    }

    let bytes = terrarium::build_terrarium_rgb_tile(
        app_state.resource_loader.clone(),
        &app_state.raster_source_cache,
        &raster_png_uri,
        fallback_raster_png_uri,
        layer_def.source_s2_content_package_level,
        &index,
    )
    .await
    .map_err(raster_error_status)?;

    let content_type = "image/png";
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));

    counter!("porter_terrarium_tiles_total", "zoom_level" => paths.zoom.to_string()).increment(1);

    Ok((headers, bytes))
}

// Raster tiles are built empty where there is no source data, so an error is a
// failed read or a source that couldn't be decoded
fn raster_error_status(e: anyhow::Error) -> StatusCode {
    tracing::warn!("Raster tile failed: {e:#}");
    StatusCode::BAD_GATEWAY
}

#[derive(Debug, Deserialize)]
pub struct GetWmtsSimpleImageryPaths {
    pub id: String,
    pub zoom: i32,
    pub x: i32,
    pub y: String,
}

pub async fn get_wmts_simple_imagery(
    State(app_state): State<AppState>,
    Path(paths): Path<GetWmtsSimpleImageryPaths>,
) -> Result<impl IntoResponse, StatusCode> {
    let actual_y: i32 = paths
        .y
        .strip_suffix(".jpg")
        .ok_or(StatusCode::NOT_FOUND)?
        .parse()
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let Some(imagery_content) = &layer_def.imagery_raster_content else {
        return Err(StatusCode::NOT_FOUND);
    };

    // HACK: This only works for a .3tz. We should probably push /tileset.json if it's .3tz,
    // then strip the path in any case to get the root "dir".
    let raster_uri = format!(
        "{}/{imagery_content}",
        layer_def.source_uri_content_template
    );

    let base_globe_imagery_content = layer_def
        .base_globe_imagery_raster_content
        .as_ref()
        .unwrap_or(imagery_content);
    let fallback_raster_uri = layer_def
        .base_globe_terrain_uri
        .as_ref()
        .map(|uri| format!("{uri}/{base_globe_imagery_content}"));

    let index = terrarium::MapzenTileIndex {
        zoom: paths.zoom,
        col: paths.x,
        row: actual_y,
    };
    if !index.is_valid() {
        return Err(StatusCode::NOT_FOUND);
    }

    let bytes = terrarium::build_simple_wmts_imagery_tile(
        app_state.resource_loader.clone(),
        &app_state.raster_source_cache,
        &raster_uri,
        fallback_raster_uri,
        layer_def.source_s2_content_package_level,
        &index,
    )
    .await
    .map_err(raster_error_status)?;

    let content_type = "image/jpeg";
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));

    counter!("porter_wmts_simple_tiles_total", "zoom_level" => paths.zoom.to_string()).increment(1);

    Ok((headers, bytes))
}

#[derive(Debug, Deserialize)]
pub struct GetWmtsClassTilePaths {
    pub id: String,
    pub name: String,
    // Busts caches when the colors or source change, like the 3D Tiles hash.
    // Not checked.
    pub hash: String,
    pub zoom: i32,
    pub x: i32,
    pub y: String,
}

pub async fn get_wmts_class_tile(
    State(app_state): State<AppState>,
    Path(paths): Path<GetWmtsClassTilePaths>,
) -> Result<impl IntoResponse, StatusCode> {
    let actual_y: i32 = paths
        .y
        .strip_suffix(".png")
        .ok_or(StatusCode::NOT_FOUND)?
        .parse()
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    let class_raster = layer_def
        .class_rasters
        .get(&paths.name)
        .ok_or(StatusCode::NOT_FOUND)?;

    // HACK: Like imagery, this only works for a .3tz
    let raster_png_uri = format!(
        "{}/{}",
        layer_def.source_uri_content_template, class_raster.content
    );
    let fallback_raster_png_uri = layer_def
        .base_globe_terrain_uri
        .as_ref()
        .map(|uri| format!("{uri}/{}", class_raster.content));

    let index = terrarium::MapzenTileIndex {
        zoom: paths.zoom,
        col: paths.x,
        row: actual_y,
    };
    if !index.is_valid() {
        return Err(StatusCode::NOT_FOUND);
    }

    let bytes = terrarium::build_simple_wmts_class_tile(
        app_state.resource_loader.clone(),
        &app_state.raster_source_cache,
        &raster_png_uri,
        fallback_raster_png_uri,
        layer_def.source_s2_content_package_level,
        &index,
        &class_raster.palette(),
    )
    .await
    .map_err(raster_error_status)?;

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static("image/png"));

    counter!("porter_wmts_class_tiles_total", "zoom_level" => paths.zoom.to_string()).increment(1);

    Ok((headers, bytes))
}

pub async fn get_features_api() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "openapi": "3.0.0",
        "info": {
            "title": "Porter Feature API",
            "version": "1.0.0"
        },
        "paths": {
            "/features": {
                "get": {
                    "responses": {
                        "200": { "description": "Landing page" }
                    }
                }
            },
            "/features/collections": {
                "get": {
                    "responses": {
                        "200": { "description": "Collections" }
                    }
                }
            }
        }
    }))
}

pub async fn get_features_landing(
    State(app_state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let url = |path| {
        app_state
            .config
            .public_url(path)
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)
    };
    Ok(Json(serde_json::json!({
        "title": "Porter Feature API",
        "description": "OGC API - Features",
        "links": [
            { "rel": "self",         "type": "application/json",     "title": "This document",        "href": url("features")? },
            { "rel": "conformance",  "type": "application/json",     "title": "Conformance",          "href": url("features/conformance")? },
            { "rel": "data",         "type": "application/json",     "title": "Collections",          "href": url("features/collections")? },
            { "rel": "service-desc", "type": "application/vnd.oai.openapi+json;version=3.0", "title": "API Definition", "href": url("features/api")? },
        ]
    })))
}

pub async fn get_features_conformance() -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "conformsTo": [
            "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/core",
            "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/oas30",
            "http://www.opengis.net/spec/ogcapi-features-1/1.0/conf/geojson"
        ]
    }))
}

/// `None` if `id` can't be part of a URL
fn collection_doc(config: &Config, id: &str) -> Option<serde_json::Value> {
    Some(serde_json::json!({
        "id": id,
        "title": id,
        "extent": {
            "spatial": {
                // TODO: Being a bit lazy here, we could calculate a rough coverage from the given s2 coverage tokens in the layer
                "bbox": [[-180.0, -90.0, 180.0, 90.0]],
                "crs": "http://www.opengis.net/def/crs/OGC/1.3/CRS84"
            }
        },
        "crs": [ "http://www.opengis.net/def/crs/OGC/1.3/CRS84" ],
        "itemType": "feature",
        "links": [
            {
                "rel": "items",
                "type": "application/geo+json",
                "title": format!("{id} features"),
                "href": config.public_url(&format!("features/collections/{id}/items"))?
            },
            {
                "rel": "self",
                "type": "application/json",
                "href": config.public_url(&format!("features/collections/{id}"))?
            }
        ]
    }))
}

pub async fn get_features_collections(
    State(app_state): State<AppState>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    let layers = app_state
        .get_layer_definitions()
        .await
        .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;

    let collections = layers
        .iter()
        .filter(|layer| layer.source_s2_content_extension == "geojson")
        .map(|layer| collection_doc(&app_state.config, &layer.id))
        .collect::<Option<Vec<_>>>()
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    let self_url = app_state
        .config
        .public_url("features/collections")
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;

    Ok(Json(serde_json::json!({
        "links": [
            { "rel": "self", "type": "application/json", "href": self_url }
        ],
        "collections": collections
    })))
}

pub async fn get_features_collection(
    State(app_state): State<AppState>,
    Path(id): Path<String>,
) -> Result<Json<serde_json::Value>, StatusCode> {
    collection_doc(&app_state.config, &id)
        .map(Json)
        .ok_or(StatusCode::NOT_FOUND)
}

#[derive(Deserialize)]
pub struct GetFeaturesPaths {
    pub id: String,
}

#[derive(Deserialize)]
pub struct GetFeaturesBboxParams {
    // minx,miny,maxx,maxy
    pub bbox: Option<String>,

    #[serde(default)]
    pub limit: Option<usize>,
}

pub async fn get_features_items(
    State(app_state): State<AppState>,
    Query(params): Query<GetFeaturesBboxParams>,
    Path(paths): Path<GetFeaturesPaths>,
) -> Result<impl IntoResponse, StatusCode> {
    let layer_def = app_state
        .get_layer_definition(&paths.id)
        .await
        .map_err(|_| StatusCode::NOT_FOUND)?;

    // TODO: check for the maxar vector extension, so we can skip over the transformed inline layers
    if layer_def.source_s2_content_extension != "geojson" {
        return Err(StatusCode::NOT_FOUND);
    }

    let gd_coverage = if let Some(bbox_str) = &params.bbox {
        let coords = bbox_str
            .split(',')
            .map(|s| s.parse::<f64>())
            .collect::<Result<Vec<_>, _>>()
            .map_err(|_| StatusCode::BAD_REQUEST)?;

        let [minx, miny, maxx, maxy] = coords.as_slice() else {
            return Err(StatusCode::BAD_REQUEST);
        };

        terrarium::Wgs84Rect2d {
            south_west: terrarium::Wgs84Coord2d {
                lon: *minx,
                lat: *miny,
            },
            north_east: terrarium::Wgs84Coord2d {
                lon: *maxx,
                lat: *maxy,
            },
        }
    } else {
        // A dummy bounding box just to poke the system, QGIS sends out a probe of a single
        // feature. We don't really have a way to paginate features, or find by id, or find
        // the first. So.. do this for now. What would be a better way to do do this?
        terrarium::Wgs84Rect2d {
            south_west: terrarium::Wgs84Coord2d {
                lon: 126.5,
                lat: 35.3,
            },
            north_east: terrarium::Wgs84Coord2d {
                lon: 126.6,
                lat: 35.4,
            },
        }
    };

    // What s2 tiles does the bbox intersect at the layer_def's content level?
    let s2_content_tokens =
        terrarium::gd_rect_to_s2_coverage(&gd_coverage, layer_def.source_s2_content_max_level);
    tracing::trace!(
        "Found these s2 tokens for features request: {:?}",
        s2_content_tokens
    );

    let resource_loader = app_state.resource_loader.clone();

    // For each content S2 tile, extract the vectors and only take those that intersect the box
    let mut features: Vec<geojson::Feature> =
        futures::future::join_all(s2_content_tokens.iter().map(|token| {
            let resource_loader = resource_loader.clone();

            let parent = token.parent(layer_def.source_s2_content_package_level as u64);
            let source_archive = layer_def.resolve_content_uri_template(&parent.to_token());

            async move {
                let (face, level, col, row) =
                    crate::s2_utils::face_level_col_row_from_cell_id(*token);
                let uri_str = format!(
                    "{}/{}/{}/{}/{}.geojson",
                    source_archive, face, level, col, row
                );

                let uri = iri_string::types::UriAbsoluteStr::new(&uri_str)
                    .map_err(|_| anyhow::anyhow!("Invalid URI: {}", uri_str))?;

                // Read the geojson from the storage backend
                let bytes = match resource_loader.read_async(uri).await {
                    Ok(b) => b,
                    Err(e) => {
                        tracing::trace!(
                            "Failed to read geojson from {} (likely empty tile): {:?}",
                            uri,
                            e
                        );
                        return Err(anyhow::anyhow!("Read error"));
                    }
                };

                // Parse geojson
                let geojson_str = std::str::from_utf8(&bytes)?;
                let parsed = match geojson_str.parse::<geojson::GeoJson>() {
                    Ok(p) => p,
                    Err(e) => {
                        tracing::error!("Failed to parse geojson from {}: {:?}", uri, e);
                        return Err(anyhow::anyhow!("Parse error"));
                    }
                };

                let features = match parsed {
                    geojson::GeoJson::FeatureCollection(fc) => fc.features,
                    geojson::GeoJson::Feature(f) => vec![f],
                    _ => vec![],
                };

                // TODO: Filter against the actual bbox, this is loose

                Ok::<_, anyhow::Error>(features)
            }
        }))
        .await
        .into_iter()
        // It's ok that these fail sometimes, we might not have entire world coverage of input data
        .filter_map(|r| r.ok())
        .flatten()
        .collect();

    // Respect the limit parameter if QGIS asked for a small probe (e.g. limit=10)
    if let Some(limit) = params.limit {
        features.truncate(limit);
    }

    counter!("porter_features_items_features_total").increment(features.len() as u64);
    counter!("porter_features_items_queries_total").increment(1);
    tracing::debug!("OGC API - Features call returned {} items", features.len());

    // We have features, but want a geojson file
    let fc = geojson::FeatureCollection {
        bbox: None,
        features,
        foreign_members: None,
    };

    let combined_geojson = geojson::GeoJson::FeatureCollection(fc);
    let bytes = bytes::Bytes::from(combined_geojson.to_string());

    let content_type = sniff_content_type(&bytes);
    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));

    Ok((headers, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::middleware::cache_forever;
    use crate::vector_tiles::tests::{LAT, LON, fixture, tile_at, triangle};
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    #[test]
    fn byte_ranges_are_read_from_range_headers() {
        assert_eq!(parse_byte_range("bytes=0-16383", 1000), Some((0, 1000)));
        assert_eq!(parse_byte_range("bytes=0-16383", 100_000), Some((0, 16384)));
        assert_eq!(parse_byte_range("bytes=500-599", 1000), Some((500, 100)));
        assert_eq!(parse_byte_range("bytes=999-", 1000), Some((999, 1)));
        assert_eq!(parse_byte_range("bytes=-10", 1000), Some((990, 10)));
        assert_eq!(parse_byte_range("bytes=-5000", 1000), Some((0, 1000)));
        // The first of several
        assert_eq!(parse_byte_range("bytes=5-9, 20-29", 1000), Some((5, 5)));
        for unsatisfiable in [
            "bytes=1000-",
            "bytes=1000-2000",
            "bytes=9-5",
            "bytes=-0",
            "bytes=",
            "bytes=a-b",
            "bytes=-",
            "items=0-5",
            "0-5",
            "bytes=99999999999999999999-",
        ] {
            assert_eq!(
                parse_byte_range(unsatisfiable, 1000),
                None,
                "{unsatisfiable}"
            );
        }
    }

    #[tokio::test]
    async fn pmtiles_archives_are_served_by_range() {
        let fixture = fixture("pmtiles-handler", &[triangle(LON, LAT, 31)]).await;
        let app = axum::Router::new()
            .route("/pmtiles/{id}/{file}", axum::routing::get(get_pmtiles))
            .route_layer(axum::middleware::from_fn(cache_forever))
            .with_state(fixture.app.clone())
            .layer(tower_http::compression::CompressionLayer::new());
        let path = format!("/{}", fixture.archive.path("navmesh"));
        let total = fixture.archive.layout.total_len();
        let request = |method: &str, path: &str, range: Option<String>| {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                // As clients that aren't browsers send with ranges too
                .header(header::ACCEPT_ENCODING, "gzip, zstd");
            if let Some(range) = range {
                request = request.header(header::RANGE, range);
            }
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let (parts, body) = response.into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                (parts.status, parts.headers, body)
            }
        };
        let header_of = |headers: &HeaderMap, name: header::HeaderName| {
            headers.get(name).map(|v| v.to_str().unwrap().to_string())
        };
        const FOREVER: &str = "public, max-age=31536000, immutable";

        // The layer list says where the archive is, for vector layers
        let Json(listed) = get_layers(State(fixture.app.clone())).await.unwrap();
        let archive_uris = |id: &str| -> Vec<String> {
            let item = listed.items.iter().find(|item| item.id == id).unwrap();
            item.endpoints
                .iter()
                .filter(|e| e.r#type == "features_pmtiles_mvt")
                .map(|e| e.uri.clone())
                .collect()
        };
        assert_eq!(
            archive_uris("navmesh"),
            [format!("http://localhost:3200{path}")]
        );
        assert!(archive_uris("terrain").is_empty());
        // And where each layer has data, as its config says
        let navmesh = listed
            .items
            .iter()
            .find(|item| item.id == "navmesh")
            .unwrap();
        assert_eq!(
            serde_json::to_value(navmesh).unwrap()["coverage"],
            serde_json::json!({ "tokens": ["3"], "packageLevel": 7 })
        );

        // The start of the file, as clients first ask
        let (status, headers, body) = request("GET", &path, Some("bytes=0-16383".into())).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(&body[..8], b"PMTiles\x03");
        assert_eq!(body.len(), 16384);
        assert_eq!(
            header_of(&headers, header::CONTENT_RANGE),
            Some(format!("bytes 0-16383/{total}"))
        );
        assert_eq!(
            header_of(&headers, header::ETAG),
            Some(format!("\"{}\"", fixture.archive.hash))
        );
        assert_eq!(
            header_of(&headers, header::ACCEPT_RANGES).as_deref(),
            Some("bytes")
        );
        assert_eq!(
            header_of(&headers, header::CACHE_CONTROL).as_deref(),
            Some(FOREVER)
        );
        // Ranges are of the file as it is: never compressed on the way
        assert_eq!(header_of(&headers, header::CONTENT_ENCODING), None);

        // A tile, by the range its block's directory gives
        let (x, y) = tile_at(14, LON, LAT);
        let ((at, len), directory) = fixture.block_directory(14, x, y).await;
        let range = |at: u64, len: u64| Some(format!("bytes={at}-{}", at + len - 1));
        let (status, headers, body) = request("GET", &path, range(at, len)).await;
        assert_eq!(
            (status, body.len() as u64),
            (StatusCode::PARTIAL_CONTENT, len)
        );
        assert_eq!(
            header_of(&headers, header::CACHE_CONTROL).as_deref(),
            Some(FOREVER)
        );
        let tile_offset = fixture.header().await.tile_offset;
        let entry = directory[0];
        let (status, headers, body) = request(
            "GET",
            &path,
            range(tile_offset + entry.offset, entry.length),
        )
        .await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(header_of(&headers, header::CONTENT_ENCODING), None);
        let tile = crate::mvt::decode::tile(&crate::pmtiles::tests::gunzip(&body));
        assert_eq!(tile[0].features.len(), 1);

        // Where a package may yet come, what's there now is kept only briefly
        let (x, y) = tile_at(14, 100.0, 10.0);
        let ((at, len), _) = fixture.block_directory(14, x, y).await;
        let (status, headers, _) = request("GET", &path, range(at, len)).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            header_of(&headers, header::CACHE_CONTROL).as_deref(),
            Some("public, max-age=60")
        );

        // More than a request is answered with: as much as is, saying so
        let (status, headers, body) =
            request("GET", &path, Some(format!("bytes={tile_offset}-"))).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(body.len() as u64, PMTILES_MAX_RANGE_LEN);
        assert_eq!(
            header_of(&headers, header::CONTENT_RANGE),
            Some(format!(
                "bytes {tile_offset}-{}/{total}",
                tile_offset + PMTILES_MAX_RANGE_LEN - 1
            ))
        );

        // The file's size, without reading it
        let (status, headers, body) = request("HEAD", &path, None).await;
        assert_eq!((status, body.len()), (StatusCode::OK, 0));
        assert_eq!(
            header_of(&headers, header::CONTENT_LENGTH),
            Some(total.to_string())
        );

        // Not the whole file, nor what isn't in it, nor another version's ranges
        let (status, _, _) = request("GET", &path, None).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        let (status, headers, _) = request("GET", &path, Some(format!("bytes={total}-"))).await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            header_of(&headers, header::CONTENT_RANGE),
            Some(format!("bytes */{total}"))
        );
        for missing in [
            "/pmtiles/navmesh/0000000000000000.pmtiles".to_string(),
            format!("/pmtiles/navmesh/{}", fixture.archive.hash),
            format!("/pmtiles/terrain/{}.pmtiles", fixture.archive.hash),
            format!("/pmtiles/nothing/{}.pmtiles", fixture.archive.hash),
        ] {
            let (status, headers, _) = request("GET", &missing, Some("bytes=0-9".into())).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
            assert_eq!(
                header_of(&headers, header::CACHE_CONTROL).as_deref(),
                Some("public, max-age=60")
            );
        }
    }

    #[test]
    fn content_uris_stay_inside_their_package() {
        let root =
            UriAbsoluteStr::new("s3://bucket/data/product_package_34694/terrain.3tz/tileset.json")
                .unwrap();
        let resolve = |rest| resolve_content_uri(root, rest);

        assert_eq!(
            resolve("1/12/3410/3273.glb").as_deref(),
            Some("s3://bucket/data/product_package_34694/terrain.3tz/1/12/3410/3273.glb")
        );
        assert_eq!(
            resolve("models/./a.glb").as_deref(),
            Some("s3://bucket/data/product_package_34694/terrain.3tz/models/a.glb")
        );
        assert_eq!(
            resolve("a/../b.glb").as_deref(),
            Some("s3://bucket/data/product_package_34694/terrain.3tz/b.glb")
        );

        // Out of the archive, the package, the dataset, or the bucket
        assert_eq!(resolve("../tileset.json"), None);
        assert_eq!(
            resolve("../../other_package/terrain.3tz/tileset.json"),
            None
        );
        assert_eq!(resolve("../../../../secrets.json"), None);
        assert_eq!(resolve("/data/other/tileset.json"), None);
        assert_eq!(resolve("s3://other-bucket/x.glb"), None);
        assert_eq!(resolve("https://example.com/x.glb"), None);
    }

    #[tokio::test]
    async fn overlay_tiles_are_served_as_png() {
        let fixture = crate::overlay::tests::fixture("handler").await;
        let app = axum::Router::new()
            .route(
                "/overlay/{id}/{hash}/{zoom}/{x}/{y}",
                axum::routing::get(get_overlay_tile),
            )
            .route(
                "/overlay/{id}/{hash}/{language}/{zoom}/{x}/{y}",
                axum::routing::get(get_overlay_tile),
            )
            .route_layer(axum::middleware::from_fn(cache_forever))
            .with_state(fixture.app.clone());
        let get = |path: String| {
            let app = app.clone();
            async move {
                let request = Request::builder().uri(path).body(Body::empty()).unwrap();
                let (parts, body) = app.oneshot(request).await.unwrap().into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let header = |name: header::HeaderName| {
                    let value = parts.headers.get(name);
                    value.map(|v| v.to_str().unwrap().to_string())
                };
                (
                    parts.status,
                    header(header::CONTENT_TYPE),
                    header(header::CACHE_CONTROL),
                    body,
                )
            }
        };

        // The layer list says where the tiles are
        let Json(listed) = get_layers(State(fixture.app.clone())).await.unwrap();
        let item = listed.items.iter().find(|item| item.id == "world").unwrap();
        assert_eq!(
            (item.content_type, item.description.as_str()),
            ("OVERLAY", "Countries")
        );
        // (An overlay has no coverage of its own)
        assert!(
            serde_json::to_value(item)
                .unwrap()
                .get("coverage")
                .is_none()
        );
        let base = format!("/{}", fixture.definition.path());
        // And in which languages
        let listed: Vec<_> = item
            .endpoints
            .iter()
            .map(|e| (e.r#type.as_str(), e.name.as_deref(), e.uri.clone()))
            .collect();
        let at = |path: &str| format!("http://localhost:3200{base}{path}");
        assert_eq!(
            listed,
            [
                ("overlay_wmts_simple_png", None, at("")),
                ("overlay_wmts_simple_png", Some("fr"), at("/fr")),
                ("overlay_wmts_simple_png", Some("zht"), at("/zht")),
            ]
        );

        let (status, content_type, cached, tile) = get(format!("{base}/1/0/0.png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("image/png"));
        assert_eq!(
            cached.as_deref(),
            Some("public, max-age=31536000, immutable")
        );
        assert_eq!(tiny_skia::Pixmap::decode_png(&tile).unwrap().width(), 256);
        let (status, _, _, sharp) = get(format!("{base}/1/0/0@2x.png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(tiny_skia::Pixmap::decode_png(&sharp).unwrap().width(), 512);
        // With names in a language of the overlay's
        let (status, content_type, _, chinese) = get(format!("{base}/zht/1/0/0.png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(content_type.as_deref(), Some("image/png"));
        assert_ne!(chinese, tile);
        let (status, _, _, sharp) = get(format!("{base}/zht/1/0/0@2x.png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(tiny_skia::Pixmap::decode_png(&sharp).unwrap().width(), 512);
        // Empty tiles are tiles too
        let (status, _, cached, _) = get(format!("{base}/6/2/60.png")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            cached.as_deref(),
            Some("public, max-age=31536000, immutable")
        );

        for missing in [
            format!("{base}/1/0/0.jpg"),
            format!("{base}/1/0/0@3x.png"),
            format!("{base}/1/0/zero.png"),
            // Outside the zoom, and past the deepest
            format!("{base}/1/2/0.png"),
            format!("{base}/1/0/2.png"),
            format!("{base}/23/0/0.png"),
            // A language the overlay isn't in, and a tile that isn't in one
            format!("{base}/de/1/0/0.png"),
            format!("{base}/zht/1/2/0.png"),
            "/overlay/nowhere/0123456789abcdef/1/0/0.png".to_string(),
        ] {
            let (status, _, cached, _) = get(missing.clone()).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
            assert_eq!(cached.as_deref(), Some("public, max-age=60"), "{missing}");
        }

        std::fs::remove_dir_all(&fixture.dir).unwrap();
    }

    #[tokio::test]
    async fn packages_are_downloaded_as_tar_archives() {
        let (dir, _) = crate::download::tests::package_dir("handler");
        let layers = dir.join("layers");
        std::fs::create_dir_all(&layers).unwrap();
        // An instance of the bundled OWT-O template, whose packages are
        // the fixture's folder
        let source_root = format!(
            "file://{}/product_package_{{CONTENT_ROOT_TOKEN}}/",
            dir.display()
        );
        let instance = serde_json::json!({
            "template": "refined-ste-8.0-owt-o",
            "sourceRoot": source_root,
            "coverageTokens": ["34"],
            "baseGlobeTerrainUri": "file:///nowhere/terrain.3tz",
            "version": 0,
            "include": ["terrain"],
        });
        std::fs::write(layers.join("globe.json"), instance.to_string()).unwrap();
        let app_state = crate::app_state::tests::state(&layers).await;
        let app = axum::Router::new()
            .route(
                "/download/{id}/{file}",
                axum::routing::get(get_package_download),
            )
            .with_state(app_state)
            .layer(crate::compression());
        let request = |method: &str, path: &str, headers: &[(header::HeaderName, String)]| {
            let mut request = Request::builder()
                .method(method)
                .uri(path)
                // As browsers ask
                .header(header::ACCEPT_ENCODING, "gzip, zstd");
            for (name, value) in headers {
                request = request.header(name, value);
            }
            let app = app.clone();
            async move {
                let response = app
                    .oneshot(request.body(Body::empty()).unwrap())
                    .await
                    .unwrap();
                let (parts, body) = response.into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                (parts.status, parts.headers, body)
            }
        };
        let header_of = |headers: &HeaderMap, name: header::HeaderName| {
            headers.get(name).map(|v| v.to_str().unwrap().to_string())
        };

        let (status, headers, whole) = request("GET", "/download/globe/34694.tar", &[]).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(
            header_of(&headers, header::CONTENT_TYPE).as_deref(),
            Some("application/x-tar")
        );
        assert_eq!(
            header_of(&headers, header::CONTENT_DISPOSITION).as_deref(),
            Some("attachment; filename=\"product_package_34694.tar\"")
        );
        assert_eq!(header_of(&headers, header::CONTENT_ENCODING), None);
        assert_eq!(
            header_of(&headers, header::ACCEPT_RANGES).as_deref(),
            Some("bytes")
        );
        assert_eq!(
            header_of(&headers, header::CACHE_CONTROL).as_deref(),
            Some("no-store")
        );
        assert_eq!(
            header_of(&headers, header::CONTENT_LENGTH),
            Some(whole.len().to_string())
        );
        let etag = header_of(&headers, header::ETAG).unwrap();
        let mut read = tar::Archive::new(&whole[..]);
        assert_eq!(read.entries().unwrap().count(), 6);

        // HEAD: the length alone
        let (status, headers, body) = request("HEAD", "/download/globe/34694.tar", &[]).await;
        assert_eq!((status, body.len()), (StatusCode::OK, 0));
        assert_eq!(
            header_of(&headers, header::CONTENT_LENGTH),
            Some(whole.len().to_string())
        );

        // A range of it: carrying on a download that broke off
        let total = whole.len();
        let range = |r: &str| vec![(header::RANGE, r.to_string())];
        let (status, headers, part) =
            request("GET", "/download/globe/34694.tar", &range("bytes=1000-")).await;
        assert_eq!(status, StatusCode::PARTIAL_CONTENT);
        assert_eq!(part, whole[1000..]);
        assert_eq!(
            header_of(&headers, header::CONTENT_RANGE),
            Some(format!("bytes 1000-{}/{total}", total - 1))
        );
        assert_eq!(header_of(&headers, header::CONTENT_ENCODING), None);
        // Of this version of it: of another, the whole of this one
        let mut if_range = range("bytes=1000-");
        if_range.push((header::IF_RANGE, etag.clone()));
        let (status, _, part) = request("GET", "/download/globe/34694.tar", &if_range).await;
        assert_eq!(
            (status, part.len()),
            (StatusCode::PARTIAL_CONTENT, total - 1000)
        );
        if_range[1].1 = "\"another\"".to_string();
        let (status, _, part) = request("GET", "/download/globe/34694.tar", &if_range).await;
        assert_eq!((status, part.len()), (StatusCode::OK, total));
        let (status, headers, _) = request(
            "GET",
            "/download/globe/34694.tar",
            &range(&format!("bytes={total}-")),
        )
        .await;
        assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE);
        assert_eq!(
            header_of(&headers, header::CONTENT_RANGE),
            Some(format!("bytes */{total}"))
        );

        // Unchanged since it was last fetched
        let unchanged = [(header::IF_NONE_MATCH, etag.clone())];
        let (status, _, body) = request("GET", "/download/globe/34694.tar", &unchanged).await;
        assert_eq!((status, body.len()), (StatusCode::NOT_MODIFIED, 0));

        // Named as its folder is, as the page lists it: the same archive
        let (status, _, named) =
            request("GET", "/download/globe/product_package_34694.tar", &[]).await;
        assert_eq!((status, named == whole), (StatusCode::OK, true));

        // A package that isn't there, isn't the layer's, or isn't a package
        for missing in [
            "/download/globe/3469c.tar",
            "/download/globe/1f.tar",
            "/download/globe/3469.tar",
            "/download/globe/34694.zip",
            // Another folder's name for it
            "/download/globe/S2L7_34694.tar",
            "/download/nothing/34694.tar",
            // A layer: packages are an instance's
            "/download/globe.terrain/34694.tar",
        ] {
            let (status, _, _) = request("GET", missing, &[]).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{missing}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn the_download_page_lists_an_instances_packages_from_tokens() {
        let dir = std::env::temp_dir().join(format!("porter-download-page-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let instance = serde_json::json!({
            "template": "refined-ste-8.0-owt-o",
            "description": "A globe",
            "sourceRoot": "s3://bucket/globe/S2L7_{CONTENT_ROOT_TOKEN}/",
            "coverageTokens": ["34"],
            "baseGlobeTerrainUri": "s3://bucket/globe/terrain.3tz",
            "version": 0,
            "include": ["terrain"],
        });
        std::fs::write(dir.join("globe.json"), instance.to_string()).unwrap();
        std::fs::write(dir.join("plain.json"), crate::app_state::tests::VALID_LAYER).unwrap();
        let app = axum::Router::new()
            .route("/download", axum::routing::get(get_download_page))
            .route(
                "/download/download.js",
                axum::routing::get(get_download_script),
            )
            .route(
                "/download/instances.json",
                axum::routing::get(get_download_instances),
            )
            .route("/download/{id}", axum::routing::get(get_download_list))
            .with_state(crate::app_state::tests::state(&dir).await);
        let get = |path: String| {
            let app = app.clone();
            async move {
                let request = Request::builder().uri(path).body(Body::empty()).unwrap();
                let (parts, body) = app.oneshot(request).await.unwrap().into_parts();
                let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
                let content_type = parts
                    .headers
                    .get(header::CONTENT_TYPE)
                    .map(|v| v.to_str().unwrap().to_string());
                (parts.status, content_type, body)
            }
        };

        // The page, and its script, which isn't inline: the CSP has none
        let (status, content_type, page) = get("/download".into()).await;
        assert_eq!(
            (status, content_type.as_deref()),
            (StatusCode::OK, Some("text/html; charset=utf-8"))
        );
        assert!(
            String::from_utf8_lossy(&page)
                .contains(r#"<script src="download/download.js"></script>"#)
        );
        let (status, content_type, _) = get("/download/download.js".into()).await;
        assert_eq!(
            (status, content_type.as_deref()),
            (StatusCode::OK, Some("text/javascript; charset=utf-8"))
        );

        // The instances, not the layers of their own
        let (status, _, body) = get("/download/instances.json".into()).await;
        assert_eq!(status, StatusCode::OK);
        let instances: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            instances,
            serde_json::json!([
                { "id": "globe", "description": "A globe", "packageLevel": 7, "coverageTokens": ["34"] }
            ])
        );

        // What tokens come to, with the URLs of the packages
        let (status, _, body) =
            get("/download/globe?tokens=34694,%20S2L7_3469c%0A1f%20nope".into()).await;
        assert_eq!(status, StatusCode::OK);
        let list: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(
            list["packages"],
            serde_json::json!([
                { "token": "34694", "file": "S2L7_34694.tar", "url": "http://localhost:3200/download/globe/S2L7_34694.tar" },
                { "token": "3469c", "file": "S2L7_3469c.tar", "url": "http://localhost:3200/download/globe/S2L7_3469c.tar" },
            ])
        );
        let problems: Vec<_> = list["inputs"]
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i["problem"].as_str())
            .collect();
        assert_eq!(
            problems,
            [
                None,
                None,
                Some("outside the instance's coverage"),
                Some("not an S2 token")
            ]
        );
        // As a list of URLs, for download tools
        let (status, content_type, body) =
            get("/download/globe?tokens=34694+3469c&format=txt".into()).await;
        assert_eq!(
            (status, content_type.as_deref()),
            (StatusCode::OK, Some("text/plain; charset=utf-8"))
        );
        assert_eq!(
            String::from_utf8_lossy(&body),
            "http://localhost:3200/download/globe/S2L7_34694.tar\nhttp://localhost:3200/download/globe/S2L7_3469c.tar\n"
        );
        // Of instances only
        let (status, _, _) = get("/download/plain?tokens=34694".into()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _, _) = get("/download/nothing?tokens=34694".into()).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
