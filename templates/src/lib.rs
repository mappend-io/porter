//! Layer templates: every layer of a product, like a Refined STE 3D Terrain
//! Pack, as layer config fragments that an instance (one dataset of that
//! product) fills in. `make-template` generates them from a TOML description
//! of the product and the OWT data model.

pub mod instance;
pub mod owt_refined;

use serde::{Deserialize, Serialize};
use std::sync::LazyLock;

/// In a fragment's strings: the instance's `sourceRoot`, the pack's root with
/// `{CONTENT_ROOT_TOKEN}` in it
pub const SOURCE_ROOT: &str = "{SOURCE_ROOT}";
/// In a fragment's strings: the instance's id, to name its other layers
pub const INSTANCE: &str = "{INSTANCE}";
/// In a fragment's strings: the instance's `baseGlobeTerrainUri`. A field
/// that is only this is left out when the instance has none.
pub const BASE_GLOBE_TERRAIN_URI: &str = "{BASE_GLOBE_TERRAIN_URI}";
/// In a layer's tileset metadata: where its properties schema is served,
/// which Porter fills in when it serves the tileset
pub const PROPERTIES_SCHEMA_URI: &str = "{PROPERTIES_SCHEMA_URI}";

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Template {
    /// What instances name it by, e.g. `refined-ste-8.0`
    pub id: String,
    pub name: String,
    /// The metadata schema of every layer's root tileset
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tileset_schema: Option<serde_json::Value>,
    /// Terrain first, then the vector layers by name, each model layer after
    /// the point layer it's made from
    pub layers: Vec<TemplateLayer>,
}

#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct TemplateLayer {
    /// The layer's name in the instance, its id after `{instance}.`:
    /// `terrain`, `Population.BuildingPnt`
    pub name: String,
    /// A layer config, without what the instance gives: coverage tokens,
    /// version and asset id. Its `tilesetMetadata` is what a package's tileset
    /// says of the layer (and a pack's group for it), but for what only a
    /// package can say: its token, its dates, whether it has models.
    pub config: serde_json::Map<String, serde_json::Value>,
}

/// The templates bundled with Porter: the Refined ones as
/// `make-refined-template` generated them, `owt-o-3dsm` as written
const BUNDLED_JSON: &[&str] = &[
    include_str!("../bundled/refined-ste-8.0-ngc.json"),
    include_str!("../bundled/refined-ste-8.0-owt-o.json"),
    include_str!("../bundled/refined-ste-8.0-rvct.json"),
    include_str!("../bundled/owt-o-3dsm.json"),
];

static BUNDLED: LazyLock<Vec<Template>> = LazyLock::new(|| {
    BUNDLED_JSON
        .iter()
        .map(|json| serde_json::from_str(json).expect("A bundled template doesn't parse"))
        .collect()
});

/// The bundled template `id`, if there is one
pub fn bundled(id: &str) -> Option<&'static Template> {
    BUNDLED.iter().find(|template| template.id == id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_templates_parse_and_have_their_own_ids() {
        let ids: Vec<_> = BUNDLED.iter().map(|t| t.id.as_str()).collect();
        let unique: std::collections::BTreeSet<_> = ids.iter().collect();
        assert_eq!(ids.len(), unique.len());
        for id in [
            "refined-ste-8.0-ngc",
            "refined-ste-8.0-owt-o",
            "refined-ste-8.0-rvct",
        ] {
            assert_eq!(bundled(id).unwrap().layers[0].name, "terrain");
        }
        let surface = bundled("owt-o-3dsm").unwrap();
        assert_eq!(surface.layers.len(), 1);
        assert_eq!(surface.layers[0].name, "surface");
        assert!(bundled("no-such-template").is_none());
    }
}
