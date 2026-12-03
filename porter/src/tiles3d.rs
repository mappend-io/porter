use serde::{Deserialize, Serialize};

// https://docs.ogc.org/cs/22-025r4/22-025r4.html#toc117
#[derive(Clone, Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RootProperty {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub extensions: Option<serde_json::Value>,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub extras: Option<serde_json::Value>,

    /// Properties the type holding this doesn't model, like a tileset's
    /// `metadata`, `schema` and `groups` or a tile's `transform`, kept as
    /// they were so tilesets read from a package keep them when served
    #[serde(flatten)]
    pub other: serde_json::Map<String, serde_json::Value>,
}

impl RootProperty {
    pub fn get_extension<T: serde::de::DeserializeOwned>(&self, name: &str) -> Option<T> {
        let extensions = self.extensions.as_ref()?;
        let value = extensions.get(name)?;
        serde_json::from_value(value.clone()).ok()
    }
}

// https://docs.ogc.org/cs/22-025r4/22-025r4.html#toc134
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tileset {
    pub asset: Asset,
    pub root: Tile,
    pub geometric_error: f64,
    // metadata, groups, statistics, schema or schemaUri and properties
    // (deprecated) are kept in root_property
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions_used: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub extensions_required: Vec<String>,
    #[serde(flatten)]
    pub root_property: RootProperty,
}

// https://docs.ogc.org/cs/22-025r4/22-025r4.html#toc94
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Asset {
    pub version: String,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub tileset_version: Option<String>,

    #[serde(flatten)]
    pub root_property: RootProperty,
}

impl Default for Asset {
    fn default() -> Self {
        Self {
            version: "1.1".to_string(),
            tileset_version: None,
            root_property: RootProperty::default(),
        }
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum RefineMode {
    Replace,
    Add,
}

// https://docs.ogc.org/cs/22-025r4/22-025r4.html#toc132
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tile {
    pub bounding_volume: BoundingVolume,
    pub geometric_error: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refine: Option<RefineMode>,

    // viewerRequestVolume, transform, contents, metadata and implicitTiling
    // are kept in root_property
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<Content>,

    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub children: Vec<Tile>,

    #[serde(flatten)]
    pub root_property: RootProperty,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Schema {}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BoundingVolume {
    #[serde(flatten)]
    pub shape: BoundingVolumeShape,

    #[serde(flatten)]
    pub root_property: RootProperty,
}

// https://docs.ogc.org/cs/22-025r4/22-025r4.html#reference-content
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Content {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bounding_volume: Option<BoundingVolume>,
    pub uri: String,
    // metadata and group are kept in root_property
    #[serde(flatten)]
    pub root_property: RootProperty,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BoundingVolumeShape {
    Box([f64; 12]),
    Region([f64; 6]),
    Sphere([f64; 4]),
}

impl BoundingVolume {
    pub fn from_lat_lng_elev_degrees(
        west: f64,
        south: f64,
        east: f64,
        north: f64,
        min_height: f64,
        max_height: f64,
    ) -> Self {
        Self {
            shape: BoundingVolumeShape::Region([
                west.to_radians(),
                south.to_radians(),
                east.to_radians(),
                north.to_radians(),
                min_height,
                max_height,
            ]),
            root_property: RootProperty::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tilesets_keep_properties_they_dont_model() {
        // Shaped like a package's tileset, with the spec's other properties
        let json = serde_json::json!({
            "asset": { "version": "1.1", "title": "34694: Population/BuildingPnt" },
            "geometricError": 131072.0,
            "extensionsUsed": ["MAXAR_grid", "MAXAR_content_geojson"],
            "extensionsRequired": ["MAXAR_content_geojson"],
            "extensions": { "MAXAR_grid": { "type": "s2" } },
            "metadata": {
                "class": "tileset",
                "properties": { "content_type": "VECTOR", "f_codes": ["AL013"] },
                "extensions": {
                    "MAXAR_content_geojson": { "propertiesSchemaUri": "extensions/a.schema.json" }
                }
            },
            "schema": { "id": "s", "classes": { "tile": { "properties": {} } } },
            "groups": [{ "class": "layer", "properties": { "name": "Building" } }],
            "statistics": { "classes": {} },
            "root": {
                "boundingVolume": {
                    "region": [2.09, 0.41, 2.11, 0.42, 6.66, 1412.14],
                    "extensions": { "3DTILES_bounding_volume_S2": { "token": "34694" } }
                },
                "geometricError": 1024.0,
                "refine": "REPLACE",
                "transform": [1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0],
                "viewerRequestVolume": { "sphere": [0.0, 0.0, 0.0, 10.0] },
                "metadata": { "class": "tile", "properties": { "min_height": 6.66 } },
                "content": { "uri": "1/7/106/102.glb", "group": 0 },
                "extensions": {
                    "MAXAR_grid": { "face": 1, "level": 7, "index": [106, 102] }
                },
                "children": [{
                    "boundingVolume": { "box": [0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0] },
                    "geometricError": 512.0,
                    "contents": [{ "uri": "a.glb" }, { "uri": "b.glb", "group": 0 }],
                    "implicitTiling": { "subdivisionScheme": "QUADTREE" }
                }]
            }
        });

        let tileset: Tileset = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(serde_json::to_value(&tileset).unwrap(), json);

        // Modeled properties stay where the code reads them
        assert!(tileset.root.root_property.other.contains_key("transform"));
        assert!(tileset.root_property.other.contains_key("metadata"));
        assert!(!tileset.root_property.other.contains_key("extensions"));
        assert_eq!(tileset.root.content.unwrap().uri, "1/7/106/102.glb");
        assert!(matches!(
            tileset.root.bounding_volume.shape,
            BoundingVolumeShape::Region(_)
        ));
    }

    #[test]
    fn root_properties_without_other_properties_serialize_as_before() {
        assert_eq!(
            serde_json::to_string(&RootProperty::default()).unwrap(),
            "{}"
        );
    }
}
