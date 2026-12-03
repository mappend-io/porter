use crate::config::Config;
use crate::heights::{
    BaseGlobeHeights, CellHeights, DEFAULT_HEIGHTS_ABOVE, DEFAULT_HEIGHTS_BELOW, with_margins,
};
use crate::layer_definition::LayerDefinition;
use anyhow::{Context, Result, bail};
use axum::http::StatusCode;
use iri_string::types::{UriAbsoluteStr, UriReferenceStr};
use moka::future::Cache;
use resource_io::ResourceLoader;
use s2::cellid::CellID;
use std::collections::HashMap;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub resource_loader: ResourceLoader,
    pub layer_definition_cache: Arc<Cache<String, Arc<LayerDefinition>>>,
    pub inline_owt_referenced_models_sources: crate::inline_owt_referenced_models::SourceCache,
    pub raster_source_cache: terrarium::RasterSourceCache,
    pub base_globe_heights: BaseGlobeHeights,
}

fn is_valid_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// The layer definition in `{id}.json` under the layer config URI, read
/// directly rather than through the layer cache
async fn read_layer_definition(
    config: &Config,
    resource_loader: &ResourceLoader,
    id: &str,
) -> Result<LayerDefinition> {
    if !is_valid_identifier(id) {
        bail!("Invalid id, must be a valid identifier");
    }
    let root = UriAbsoluteStr::new(&config.layer_config_uri)?;
    let file_name = format!("{id}.json");
    let relative = UriReferenceStr::new(&file_name)?;
    let resolved = relative.resolve_against(root).to_string();
    let absolute = UriAbsoluteStr::new(&resolved)?;
    // Bypass the size-bound cache, read directly here. We don't do it more
    // often than layer definition ttl.
    let bytes = resource_loader.read_async_uncached(absolute).await?;
    let mut def = serde_json::from_slice::<LayerDefinition>(&bytes)?;
    def.validate().map_err(anyhow::Error::msg)?;
    def.id = id.to_string();
    Ok(def)
}

/// The base globe giving `def`'s heights: its `heightsLayer`'s, or its own.
/// The heights layer is read directly, not through the layer cache, so layers
/// naming each other (or themselves) don't wait on each other's loads.
async fn heights_base_globe_uri(
    config: &Config,
    resource_loader: &ResourceLoader,
    def: &LayerDefinition,
) -> Option<String> {
    let other = match &def.heights_layer {
        Some(other) if *other != def.id => other,
        _ => return def.base_globe_terrain_uri.clone(),
    };
    match read_layer_definition(config, resource_loader, other).await {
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

impl AppState {
    pub async fn get_layer_definition(&self, id: &str) -> Result<Arc<LayerDefinition>> {
        if !is_valid_identifier(id) {
            bail!("Invalid id, must be a valid identifier");
        }
        let config = self.config.clone();
        let id_owned = id.to_string();
        let resource_loader = self.resource_loader.clone();
        self.layer_definition_cache
            .try_get_with(id_owned.clone(), async move {
                let mut def = read_layer_definition(&config, &resource_loader, &id_owned).await?;
                def.heights_base_globe_uri =
                    heights_base_globe_uri(&config, &resource_loader, &def).await;
                Ok::<_, anyhow::Error>(Arc::new(def))
            })
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .context("Could not fetch layer definition")
    }

    /// Heights for `cells`, of a tile Porter builds for `layer`: from the
    /// layer's base globe, widened by its margins. Without a base globe, cells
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
                Ok(Some((min, max))) => {
                    ranges.insert(cell, with_margins((min, max), below, above));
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
        Ok(CellHeights::new(ranges))
    }

    /// Every layer under the layer config URI that loads. A layer that doesn't
    /// (unreadable, invalid JSON, or options this version doesn't support) is
    /// logged and left out, so one broken definition doesn't take down the
    /// others. Failing to list the layer config URI is still an error.
    pub async fn get_layer_definitions(&self) -> Result<Vec<Arc<LayerDefinition>>> {
        let root_uri = UriAbsoluteStr::new(&self.config.layer_config_uri)?;

        let layer_ids: Vec<String> = self
            .resource_loader
            .list_items_nonrecursive_async(root_uri)
            .await?
            .into_iter()
            .filter(|item| item.ends_with(".json"))
            .filter_map(|item| {
                std::path::Path::new(&item)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .map(|s| s.to_string())
            })
            .collect();

        let tasks: Vec<_> = layer_ids
            .into_iter()
            .map(|id| {
                let this = self.clone();
                async move {
                    let result = this.get_layer_definition(&id).await;
                    (id, result)
                }
            })
            .collect();

        let results = futures::future::join_all(tasks).await;
        let definitions = results
            .into_iter()
            .filter_map(|(id, result)| match result {
                Ok(def) => Some(def),
                Err(e) => {
                    tracing::warn!("Skipping layer {id}: {e:#}");
                    None
                }
            })
            .collect();
        Ok(definitions)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use resource_io::ResourceLoaderConfig;

    const VALID_LAYER: &str = r#"{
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

    async fn state(layer_dir: &std::path::Path) -> AppState {
        let config = Config::parse_from([
            "porter",
            "--base-url",
            "http://localhost:3200",
            "--layer-config-uri",
            &format!("file://{}/", layer_dir.display()),
        ]);
        AppState {
            raster_source_cache: terrarium::RasterSourceCache::new(
                config.raster_source_cache_size.as_u64(),
            ),
            config,
            resource_loader: ResourceLoader::new(ResourceLoaderConfig::default()).await,
            layer_definition_cache: Arc::new(Cache::new(16)),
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
}
