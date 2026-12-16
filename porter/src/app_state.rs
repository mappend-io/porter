use crate::config::Config;
use crate::heights::{BaseGlobeHeights, CellHeights, DEFAULT_HEIGHTS_ABOVE, DEFAULT_HEIGHTS_BELOW};
use crate::layer_definition::LayerDefinition;
use crate::overlay::OverlayDefinition;
use anyhow::{Context, Result, anyhow, bail};
use axum::http::StatusCode;
use iri_string::types::{UriAbsoluteStr, UriReferenceStr};
use moka::future::Cache;
use resource_io::ResourceLoader;
use s2::cellid::CellID;
use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use templates::Template;
use templates::instance::Instance;

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub resource_loader: ResourceLoader,
    pub layer_definition_cache: Arc<Cache<String, Arc<LayerDefinition>>>,
    /// The files in the layer config folder, by name without `.json`
    pub config_file_cache: Arc<Cache<String, Arc<ConfigFile>>>,
    pub inline_owt_referenced_models_sources: crate::inline_owt_referenced_models::SourceCache,
    pub raster_source_cache: terrarium::RasterSourceCache,
    pub base_globe_heights: BaseGlobeHeights,
    pub vector_tiles: crate::vector_tiles::VectorTiles,
    pub overlays: crate::overlay::Overlays,
    pub downloads: crate::download::Downloads,
}

/// A file in the layer config folder
pub enum ConfigFile {
    /// A layer config, its id the file's name
    Layer(Box<LayerDefinition>),
    /// An instance of a template, expanded into its layers, their ids
    /// `{file name}.{layer name}`
    Instance {
        /// Where each package is, `{CONTENT_ROOT_TOKEN}` and all: its root
        source_root: String,
        description: Option<String>,
        layers: Vec<LayerDefinition>,
    },
    /// An overlay, its id the file's name: not a layer of packages, but
    /// vector files drawn as tiles
    Overlay(Arc<OverlayDefinition>),
}

impl ConfigFile {
    fn layer_ids(&self) -> Vec<String> {
        match self {
            ConfigFile::Layer(def) => vec![def.id.clone()],
            ConfigFile::Instance { layers, .. } => {
                layers.iter().map(|def| def.id.clone()).collect()
            }
            ConfigFile::Overlay(_) => vec![],
        }
    }
}

/// A config file's name, or an instance's
fn is_valid_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// A template layer's name, like `Population.BuildingPnt`, or a template's id,
/// like `refined-ste-8.0`: identifiers joined by `.`
fn is_valid_dotted(s: &str) -> bool {
    s.split('.').all(is_valid_identifier)
}

/// The bytes of `path` under the layer config URI, read directly rather than
/// through the block cache: they're cached as config files, for the layer
/// definition TTL
async fn read_config_path(
    config: &Config,
    resource_loader: &ResourceLoader,
    path: &str,
) -> Result<bytes::Bytes, resource_io::Error> {
    let bad_uri = |e: &dyn std::fmt::Display| resource_io::Error::BadUri(e.to_string());
    let root = UriAbsoluteStr::new(&config.layer_config_uri).map_err(|e| bad_uri(&e))?;
    let relative = UriReferenceStr::new(path).map_err(|e| bad_uri(&e))?;
    let resolved = relative.resolve_against(root).to_string();
    let absolute = UriAbsoluteStr::new(&resolved).map_err(|e| bad_uri(&e))?;
    resource_loader.read_async_uncached(absolute).await
}

/// The template `id`: `templates/{id}.json` under the layer config URI if
/// there is one, else the one bundled with Porter
async fn read_template(
    config: &Config,
    resource_loader: &ResourceLoader,
    id: &str,
) -> Result<Template> {
    if !is_valid_dotted(id) {
        bail!("Invalid template id {id:?}");
    }
    match read_config_path(config, resource_loader, &format!("templates/{id}.json")).await {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("Template templates/{id}.json doesn't parse")),
        Err(e) if e.is_not_found() => templates::bundled(id)
            .cloned()
            .ok_or_else(|| anyhow!("No template {id}, bundled or in templates/")),
        Err(e) => Err(e).with_context(|| format!("Could not read templates/{id}.json")),
    }
}

/// `{name}.json` under the layer config URI: a layer config, or an instance,
/// expanded
async fn read_config_file(
    config: &Config,
    resource_loader: &ResourceLoader,
    name: &str,
) -> Result<ConfigFile> {
    if !is_valid_identifier(name) {
        bail!("Invalid id, must be a valid identifier");
    }
    let bytes = read_config_path(config, resource_loader, &format!("{name}.json")).await?;
    let json: serde_json::Value = serde_json::from_slice(&bytes)?;
    if json.get("overlay").is_some() {
        let mut overlay: OverlayDefinition =
            serde_json::from_value(json).context("Not a valid overlay")?;
        overlay.validate().map_err(anyhow::Error::msg)?;
        overlay.id = name.to_string();
        return Ok(ConfigFile::Overlay(Arc::new(overlay)));
    }
    if json.get("template").is_none() {
        let mut def = serde_json::from_value::<LayerDefinition>(json)?;
        def.validate().map_err(anyhow::Error::msg)?;
        def.id = name.to_string();
        return Ok(ConfigFile::Layer(Box::new(def)));
    }

    let instance: Instance = serde_json::from_value(json).context("Not a valid instance")?;
    let template = read_template(config, resource_loader, &instance.template).await?;
    let mut defs = vec![];
    for layer in instance.expand(name, &template)? {
        let mut def = serde_json::from_value::<LayerDefinition>(layer.config.into())
            .with_context(|| format!("Layer {} doesn't parse", layer.id))?;
        def.validate()
            .map_err(|e| anyhow!("Layer {}: {e}", layer.id))?;
        def.id = layer.id;
        def.instance = Some(name.to_string());
        defs.push(def);
    }
    Ok(ConfigFile::Instance {
        source_root: instance.source_root,
        description: instance.description,
        layers: defs,
    })
}

impl AppState {
    /// The config file `name`, cached for the layer definition TTL
    async fn config_file(&self, name: &str) -> Result<Arc<ConfigFile>> {
        let config = self.config.clone();
        let resource_loader = self.resource_loader.clone();
        let owned = name.to_string();
        self.config_file_cache
            .try_get_with(owned.clone(), async move {
                read_config_file(&config, &resource_loader, &owned)
                    .await
                    .map(Arc::new)
            })
            .await
            .map_err(|e| anyhow!("{e:#}"))
    }

    /// The layer `id` as its config file gives it, before its heights are
    /// resolved: a layer config's, or an instance's layer
    async fn find_layer(&self, id: &str) -> Result<LayerDefinition> {
        let (name, layer) = match id.split_once('.') {
            Some((name, layer)) => (name, Some(layer)),
            None => (id, None),
        };
        if !is_valid_identifier(name) || layer.is_some_and(|l| !is_valid_dotted(l)) {
            bail!("Invalid id, must be a valid identifier");
        }
        match (&*self.config_file(name).await?, layer) {
            (ConfigFile::Layer(def), None) => Ok((**def).clone()),
            (ConfigFile::Instance { layers, .. }, Some(_)) => layers
                .iter()
                .find(|def| def.id == id)
                .cloned()
                .ok_or_else(|| anyhow!("Instance {name} has no layer {id}")),
            (ConfigFile::Layer(_), Some(_)) => bail!("{name} is a layer, not an instance"),
            (ConfigFile::Instance { .. }, None) => {
                bail!("{name} is an instance: its layers are {name}.{{layer}}")
            }
            (ConfigFile::Overlay(_), _) => bail!("{name} is an overlay, not a layer"),
        }
    }

    /// The base globe giving `def`'s heights: its `heightsLayer`'s, or its
    /// own. The heights layer comes from its config file, not the layer cache,
    /// so layers naming each other (or themselves) don't wait on each other's
    /// loads.
    async fn heights_base_globe_uri(&self, def: &LayerDefinition) -> Option<String> {
        let other = match &def.heights_layer {
            Some(other) if *other != def.id => other,
            _ => return def.base_globe_terrain_uri.clone(),
        };
        match self.find_layer(other).await {
            Ok(other_def) if other_def.base_globe_terrain_uri.is_some() => {
                other_def.base_globe_terrain_uri
            }
            Ok(_) => {
                tracing::warn!(
                    "Layer {}'s heightsLayer {other} has no baseGlobeTerrainUri, so the tiles \
                     above its packages have no heights",
                    def.id
                );
                None
            }
            Err(e) => {
                tracing::warn!(
                    "Layer {}'s heightsLayer {other} could not be loaded, so the tiles above its \
                     packages have no heights: {e:#}",
                    def.id
                );
                None
            }
        }
    }

    /// Where the instance `id`'s packages are, its `sourceRoot`, and one of
    /// its layers: they all have its packages' level and coverage
    pub async fn get_instance_packages(&self, id: &str) -> Result<(String, LayerDefinition)> {
        if !is_valid_identifier(id) {
            bail!("Invalid id, must be a valid identifier");
        }
        match &*self.config_file(id).await? {
            ConfigFile::Instance {
                source_root,
                layers,
                ..
            } => match layers.first() {
                Some(layer) => Ok((source_root.clone(), layer.clone())),
                None => bail!("{id} has no layers"),
            },
            _ => bail!("{id} isn't an instance"),
        }
    }

    /// Every instance under the layer config URI that loads, by id: its
    /// description, and one of its layers, which all have its packages'
    /// level and coverage
    pub async fn get_instances(&self) -> Result<Vec<(String, Option<String>, LayerDefinition)>> {
        let names = self.config_file_names().await?;
        let files =
            futures::future::join_all(names.iter().map(|name| self.config_file(name))).await;
        let mut instances: Vec<_> = names
            .into_iter()
            .zip(files)
            .filter_map(|(name, file)| match &*file.ok()? {
                ConfigFile::Instance {
                    description,
                    layers,
                    ..
                } => Some((name, description.clone(), layers.first()?.clone())),
                _ => None,
            })
            .collect();
        instances.sort_by(|a, b| a.0.cmp(&b.0));
        Ok(instances)
    }

    /// The overlay `id`, if a config file by that name is one
    pub async fn get_overlay(&self, id: &str) -> Result<Arc<OverlayDefinition>> {
        if !is_valid_identifier(id) {
            bail!("Invalid id, must be a valid identifier");
        }
        match &*self.config_file(id).await? {
            ConfigFile::Overlay(overlay) => Ok(overlay.clone()),
            _ => bail!("{id} is not an overlay"),
        }
    }

    /// The names of the files in the layer config folder, without `.json`
    async fn config_file_names(&self) -> Result<Vec<String>> {
        let root_uri = UriAbsoluteStr::new(&self.config.layer_config_uri)?;
        let items = self
            .resource_loader
            .list_items_nonrecursive_async(root_uri)
            .await?;
        Ok(items
            .into_iter()
            .filter(|item| item.ends_with(".json"))
            .filter_map(|item| {
                std::path::Path::new(&item)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_string())
            })
            .collect())
    }

    pub async fn get_layer_definition(&self, id: &str) -> Result<Arc<LayerDefinition>> {
        let this = self.clone();
        let id_owned = id.to_string();
        self.layer_definition_cache
            .try_get_with(id_owned.clone(), async move {
                let mut def = this.find_layer(&id_owned).await?;
                def.heights_base_globe_uri = this.heights_base_globe_uri(&def).await;
                Ok::<_, anyhow::Error>(Arc::new(def))
            })
            .await
            .map_err(|e| anyhow!(e))
            .context("Could not fetch layer definition")
    }

    /// Heights for `cells`, of a tile Porter builds for `layer`: from the
    /// layer's base globe, with its margins. Without a base globe, cells
    /// get the full range. A base globe that can't be read is a 502, so tiles
    /// aren't cached without the heights they should have.
    pub async fn cell_heights(
        &self,
        layer: &LayerDefinition,
        cells: Vec<CellID>,
    ) -> Result<CellHeights, StatusCode> {
        let Some(base_globe_uri) = &layer.heights_base_globe_uri else {
            return Ok(CellHeights::default());
        };
        let below = layer.heights_below.unwrap_or(DEFAULT_HEIGHTS_BELOW);
        let above = layer.heights_above.unwrap_or(DEFAULT_HEIGHTS_ABOVE);
        let lookups = cells.into_iter().map(|cell| async move {
            let range = self.base_globe_heights.range(base_globe_uri, cell).await;
            (cell, range)
        });
        let mut ranges = HashMap::new();
        for (cell, range) in futures::future::join_all(lookups).await {
            match range {
                Ok(Some(range)) => {
                    ranges.insert(cell, range);
                }
                Ok(None) => {}
                Err(e) => {
                    tracing::warn!(
                        "Heights for layer {} from {base_globe_uri} failed: {e:#}",
                        layer.id
                    );
                    return Err(StatusCode::BAD_GATEWAY);
                }
            }
        }
        Ok(CellHeights::new(ranges, below, above))
    }

    /// Open every layer's base globe, as heights and raster backfill read
    /// them, so the first requests don't wait on it: opening an archive reads
    /// its whole index, 22MB for the OWT base globe, seconds from S3
    pub async fn open_base_globes(&self) {
        let layers = match self.get_layer_definitions().await {
            Ok(layers) => layers,
            Err(e) => {
                tracing::warn!("Could not list layers to open their base globes: {e:#}");
                return;
            }
        };
        let uris: std::collections::BTreeSet<String> = layers
            .iter()
            .flat_map(|def| [&def.heights_base_globe_uri, &def.base_globe_terrain_uri])
            .flatten()
            .cloned()
            .collect();
        futures::future::join_all(uris.into_iter().map(|uri| async move {
            let started = std::time::Instant::now();
            // Reads its tileset, through its index
            match self
                .base_globe_heights
                .range(&uri, CellID::from_face(0))
                .await
            {
                Ok(_) => tracing::info!(
                    "Opened base globe {uri} in {:.1}s",
                    started.elapsed().as_secs_f64()
                ),
                Err(e) => tracing::warn!("Could not open base globe {uri}: {e:#}"),
            }
        }))
        .await;
    }

    /// Every layer under the layer config URI that loads: each layer config,
    /// and each instance's layers. A file or layer that doesn't load
    /// (unreadable, invalid JSON, options this version doesn't support, a
    /// missing template) is logged and left out, so one broken definition
    /// doesn't take down the others. Failing to list the layer config URI is
    /// still an error.
    pub async fn get_layer_definitions(&self) -> Result<Vec<Arc<LayerDefinition>>> {
        Ok(self.get_layers_and_overlays().await?.0)
    }

    /// Every layer under the layer config URI that loads, as
    /// `get_layer_definitions` gives them, and every overlay, from listing
    /// the config files once
    pub async fn get_layers_and_overlays(
        &self,
    ) -> Result<(Vec<Arc<LayerDefinition>>, Vec<Arc<OverlayDefinition>>)> {
        let names = self.config_file_names().await?;

        let files = futures::future::join_all(names.into_iter().map(|name| async move {
            let file = self.config_file(&name).await;
            (name, file)
        }))
        .await;
        let overlays = files
            .iter()
            .filter_map(|(_, file)| match &**file.as_ref().ok()? {
                ConfigFile::Overlay(overlay) => Some(overlay.clone()),
                _ => None,
            })
            .collect();
        let ids: Vec<String> = files
            .into_iter()
            .flat_map(|(name, file)| match file {
                Ok(file) => file.layer_ids(),
                Err(e) => {
                    tracing::warn!("Skipping layer {name}: {e:#}");
                    vec![]
                }
            })
            .collect();

        let results = futures::future::join_all(ids.into_iter().map(|id| async move {
            let result = self.get_layer_definition(&id).await;
            (id, result)
        }))
        .await;
        let definitions: Vec<Arc<LayerDefinition>> = results
            .into_iter()
            .filter_map(|(id, result)| match result {
                Ok(def) => Some(def),
                Err(e) => {
                    tracing::warn!("Skipping layer {id}: {e:#}");
                    None
                }
            })
            .collect();

        // Cesium ion clients find layers by asset id
        let mut by_asset_id: BTreeMap<i64, Vec<&str>> = BTreeMap::new();
        for def in &definitions {
            by_asset_id.entry(def.asset_id).or_default().push(&def.id);
        }
        // Said once a process: /layers is asked for often
        static WARNED: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<String>>> =
            std::sync::LazyLock::new(Default::default);
        for (asset_id, ids) in by_asset_id.iter().filter(|(_, ids)| ids.len() > 1) {
            let message = format!(
                "Layers {} share asset id {asset_id}: Cesium ion clients get the first",
                ids.join(", ")
            );
            if WARNED
                .lock()
                .is_ok_and(|mut warned| warned.insert(message.clone()))
            {
                tracing::warn!("{message}");
            }
        }
        Ok((definitions, overlays))
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use clap::Parser;
    use resource_io::ResourceLoaderConfig;

    pub(crate) const VALID_LAYER: &str = r#"{
        "sourceUriContentTemplate": "file:///nowhere/{CONTENT_ROOT_TOKEN}/terrain.3tz",
        "sourceS2ContentPackageLevel": 7,
        "sourceS2ContentMinLevel": 7,
        "sourceS2ContentMaxLevel": 12,
        "sourceS2ContentExtension": "glb",
        "sourceS2ContentCoverageTokens": ["1"],
        "rootGeometricError": 131072,
        "tilesetRootProperty": {},
        "tilesetExtensionsUsed": [],
        "tilesetExtensionsRequired": [],
        "version": 0,
        "assetId": 0
    }"#;

    pub(crate) async fn state(layer_dir: &std::path::Path) -> AppState {
        let config = Config::parse_from([
            "porter",
            "--base-url",
            "http://localhost:3200",
            "--layer-config-uri",
            &format!("file://{}/", layer_dir.display()),
        ]);
        AppState {
            overlays: Default::default(),
            downloads: Default::default(),
            vector_tiles: crate::vector_tiles::VectorTiles::new(
                config.vector_source_cache_size.as_u64(),
                config.vector_tile_cache_size.as_u64(),
            ),
            raster_source_cache: terrarium::RasterSourceCache::new(
                config.raster_source_cache_size.as_u64(),
            ),
            config,
            resource_loader: ResourceLoader::new(ResourceLoaderConfig::default()).await,
            layer_definition_cache: Arc::new(Cache::new(16)),
            config_file_cache: Arc::new(Cache::new(16)),
            inline_owt_referenced_models_sources: Default::default(),
            base_globe_heights: BaseGlobeHeights::new(
                ResourceLoader::new(ResourceLoaderConfig::default()).await,
            ),
        }
    }

    #[tokio::test]
    async fn layer_listing_skips_broken_layers() {
        let dir = std::env::temp_dir().join(format!("porter-layer-listing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("good.json"), VALID_LAYER).unwrap();
        std::fs::write(dir.join("not-json.json"), "{").unwrap();
        // An option this version doesn't know, as from a newer config
        let unknown_option = VALID_LAYER.replacen(
            r#""version": 0"#,
            r#""version": 0, "contentTransforms": [{"name": "inline_owt_referenced_models", "noSuchOption": 1}]"#,
            1,
        );
        std::fs::write(dir.join("unknown-option.json"), unknown_option).unwrap();

        let state = state(&dir).await;
        let layers = state.get_layer_definitions().await;
        std::fs::remove_dir_all(&dir).unwrap();

        let ids: Vec<_> = layers.unwrap().iter().map(|l| l.id.clone()).collect();
        assert_eq!(ids, vec!["good"]);
    }

    #[tokio::test]
    async fn heights_come_from_the_heights_layer_or_the_layers_own_base_globe() {
        let dir = std::env::temp_dir().join(format!("porter-heights-layer-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let layer = |extra: &str| {
            VALID_LAYER.replacen(r#""version": 0"#, &format!(r#""version": 0{extra}"#), 1)
        };
        let globe = r#", "baseGlobeTerrainUri": "file:///globe/terrain.3tz""#;
        let files = [
            ("terrain", layer(globe)),
            ("vectors", layer(r#", "heightsLayer": "terrain""#)),
            ("plain", layer("")),
            ("no-globe", layer(r#", "heightsLayer": "plain""#)),
            ("missing", layer(r#", "heightsLayer": "no-such-layer""#)),
            // Naming itself, or each other, doesn't wait on its own load
            (
                "itself",
                layer(&format!(r#"{globe}, "heightsLayer": "itself""#)),
            ),
            (
                "ping",
                layer(&format!(r#"{globe}, "heightsLayer": "pong""#)),
            ),
            (
                "pong",
                layer(&format!(r#"{globe}, "heightsLayer": "ping""#)),
            ),
        ];
        for (id, json) in &files {
            std::fs::write(dir.join(format!("{id}.json")), json).unwrap();
        }

        let state = state(&dir).await;
        let mut resolved = vec![];
        for (id, _) in &files {
            let def = state.get_layer_definition(id).await.unwrap();
            resolved.push((*id, def.heights_base_globe_uri.clone(), def.hash()));
        }
        std::fs::remove_dir_all(&dir).unwrap();

        let globe = Some("file:///globe/terrain.3tz".to_string());
        let uris: Vec<_> = resolved
            .iter()
            .map(|(id, uri, _)| (*id, uri.clone()))
            .collect();
        assert_eq!(
            uris,
            [
                ("terrain", globe.clone()),
                ("vectors", globe.clone()),
                ("plain", None),
                ("no-globe", None),
                ("missing", None),
                ("itself", globe.clone()),
                ("ping", globe.clone()),
                ("pong", globe.clone()),
            ]
        );
        // Where heights come from is part of the hash
        let hash = |id: &str| resolved.iter().find(|(i, ..)| *i == id).unwrap().2.clone();
        assert_ne!(hash("vectors"), hash("plain"));
    }

    #[tokio::test]
    async fn a_surface_model_instance_is_its_packs_surface() {
        let dir = std::env::temp_dir().join(format!("porter-3dsm-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let instance = serde_json::json!({
            "template": "owt-o-3dsm",
            "sourceRoot": "s3://bucket/pilot_globe/{CONTENT_ROOT_TOKEN}/",
            "coverageTokens": ["1", "3"],
            "baseGlobeTerrainUri": "s3://bucket/globe/terrain.3tz",
            "version": 0,
        });
        std::fs::write(dir.join("pilot.json"), instance.to_string()).unwrap();

        let app = state(&dir).await;
        let ids: Vec<_> = app
            .get_layer_definitions()
            .await
            .unwrap()
            .iter()
            .map(|l| l.id.clone())
            .collect();
        assert_eq!(ids, ["pilot.surface"]);
        let surface = app.get_layer_definition("pilot.surface").await.unwrap();
        assert_eq!(
            surface.source_uri_content_template,
            "s3://bucket/pilot_globe/{CONTENT_ROOT_TOKEN}/surface.3tz"
        );
        assert_eq!(
            surface.base_globe_terrain_uri.as_deref(),
            Some("s3://bucket/globe/terrain.3tz")
        );
        // The packages' tiles halve it from L0: 287.118… at their L9 leaves
        assert_eq!(surface.geometric_error_for_level(9), 287.11834716796875);
        assert!(surface.serves_package_tiles());
        let metadata = surface.tileset_metadata.as_ref().unwrap();
        assert_eq!(metadata["properties"]["geometry_model"], "SURFACE");
        // What only a package says isn't the layer's
        assert!(metadata["properties"].get("id").is_none());
        assert_eq!(surface.tileset_schema.as_ref().unwrap()["id"], "owt_o_3dsm");
        // Packages are downloaded as their folders
        let (source_root, _) = app.get_instance_packages("pilot").await.unwrap();
        assert_eq!(source_root, "s3://bucket/pilot_globe/{CONTENT_ROOT_TOKEN}/");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[tokio::test]
    async fn instances_expand_into_their_templates_layers() {
        let dir = std::env::temp_dir().join(format!("porter-instances-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("templates")).unwrap();
        std::fs::write(dir.join("plain.json"), VALID_LAYER).unwrap();
        let instance = |template: &str| {
            serde_json::json!({
                "template": template,
                "sourceRoot": "s3://bucket/ngc/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/",
                "coverageTokens": ["3"],
                "baseGlobeTerrainUri": "s3://bucket/globe/terrain.3tz",
                "version": 1,
                "include": ["terrain", "Population.BuildingPnt", "Population.BuildingMdl"],
                "layers": { "Population.BuildingMdl": { "assetId": 5 } },
            })
            .to_string()
        };
        std::fs::write(dir.join("ngc.json"), instance("refined-ste-8.0-ngc")).unwrap();
        std::fs::write(dir.join("broken.json"), instance("no-such-template")).unwrap();

        let app = state(&dir).await;
        let layers = app.get_layer_definitions().await.unwrap();
        let mut ids: Vec<_> = layers.iter().map(|l| l.id.as_str()).collect();
        ids.sort();
        assert_eq!(
            ids,
            [
                "ngc.Population.BuildingMdl",
                "ngc.Population.BuildingPnt",
                "ngc.terrain",
                "plain"
            ]
        );

        let buildings = app
            .get_layer_definition("ngc.Population.BuildingPnt")
            .await
            .unwrap();
        assert_eq!(buildings.instance.as_deref(), Some("ngc"));
        assert_eq!(
            buildings.source_uri_content_template,
            "s3://bucket/ngc/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/vectors/Population/BuildingPnt.3tz"
        );
        assert_eq!(buildings.heights_layer.as_deref(), Some("ngc.terrain"));
        // Its heights come from the instance's terrain's base globe
        assert_eq!(
            buildings.heights_base_globe_uri.as_deref(),
            Some("s3://bucket/globe/terrain.3tz")
        );
        assert_eq!(
            buildings.asset_id,
            templates::instance::asset_id("ngc.Population.BuildingPnt")
        );
        let models = app
            .get_layer_definition("ngc.Population.BuildingMdl")
            .await
            .unwrap();
        assert_eq!(models.asset_id, 5);
        assert!(
            app.get_layer_definition("plain")
                .await
                .unwrap()
                .instance
                .is_none()
        );

        for missing in [
            "ngc",
            "ngc.Population.NoSuchPnt",
            "plain.terrain",
            "ngc..terrain",
            "broken.terrain",
        ] {
            assert!(
                app.get_layer_definition(missing).await.is_err(),
                "{missing}"
            );
        }

        // A template in templates/ is used over the bundled one of its id
        let mut template = templates::bundled("refined-ste-8.0-ngc").unwrap().clone();
        template.layers.retain(|l| l.name == "terrain");
        template.layers[0]
            .config
            .insert("description".into(), "Overridden".into());
        std::fs::write(
            dir.join("templates/refined-ste-8.0-ngc.json"),
            serde_json::to_string(&template).unwrap(),
        )
        .unwrap();
        std::fs::write(
            dir.join("ngc.json"),
            instance("refined-ste-8.0-ngc")
                .replace(
                    r#""include":["terrain","Population.BuildingPnt","Population.BuildingMdl"],"#,
                    "",
                )
                .replace(r#""layers":{"Population.BuildingMdl":{"assetId":5}},"#, ""),
        )
        .unwrap();
        let fresh = state(&dir).await;
        let overridden = fresh.get_layer_definition("ngc.terrain").await;
        let listed = fresh.get_layer_definitions().await.unwrap().len();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(
            overridden.unwrap().description.as_deref(),
            Some("Overridden")
        );
        assert_eq!(listed, 2);
    }
}
