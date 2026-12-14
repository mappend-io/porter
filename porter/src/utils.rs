use crate::s2_utils::{cell_id_from_face_level_col_row, is_valid_cell};
use crate::tiles3d;
use anyhow::Result;
use glam::{DMat4, DVec3};
use iri_string::types::{UriAbsoluteStr, UriAbsoluteString, UriReferenceStr};
use resource_io::ResourceLoader;
use s2::cellid::CellID;
use serde::{Deserialize, Serialize};

/// The S2 cell of a tile, as packages name it: `{ "face": 1, "level": 7,
/// "index": [106, 102] }`
#[derive(Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TileExtMaxarGrid {
    face: i32,
    index: [i32; 2],
    level: i32,
}

fn uri_relative_to_base_dir(resolved: &str, base_uri: &UriAbsoluteStr) -> String {
    let base_str = base_uri.as_str();
    let base_dir = base_str
        .rfind('/')
        .map(|i| &base_str[..=i])
        .unwrap_or(base_str);

    let base_segments: Vec<&str> = base_dir.split('/').collect();
    let resolved_segments: Vec<&str> = resolved.split('/').collect();

    // Find where base_dir and resolved diverge
    let diverge_at = base_segments
        .iter()
        .zip(resolved_segments.iter())
        .take_while(|(a, b)| a == b)
        .count();

    // The relative path is everything in resolved from the divergence point
    resolved_segments[diverge_at..].join("/")
}

fn rewrite_tile_uris_relative_to_root(
    tile: &mut tiles3d::Tile,
    tile_base_uri: &UriAbsoluteStr,
    root_tileset_uri: &UriAbsoluteStr,
) -> Result<()> {
    if let Some(content) = &mut tile.content {
        // Resolve relative to where the tile is actually located
        let relative = UriReferenceStr::new(&content.uri)?;
        let resolved = relative.resolve_against(tile_base_uri).to_string();

        // Make it relative to the root tileset's base directory
        content.uri = uri_relative_to_base_dir(&resolved, root_tileset_uri);
    }

    for child in &mut tile.children {
        rewrite_tile_uris_relative_to_root(child, tile_base_uri, root_tileset_uri)?;
    }

    Ok(())
}

/// The package's tile for `cell`, made the root of the package's tileset: the
/// tileset Porter serves at the package root, `c/{token}/tileset.json`, for a
/// package whose tileset is at `root_tileset_uri`. The tile is found by its
/// `MAXAR_grid` cell, through the package's external tilesets. A package
/// whose tiles don't name their cells is served with its own root. `None` if
/// there's no package there.
pub async fn get_package_tileset(
    resource_loader: ResourceLoader,
    root_tileset_uri: &UriAbsoluteStr,
    cell: CellID,
) -> Result<Option<tiles3d::Tileset>> {
    let bytes = match resource_loader.read_async(root_tileset_uri).await {
        Ok(bytes) => bytes,
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    let root_tileset = serde_json::from_slice::<tiles3d::Tileset>(&bytes)?;

    let Some((mut tile, tile_base_uri)) = find_cell_tile(
        resource_loader.clone(),
        root_tileset_uri,
        &root_tileset.root,
        cell,
    )
    .await?
    else {
        return Ok(Some(root_tileset));
    };

    // The tile may come from an external tileset elsewhere in the package,
    // e.g. 1/4/13/12.json, referring to its children as ../../../1/8/212/204.json.
    // Served from the package root, they are 1/8/212/204.json.
    rewrite_tile_uris_relative_to_root(&mut tile, &tile_base_uri, root_tileset_uri)?;

    Ok(Some(tiles3d::Tileset {
        root: tile,
        ..root_tileset
    }))
}

/// The S2 cell a tile names in its `MAXAR_grid` extension, if any
pub fn maxar_grid_cell(tile: &tiles3d::Tile) -> Option<CellID> {
    let grid = tile
        .root_property
        .get_extension::<TileExtMaxarGrid>("MAXAR_grid")?;
    let [col, row] = grid.index;
    let face = u8::try_from(grid.face).ok()?;
    is_valid_cell(face, grid.level, col, row)
        .then(|| cell_id_from_face_level_col_row(face, grid.level, col, row))
}

/// The tile for `cell` under `tile`, and the URI of the tileset holding it.
/// Only tiles whose cell holds `cell`, or that don't name one, are searched,
/// so the search reads one branch of the package.
#[async_recursion::async_recursion]
async fn find_cell_tile(
    resource_loader: ResourceLoader,
    base_uri: &UriAbsoluteStr,
    tile: &tiles3d::Tile,
    cell: CellID,
) -> Result<Option<(tiles3d::Tile, UriAbsoluteString)>> {
    if let Some(tile_cell) = maxar_grid_cell(tile) {
        if tile_cell == cell {
            return Ok(Some((tile.clone(), base_uri.to_owned())));
        }
        if !tile_cell.contains(&cell) {
            return Ok(None);
        }
    }

    if let Some(content) = &tile.content
        && content.uri.ends_with(".json")
    {
        let relative = UriReferenceStr::new(&content.uri)?;
        let resolved_external_uri = relative.resolve_against(base_uri).to_string();
        let external_uri = UriAbsoluteStr::new(&resolved_external_uri)?;
        let bytes = resource_loader.read_async(external_uri).await?;
        let external_tileset = serde_json::from_slice::<tiles3d::Tileset>(&bytes)?;
        if let Some(found) = find_cell_tile(
            resource_loader.clone(),
            external_uri,
            &external_tileset.root,
            cell,
        )
        .await?
        {
            return Ok(Some(found));
        }
    }

    for child in &tile.children {
        if let Some(found) = find_cell_tile(resource_loader.clone(), base_uri, child, cell).await? {
            return Ok(Some(found));
        }
    }

    Ok(None)
}

/// The response status for a failed source read: 404 if the resource doesn't
/// exist, 502 if reading it failed (worth retrying, so never cached)
pub fn read_error_status(e: &resource_io::Error) -> axum::http::StatusCode {
    if e.is_not_found() {
        axum::http::StatusCode::NOT_FOUND
    } else {
        tracing::warn!("Source read failed: {e}");
        axum::http::StatusCode::BAD_GATEWAY
    }
}

pub fn sniff_content_type(bytes: &[u8]) -> &'static str {
    if bytes.starts_with(b"glTF") {
        return "model/gltf-binary";
    }
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return "image/png";
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return "image/jpeg";
    }
    let trimmed = bytes
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(0);
    if bytes.get(trimmed) == Some(&b'{') {
        return "application/json";
    }
    "application/octet-stream"
}

// WGS84 ellipsoid parameters
const WGS84_A: f64 = 6_378_137.0;
const WGS84_F: f64 = 1.0 / 298.257_223_563;
const WGS84_E2: f64 = WGS84_F * (2.0 - WGS84_F);

fn geodetic_to_ecef(lon_deg: f64, lat_deg: f64, height_m: f64) -> DVec3 {
    let lon = lon_deg.to_radians();
    let lat = lat_deg.to_radians();

    let (sin_lat, cos_lat) = lat.sin_cos();
    let (sin_lon, cos_lon) = lon.sin_cos();

    let n = WGS84_A / (1.0 - WGS84_E2 * sin_lat * sin_lat).sqrt();

    DVec3::new(
        (n + height_m) * cos_lat * cos_lon,
        (n + height_m) * cos_lat * sin_lon,
        (n * (1.0 - WGS84_E2) + height_m) * sin_lat,
    )
}

/// Return (east, north, up) orthonormal basis vectors at point
/// TODO: Add elevation to shift enu origin
fn enu_basis(lon_deg: f64, lat_deg: f64) -> (DVec3, DVec3, DVec3) {
    let lon = lon_deg.to_radians();
    let lat = lat_deg.to_radians();
    let (sin_lat, cos_lat) = lat.sin_cos();
    let (sin_lon, cos_lon) = lon.sin_cos();

    let east = DVec3::new(-sin_lon, cos_lon, 0.0);
    let north = DVec3::new(-sin_lat * cos_lon, -sin_lat * sin_lon, cos_lat);
    let up = DVec3::new(cos_lat * cos_lon, cos_lat * sin_lon, sin_lat);

    (east, north, up)
}

pub fn local_to_ecef(lon_deg: f64, lat_deg: f64, height_m: f64) -> DMat4 {
    let origin = geodetic_to_ecef(lon_deg, lat_deg, height_m);
    let (east, north, up) = enu_basis(lon_deg, lat_deg);

    // Columns: local X-axis, local Y-axis, local Z-axis, translation.
    DMat4::from_cols(
        east.extend(0.0),     // local +X → East
        up.extend(0.0),       // local +Y → Up
        (-north).extend(0.0), // local +Z → South (so -Z is North = "forward" in glTF)
        origin.extend(1.0),   // translation to ECEF position
    )
}

pub fn local_to_ecef_with_rotation(
    lon_deg: f64,
    lat_deg: f64,
    elev_m: f64,
    _rot_x_deg: f64,
    rot_y_deg: f64,
    _rot_z_deg: f64,
) -> DMat4 {
    let placement = local_to_ecef(lon_deg, lat_deg, elev_m);
    // TODO: Make sure caller is mapping AOO to this rotation properly
    let heading = DMat4::from_rotation_y(-rot_y_deg.to_radians());
    placement * heading
}

#[cfg(test)]
mod tests {
    use super::*;
    use resource_io::ResourceLoaderConfig;
    use serde_json::json;

    fn grid(level: i32, col: i32, row: i32) -> serde_json::Value {
        json!({ "MAXAR_grid": { "face": 1, "level": level, "index": [col, row] } })
    }

    fn region() -> serde_json::Value {
        json!({ "region": [2.09, 0.41, 2.11, 0.42, -63.5, 1407.2] })
    }

    /// Writes `files` as a package directory and returns its tileset's URI
    fn package(name: &str, files: &[(&str, serde_json::Value)]) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("porter-{name}-{}", std::process::id()));
        for (path, json) in files {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, json.to_string()).unwrap();
        }
        let uri = format!("file://{}/tileset.json", dir.display());
        (dir, uri)
    }

    async fn package_tileset(uri: &str) -> Result<Option<tiles3d::Tileset>> {
        let loader = ResourceLoader::new(ResourceLoaderConfig::default()).await;
        get_package_tileset(
            loader,
            UriAbsoluteStr::new(uri).unwrap(),
            CellID::from_token("34694"),
        )
        .await
    }

    #[tokio::test]
    async fn package_tilesets_are_rooted_at_the_package_cell() {
        // Like a vector package: a root without a cell, then its ancestors' tiles
        // down to the package cell, 1/7/106/102, in external tilesets. Tilesets
        // that don't hold the package cell, and those below it, aren't written:
        // reading them would fail the test.
        let (dir, uri) = package(
            "package-tileset",
            &[
                (
                    "tileset.json",
                    json!({
                        "asset": { "version": "1.1" },
                        "geometricError": 131072.0,
                        "metadata": { "class": "tileset", "properties": { "content_type": "VECTOR" } },
                        "root": {
                            "boundingVolume": region(), "geometricError": 131072.0,
                            "refine": "REPLACE",
                            "children": [{
                                "boundingVolume": region(), "geometricError": 131072.0,
                                "content": { "uri": "1/0/0/0.json" }, "extensions": grid(0, 0, 0)
                            }]
                        }
                    }),
                ),
                (
                    "1/0/0/0.json",
                    json!({
                        "asset": { "version": "1.1" }, "geometricError": 131072.0,
                        "root": {
                            "boundingVolume": region(), "geometricError": 131072.0,
                            "extensions": grid(0, 0, 0),
                            "children": [
                                {
                                    "boundingVolume": region(), "geometricError": 8192.0,
                                    "content": { "uri": "../../../1/4/12/12.json" },
                                    "extensions": grid(4, 12, 12)
                                },
                                {
                                    "boundingVolume": region(), "geometricError": 8192.0,
                                    "content": { "uri": "../../../1/4/13/12.json" },
                                    "extensions": grid(4, 13, 12)
                                }
                            ]
                        }
                    }),
                ),
                (
                    "1/4/13/12.json",
                    json!({
                        "asset": { "version": "1.1" }, "geometricError": 8192.0,
                        "root": {
                            "boundingVolume": region(), "geometricError": 8192.0,
                            "extensions": grid(4, 13, 12),
                            "children": [{
                                "boundingVolume": region(), "geometricError": 1024.0,
                                "extensions": grid(7, 106, 102),
                                "children": [{
                                    "boundingVolume": region(), "geometricError": 512.0,
                                    "content": { "uri": "../../../1/8/212/204.json" },
                                    "extensions": grid(8, 212, 204)
                                }]
                            }]
                        }
                    }),
                ),
            ],
        );

        let tileset = package_tileset(&uri).await;
        std::fs::remove_dir_all(&dir).unwrap();
        let tileset = tileset.unwrap().unwrap();

        assert_eq!(
            maxar_grid_cell(&tileset.root),
            Some(CellID::from_token("34694"))
        );
        assert_eq!(tileset.root.geometric_error, 1024.0);
        // Relative to the package root, where Porter serves this tileset
        assert_eq!(
            tileset.root.children[0].content.as_ref().unwrap().uri,
            "1/8/212/204.json"
        );
        // The package's tileset properties are kept
        assert!(tileset.root_property.other.contains_key("metadata"));
        assert_eq!(tileset.geometric_error, 131072.0);
    }

    #[tokio::test]
    async fn packages_rooted_at_their_cell_or_without_cells_are_served_as_they_are() {
        // Like a terrain package: the root is the package cell's tile
        let (dir, uri) = package(
            "package-root-cell",
            &[(
                "tileset.json",
                json!({
                    "asset": { "version": "1.1" }, "geometricError": 131072.0,
                    "root": {
                        "boundingVolume": region(), "geometricError": 1024.0,
                        "content": { "uri": "1/7/106/102.glb" },
                        "extensions": grid(7, 106, 102),
                        "children": [{
                            "boundingVolume": region(), "geometricError": 512.0,
                            "content": { "uri": "1/8/212/204.json" },
                            "extensions": grid(8, 212, 204)
                        }]
                    }
                }),
            )],
        );
        let tileset = package_tileset(&uri).await;
        std::fs::remove_dir_all(&dir).unwrap();
        let tileset = tileset.unwrap().unwrap();
        assert_eq!(tileset.root.content.unwrap().uri, "1/7/106/102.glb");
        assert_eq!(
            tileset.root.children[0].content.as_ref().unwrap().uri,
            "1/8/212/204.json"
        );

        // No cells: the package's own root
        let (dir, uri) = package(
            "package-no-cells",
            &[(
                "tileset.json",
                json!({
                    "asset": { "version": "1.1" }, "geometricError": 500.0,
                    "root": {
                        "boundingVolume": region(), "geometricError": 250.0,
                        "content": { "uri": "model.glb" }
                    }
                }),
            )],
        );
        let tileset = package_tileset(&uri).await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            tileset.unwrap().unwrap().root.content.unwrap().uri,
            "model.glb"
        );
    }

    #[tokio::test]
    async fn missing_packages_have_no_tileset() {
        let tileset = package_tileset("file:///nowhere/product_package_34694/tileset.json")
            .await
            .unwrap();
        assert!(tileset.is_none());
    }
}
