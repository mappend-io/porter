use crate::config::Config;
use crate::layer_definition::LayerDefinition;
use anyhow::{Context, Result, bail};
use iri_string::types::{UriAbsoluteStr, UriReferenceStr};
use moka::future::Cache;
use resource_io::ResourceLoader;
use std::sync::Arc;

#[derive(Clone)]
pub struct AppState {
    pub config: Config,
    pub resource_loader: ResourceLoader,
    pub layer_definition_cache: Arc<Cache<String, Arc<LayerDefinition>>>,
    pub inline_owt_referenced_models_sources: crate::inline_owt_referenced_models::SourceCache,
    pub raster_source_cache: terrarium::RasterSourceCache,
}

fn is_valid_identifier(s: &str) -> bool {
    !s.is_empty()
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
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
                let root = UriAbsoluteStr::new(&config.layer_config_uri)?;
                let file_name = format!("{id}.json");
                let relative = UriReferenceStr::new(&file_name)?;
                let resolved = relative.resolve_against(root).to_string();
                let absolute = UriAbsoluteStr::new(&resolved)?;
                // Bypass the size-bound cache, read directly here. We don't do
                // it more often than layer definition ttl.
                let bytes = resource_loader.read_async_uncached(absolute).await?;
                let mut def = serde_json::from_slice::<LayerDefinition>(&bytes)?;
                def.validate().map_err(anyhow::Error::msg)?;
                def.id = id_owned;
                Ok::<_, anyhow::Error>(Arc::new(def))
            })
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .context("Could not fetch layer definition")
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

        let config = Config::parse_from([
            "porter",
            "--base-url",
            "http://localhost:3200",
            "--layer-config-uri",
            &format!("file://{}/", dir.display()),
        ]);
        let state = AppState {
            raster_source_cache: terrarium::RasterSourceCache::new(
                config.raster_source_cache_size.as_u64(),
            ),
            config,
            resource_loader: ResourceLoader::new(ResourceLoaderConfig::default()).await,
            layer_definition_cache: Arc::new(Cache::new(16)),
            inline_owt_referenced_models_sources: Default::default(),
        };

        let layers = state.get_layer_definitions().await;
        std::fs::remove_dir_all(&dir).unwrap();

        let ids: Vec<_> = layers.unwrap().iter().map(|l| l.id.clone()).collect();
        assert_eq!(ids, vec!["good"]);
    }
}
