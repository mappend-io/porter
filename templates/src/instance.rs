//! Instances: one dataset of a template's product, expanded into its layers'
//! configs

use crate::{BASE_GLOBE_TERRAIN_URI, INSTANCE, SOURCE_ROOT, Template};
use anyhow::{Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// An instance file: a template, and where its dataset is
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Instance {
    /// The template's id, e.g. `refined-ste-8.0`
    pub template: String,
    /// The root of a pack, with `{CONTENT_ROOT_TOKEN}` for its package token
    /// and a trailing `/`
    pub source_root: String,
    pub coverage_tokens: Vec<String>,
    #[serde(default)]
    pub base_globe_terrain_uri: Option<String>,
    /// Busts clients' caches of every layer when the data changes
    #[serde(default)]
    pub version: i32,
    #[serde(default)]
    pub description: Option<String>,
    /// Only these layers, by name (`Population.BuildingPnt`); all if not given
    #[serde(default)]
    pub include: Option<BTreeSet<String>>,
    /// Not these layers, by name
    #[serde(default)]
    pub exclude: BTreeSet<String>,
    /// Every layer's `rootGeometricError`, for a dataset whose packs give
    /// their tiles other geometric errors than the template's: the packs'
    /// geometric error at L0, i.e. a package's root tile's times 2 to the
    /// package level. 131072 for Refined packs built before December 2026.
    #[serde(default)]
    pub root_geometric_error: Option<f64>,
    /// Every vector layer's `vectorTileProperties`: which of its features'
    /// properties are in its vector tiles, like `{ "exclude": ["UFI"] }`
    #[serde(default)]
    pub vector_tile_properties: Option<Value>,
    /// Fields set on a layer's config over the template's, by layer name:
    /// `{ "Population.BuildingMdl": { "assetId": 5, "heightsAbove": 300 } }`
    #[serde(default)]
    pub layers: BTreeMap<String, Map<String, Value>>,
}

/// A layer of an instance: its id, `{instance}.{name}`, and its config
#[derive(Clone, Debug, PartialEq)]
pub struct InstanceLayer {
    pub id: String,
    pub config: Map<String, Value>,
}

/// The asset id of a layer, for Cesium ion clients: 31 bits of a hash of its
/// id, so it's stable, positive, fits 32-bit clients, and differs between
/// instances of a template
pub fn asset_id(layer_id: &str) -> i64 {
    let hash = blake3::hash(layer_id.as_bytes());
    let bytes: [u8; 4] = hash.as_bytes()[..4].try_into().expect("4 bytes");
    let id = i64::from(u32::from_le_bytes(bytes) & 0x7fff_ffff);
    // 0 isn't an asset
    id.max(1)
}

impl Instance {
    /// The configs of the instance `id`'s layers, from `template`
    pub fn expand(&self, id: &str, template: &Template) -> Result<Vec<InstanceLayer>> {
        if self.template != template.id {
            bail!(
                "Instance {id} is of template {}, not {}",
                self.template,
                template.id
            );
        }
        if !self.source_root.contains("{CONTENT_ROOT_TOKEN}") {
            bail!("Instance {id}'s sourceRoot has no {{CONTENT_ROOT_TOKEN}}");
        }
        if !self.source_root.ends_with('/') {
            bail!("Instance {id}'s sourceRoot must end with /");
        }
        if self
            .root_geometric_error
            .is_some_and(|error| !(error.is_finite() && error > 0.0))
        {
            bail!("Instance {id}'s rootGeometricError must be above 0");
        }
        let names: BTreeSet<&str> = template.layers.iter().map(|l| l.name.as_str()).collect();
        let named = self
            .include
            .iter()
            .flatten()
            .chain(&self.exclude)
            .chain(self.layers.keys());
        for name in named {
            if !names.contains(name.as_str()) {
                bail!(
                    "Instance {id} names layer {name}, which {} doesn't have",
                    template.id
                );
            }
        }

        let mut layers = vec![];
        for layer in &template.layers {
            let included = self
                .include
                .as_ref()
                .is_none_or(|i| i.contains(&layer.name));
            if !included || self.exclude.contains(&layer.name) {
                continue;
            }
            let layer_id = format!("{id}.{}", layer.name);
            let mut config = Map::new();
            for (key, value) in &layer.config {
                if value.as_str() == Some(BASE_GLOBE_TERRAIN_URI) {
                    if let Some(uri) = &self.base_globe_terrain_uri {
                        config.insert(key.clone(), json!(uri));
                    }
                    continue;
                }
                config.insert(key.clone(), self.fill(id, value));
            }
            config.insert(
                "sourceS2ContentCoverageTokens".into(),
                json!(self.coverage_tokens),
            );
            config.insert("version".into(), json!(self.version));
            if let Some(schema) = &template.tileset_schema {
                config
                    .entry("tilesetSchema")
                    .or_insert_with(|| schema.clone());
            }
            config.insert("assetId".into(), json!(asset_id(&layer_id)));
            if let Some(error) = self.root_geometric_error {
                config.insert("rootGeometricError".into(), json!(error));
            }
            if let Some(description) = &self.description {
                let layer_description = config.get("description").and_then(Value::as_str);
                let full = match layer_description {
                    Some(layer_description) => format!("{description}: {layer_description}"),
                    None => description.clone(),
                };
                config.insert("description".into(), json!(full));
            }
            let is_vector = config.get("sourceS2ContentExtension") == Some(&json!("geojson"));
            if let Some(properties) = self.vector_tile_properties.as_ref().filter(|_| is_vector) {
                config.insert("vectorTileProperties".into(), properties.clone());
            }
            if let Some(overrides) = self.layers.get(&layer.name) {
                for (key, value) in overrides {
                    config.insert(key.clone(), value.clone());
                }
            }
            layers.push(InstanceLayer {
                id: layer_id,
                config,
            });
        }
        Ok(layers)
    }

    /// `value` with the instance in its strings
    fn fill(&self, id: &str, value: &Value) -> Value {
        match value {
            Value::String(s) => json!(
                s.replace(SOURCE_ROOT, &self.source_root)
                    .replace(INSTANCE, id)
            ),
            Value::Array(items) => Value::Array(items.iter().map(|v| self.fill(id, v)).collect()),
            Value::Object(map) => Value::Object(
                map.iter()
                    .map(|(k, v)| (k.clone(), self.fill(id, v)))
                    .collect(),
            ),
            other => other.clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::TemplateLayer;

    fn template() -> Template {
        let layer = |name: &str, config: Value| TemplateLayer {
            name: name.to_string(),
            config: match config {
                Value::Object(map) => map,
                _ => unreachable!(),
            },
        };
        Template {
            id: "refined-ste-8.0".to_string(),
            name: "Refined".to_string(),
            tileset_schema: Some(json!({ "id": "refined_ste_8_0" })),
            layers: vec![
                layer(
                    "terrain",
                    json!({
                        "description": "Terrain",
                        "sourceUriContentTemplate": "{SOURCE_ROOT}terrain.3tz",
                        "baseGlobeTerrainUri": "{BASE_GLOBE_TERRAIN_URI}",
                    }),
                ),
                layer(
                    "Population.BuildingPnt",
                    json!({
                        "description": "Population: Building points",
                        "sourceUriContentTemplate": "{SOURCE_ROOT}vectors/Population/BuildingPnt.3tz",
                        "sourceS2ContentExtension": "geojson",
                        "heightsLayer": "{INSTANCE}.terrain",
                        "rootGeometricError": 16384.0,
                    }),
                ),
            ],
        }
    }

    fn instance(json: Value) -> Instance {
        serde_json::from_value(json).unwrap()
    }

    fn r8v2() -> Value {
        json!({
            "template": "refined-ste-8.0",
            "sourceRoot": "s3://bucket/ngc/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/",
            "coverageTokens": ["1", "3"],
            "baseGlobeTerrainUri": "s3://bucket/globe/terrain.3tz",
            "version": 2,
        })
    }

    #[test]
    fn instances_fill_in_their_templates_layers() {
        let layers = instance(r8v2()).expand("ngc", &template()).unwrap();
        let ids: Vec<_> = layers.iter().map(|l| l.id.as_str()).collect();
        assert_eq!(ids, ["ngc.terrain", "ngc.Population.BuildingPnt"]);

        assert_eq!(
            Value::Object(layers[1].config.clone()),
            json!({
                "description": "Population: Building points",
                "sourceUriContentTemplate": "s3://bucket/ngc/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/vectors/Population/BuildingPnt.3tz",
                "sourceS2ContentExtension": "geojson",
                "heightsLayer": "ngc.terrain",
                "rootGeometricError": 16384.0,
                "sourceS2ContentCoverageTokens": ["1", "3"],
                "version": 2,
                "assetId": asset_id("ngc.Population.BuildingPnt"),
                "tilesetSchema": { "id": "refined_ste_8_0" },
            })
        );
        assert_eq!(
            layers[0].config["baseGlobeTerrainUri"],
            json!("s3://bucket/globe/terrain.3tz")
        );

        // Without a base globe, the field is left out
        let mut no_globe = r8v2();
        no_globe
            .as_object_mut()
            .unwrap()
            .remove("baseGlobeTerrainUri");
        let layers = instance(no_globe).expand("ngc", &template()).unwrap();
        assert!(!layers[0].config.contains_key("baseGlobeTerrainUri"));
    }

    #[test]
    fn instances_can_give_their_packs_geometric_error() {
        // Packs built with other geometric errors than the template's
        let mut older = r8v2();
        older["rootGeometricError"] = json!(131072.0);
        let layers = instance(older.clone()).expand("ngc", &template()).unwrap();
        for layer in &layers {
            assert_eq!(layer.config["rootGeometricError"], 131072.0, "{}", layer.id);
        }
        // A layer's own still wins
        older["layers"] = json!({ "terrain": { "rootGeometricError": 65536.0 } });
        let layers = instance(older.clone()).expand("ngc", &template()).unwrap();
        assert_eq!(layers[0].config["rootGeometricError"], 65536.0);
        assert_eq!(layers[1].config["rootGeometricError"], 131072.0);

        older["rootGeometricError"] = json!(0.0);
        assert!(instance(older).expand("ngc", &template()).is_err());
    }

    #[test]
    fn instances_can_say_which_properties_their_vector_tiles_have() {
        let mut json = r8v2();
        json["vectorTileProperties"] = json!({ "exclude": ["UFI", "FUFI"] });
        let layers = instance(json.clone()).expand("ngc", &template()).unwrap();
        // The vector layers', not terrain's
        assert_eq!(layers[0].config.get("vectorTileProperties"), None);
        assert_eq!(
            layers[1].config["vectorTileProperties"],
            json!({ "exclude": ["UFI", "FUFI"] })
        );
        // A layer's own still wins
        json["layers"] = json!({
            "Population.BuildingPnt": { "vectorTileProperties": { "include": ["HGT"] } }
        });
        let layers = instance(json).expand("ngc", &template()).unwrap();
        assert_eq!(
            layers[1].config["vectorTileProperties"],
            json!({ "include": ["HGT"] })
        );
    }

    #[test]
    fn instances_choose_and_override_layers() {
        let mut json = r8v2();
        json["exclude"] = json!(["terrain"]);
        json["description"] = json!("NGC globe r8v2");
        json["layers"] =
            json!({ "Population.BuildingPnt": { "assetId": 94381, "heightsAbove": 300 } });
        let layers = instance(json).expand("ngc", &template()).unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].config["assetId"], json!(94381));
        assert_eq!(layers[0].config["heightsAbove"], json!(300));
        assert_eq!(
            layers[0].config["description"],
            json!("NGC globe r8v2: Population: Building points")
        );

        let mut json = r8v2();
        json["include"] = json!(["terrain"]);
        let layers = instance(json).expand("ngc", &template()).unwrap();
        assert_eq!(layers.len(), 1);
        assert_eq!(layers[0].id, "ngc.terrain");
    }

    #[test]
    fn instance_mistakes_are_errors() {
        let expand = |edit: &dyn Fn(&mut Value)| {
            let mut json = r8v2();
            edit(&mut json);
            serde_json::from_value::<Instance>(json)
                .map_err(anyhow::Error::from)
                .and_then(|i| i.expand("ngc", &template()))
        };
        assert!(expand(&|_| {}).is_ok());
        assert!(expand(&|j| j["exclude"] = json!(["Population.NoSuchPnt"])).is_err());
        assert!(expand(&|j| j["layers"] = json!({ "Typo.Pnt": {} })).is_err());
        assert!(expand(&|j| j["sourceRoot"] = json!("s3://bucket/ngc/")).is_err());
        assert!(expand(&|j| j["sourceRoot"] = json!("s3://bucket/{CONTENT_ROOT_TOKEN}")).is_err());
        assert!(expand(&|j| j["template"] = json!("other")).is_err());
        assert!(expand(&|j| j["coverageToken"] = json!(["1"])).is_err());
    }

    #[test]
    fn asset_ids_are_stable_positive_31_bit_and_per_layer() {
        let id = asset_id("ngc_globe_r8v2.Population.BuildingPnt");
        assert_eq!(id, asset_id("ngc_globe_r8v2.Population.BuildingPnt"));
        assert!((1..1 << 31).contains(&id));
        assert_ne!(id, asset_id("other.Population.BuildingPnt"));
    }
}
