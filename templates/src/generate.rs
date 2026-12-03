//! A template from a TOML description of a product and the OWT data model it
//! names: terrain, a vector layer per feature type the data model defines
//! (and any it doesn't), and model layers inlining point layers' models.

use crate::{BASE_GLOBE_TERRAIN_URI, INSTANCE, SOURCE_ROOT, Template, TemplateLayer};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The generator's TOML input
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Input {
    pub product: Product,
    pub data_model: DataModelRef,
    pub layout: Layout,
    pub levels: Levels,
    pub geometric_error: GeometricError,
    pub dimensions: Dimensions,
    #[serde(default)]
    pub extra_layers: Vec<ExtraLayer>,
    #[serde(default)]
    pub models: Models,
    pub terrain: Terrain,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Product {
    pub id: String,
    pub name: String,
    pub refined_tp_version: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DataModelRef {
    /// The data model's single JSON file; relative paths are from the TOML
    pub path: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Layout {
    /// The terrain archive, from the pack's root
    pub terrain: String,
    /// A vector layer's archive, from the pack's root, with `{group}`,
    /// `{name}` and `{suffix}`
    pub vectors: String,
    pub suffixes: BTreeMap<Geometry, String>,
    /// A vector layer's properties schema, from the pack's root, with
    /// `{fcode}` and `{geometry}`
    pub schemas: String,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Levels {
    pub package: i32,
    pub terrain: LevelRange,
    /// The level of vector layers' content
    pub vectors: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LevelRange {
    pub min: i32,
    pub max: i32,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GeometricError {
    pub terrain: f64,
    pub vectors: f64,
    /// Model layers, and the point layers that place models
    pub models: f64,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Dimensions {
    pub point: Dimension,
    pub curve: Dimension,
    pub surface: Dimension,
    /// Layers that are 3D whatever their geometry's default, as
    /// `{fcode}_{geometry}`: `AL013_surface`
    #[serde(default)]
    pub three_d: BTreeSet<String>,
    /// Layers that are 2D (draped) whatever their geometry's default
    #[serde(default)]
    pub two_d: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum Dimension {
    #[serde(rename = "2d")]
    TwoD,
    #[serde(rename = "3d")]
    ThreeD,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Geometry {
    Point,
    Curve,
    Surface,
}

impl Geometry {
    fn as_str(self) -> &'static str {
        match self {
            Geometry::Point => "point",
            Geometry::Curve => "curve",
            Geometry::Surface => "surface",
        }
    }

    fn plural(self) -> &'static str {
        match self {
            Geometry::Point => "points",
            Geometry::Curve => "curves",
            Geometry::Surface => "surfaces",
        }
    }

    /// A GeoJSON layer's geometry type, as packages give it
    fn geometry_type(self, dimension: Dimension) -> String {
        let base = match self {
            Geometry::Point => "MultiPoint",
            Geometry::Curve => "MultiCurve",
            Geometry::Surface => "MultiSurface",
        };
        match dimension {
            Dimension::TwoD => format!("{base}2d"),
            Dimension::ThreeD => base.to_string(),
        }
    }
}

/// A layer the data model doesn't define, like navmesh
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraLayer {
    pub group: String,
    /// As the data model would name it: words, joined for the archive
    pub name: String,
    pub fcode: String,
    pub geometry: Geometry,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Models {
    /// Point layers (by F-code) also served as inlined models: a list, or
    /// "all" for every point layer whose features carry `OWT_MDL`
    #[serde(default)]
    pub inline: InlineModels,
    /// A model layer's `tileLevel`, by F-code
    #[serde(default)]
    pub tile_level: BTreeMap<String, i32>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
pub enum InlineModels {
    #[default]
    None,
    All(AllKeyword),
    Some(BTreeSet<String>),
}

#[derive(Debug, Deserialize)]
pub enum AllKeyword {
    #[serde(rename = "all")]
    All,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Terrain {
    #[serde(default)]
    pub rasters: Rasters,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Rasters {
    pub elevation: Option<String>,
    pub imagery: Option<String>,
    /// Class rasters by name: `content`, and `colors` as a TOML file of class
    /// ID to color, relative to the TOML
    #[serde(default)]
    pub classes: BTreeMap<String, ClassRaster>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ClassRaster {
    pub content: String,
    pub colors: String,
}

/// The parts of the OWT data model's single JSON file the template needs
#[derive(Debug, Deserialize)]
pub struct DataModel {
    pub metadata: DataModelMetadata,
    pub features: BTreeMap<Geometry, BTreeMap<String, Feature>>,
}

#[derive(Debug, Deserialize)]
pub struct DataModelMetadata {
    pub version: String,
}

#[derive(Debug, Deserialize)]
pub struct Feature {
    pub group: String,
    pub name: String,
    #[serde(default)]
    pub required_attributes: Vec<String>,
    #[serde(default)]
    pub optional_attributes: Vec<String>,
}

impl Feature {
    /// Whether its features place models
    fn has_models(&self) -> bool {
        let model = |attribute: &String| attribute == "OWT_MDL";
        self.required_attributes.iter().any(model) || self.optional_attributes.iter().any(model)
    }
}

/// A feature name as packages' archives name it: what's in parentheses
/// dropped, the words joined as they are. "Cable (Power Transmission Line)"
/// is `Cable`, "Aeronautical Aid to Navigation" is
/// `AeronauticalAidtoNavigation`.
pub fn archive_name(name: &str) -> String {
    let mut out = String::new();
    let mut depth = 0;
    for c in name.chars() {
        match c {
            '(' => depth += 1,
            ')' => depth = (depth - 1).max(0),
            c if depth == 0 && c.is_ascii_alphanumeric() => out.push(c),
            _ => {}
        }
    }
    out
}

/// One vector layer to generate
struct VectorLayer {
    group: String,
    name: String,
    fcode: String,
    geometry: Geometry,
    has_models: bool,
}

/// The template for `input`, with the data model already read, and class
/// raster colors by name already read from their files
pub fn template(
    input: &Input,
    data_model: &DataModel,
    class_colors: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<Template> {
    let mut vectors: Vec<VectorLayer> = data_model
        .features
        .iter()
        .flat_map(|(&geometry, features)| {
            features.iter().map(move |(fcode, feature)| VectorLayer {
                group: feature.group.clone(),
                name: feature.name.clone(),
                fcode: fcode.clone(),
                geometry,
                has_models: feature.has_models(),
            })
        })
        .collect();
    vectors.extend(input.extra_layers.iter().map(|extra| VectorLayer {
        group: extra.group.clone(),
        name: extra.name.clone(),
        fcode: extra.fcode.clone(),
        geometry: extra.geometry,
        has_models: false,
    }));

    let mut named = BTreeMap::new();
    for layer in vectors {
        let suffix = input
            .layout
            .suffixes
            .get(&layer.geometry)
            .with_context(|| format!("No suffix for {} layers", layer.geometry.as_str()))?;
        let archive = format!("{}{suffix}", archive_name(&layer.name));
        let name = format!("{}.{archive}", layer.group);
        if let Some(other) = named.insert(name.clone(), (archive, layer)) {
            bail!(
                "{name} is both {}_{} and {}_{}",
                other.1.fcode,
                other.1.geometry.as_str(),
                named[&name].1.fcode,
                named[&name].1.geometry.as_str()
            );
        }
    }

    let known = |key: &str| {
        named
            .values()
            .any(|(_, layer)| format!("{}_{}", layer.fcode, layer.geometry.as_str()) == key)
    };
    for key in input
        .dimensions
        .three_d
        .iter()
        .chain(&input.dimensions.two_d)
    {
        if !known(key) {
            bail!("Dimension exception {key} names no layer");
        }
    }
    let inline = |layer: &VectorLayer| {
        layer.geometry == Geometry::Point
            && match &input.models.inline {
                InlineModels::None => false,
                InlineModels::All(_) => layer.has_models,
                InlineModels::Some(fcodes) => fcodes.contains(&layer.fcode),
            }
    };
    if let InlineModels::Some(fcodes) = &input.models.inline {
        for fcode in fcodes {
            if !named
                .values()
                .any(|(_, l)| l.fcode == *fcode && l.geometry == Geometry::Point)
            {
                bail!("Inlined models {fcode} names no point layer");
            }
        }
    }

    let mut layers = vec![terrain_layer(input, data_model, class_colors)?];
    for (name, (archive, layer)) in &named {
        let path = input
            .layout
            .vectors
            .replace("{group}", &layer.group)
            .replace("{name}", &archive_name(&layer.name))
            .replace("{suffix}", input.layout.suffixes[&layer.geometry].as_str());
        let key = format!("{}_{}", layer.fcode, layer.geometry.as_str());
        let dimension = if input.dimensions.three_d.contains(&key) {
            Dimension::ThreeD
        } else if input.dimensions.two_d.contains(&key) {
            Dimension::TwoD
        } else {
            match layer.geometry {
                Geometry::Point => input.dimensions.point,
                Geometry::Curve => input.dimensions.curve,
                Geometry::Surface => input.dimensions.surface,
            }
        };
        let places_models = layer.geometry == Geometry::Point && layer.has_models;
        let geometric_error = if places_models {
            input.geometric_error.models
        } else {
            input.geometric_error.vectors
        };
        let source_layer = format!("{}/{archive}", layer.group);
        let schema = input
            .layout
            .schemas
            .replace("{fcode}", &layer.fcode)
            .replace("{geometry}", layer.geometry.as_str());
        let group = json!({
            "class": "tileset",
            "properties": {
                "name": source_layer,
                "content_type": "VECTOR",
                "f_codes": [layer.fcode],
                "feature_geometry_types": [layer.geometry.geometry_type(dimension)],
                "data_model_version": data_model.metadata.version,
                "refined_tp_version": input.product.refined_tp_version,
            },
            "extensions": {
                "MAXAR_content_geojson": { "propertiesSchemaUri": schema }
            }
        });

        let mut config = vector_config(input, &path, geometric_error);
        config.insert(
            "description".into(),
            json!(format!(
                "{}: {} {}",
                layer.group,
                layer.name,
                layer.geometry.plural()
            )),
        );
        layers.push(TemplateLayer {
            name: name.clone(),
            config,
            group: group.clone(),
        });

        if inline(layer) {
            let mut config = vector_config(input, &path, input.geometric_error.models);
            config.insert("sourceS2ContentExtension".into(), json!("glb"));
            config.insert("tilesetExtensionsRequired".into(), json!([]));
            let transform = match input.models.tile_level.get(&layer.fcode) {
                Some(level) => {
                    json!({ "name": "inline_owt_referenced_models", "tileLevel": level })
                }
                None => json!("inline_owt_referenced_models"),
            };
            config.insert("contentTransforms".into(), json!([transform]));
            config.insert(
                "description".into(),
                json!(format!("{}: {} models", layer.group, layer.name)),
            );
            let mut group = group;
            group["properties"]["content_type"] = json!("MESH");
            let model_name = format!(
                "{}.{}Mdl",
                layer.group,
                archive.trim_end_matches(input.layout.suffixes[&Geometry::Point].as_str())
            );
            layers.push(TemplateLayer {
                name: model_name,
                config,
                group,
            });
        }
    }

    for fcode in input.models.tile_level.keys() {
        let inlined = layers.iter().any(|l| {
            l.name.ends_with("Mdl") && l.group["properties"]["f_codes"][0] == json!(fcode)
        });
        if !inlined {
            bail!("tile_level {fcode} names no model layer");
        }
    }

    Ok(Template {
        id: input.product.id.clone(),
        name: input.product.name.clone(),
        refined_tp_version: input.product.refined_tp_version.clone(),
        data_model_version: data_model.metadata.version.clone(),
        layers,
    })
}

/// What every vector layer's config has
fn vector_config(input: &Input, path: &str, geometric_error: f64) -> Map<String, Value> {
    let config = json!({
        "sourceUriContentTemplate": format!("{SOURCE_ROOT}{path}"),
        "sourceS2ContentPackageLevel": input.levels.package,
        "sourceS2ContentMinLevel": input.levels.vectors,
        "sourceS2ContentMaxLevel": input.levels.vectors,
        "sourceS2ContentExtension": "geojson",
        "rootGeometricError": geometric_error,
        "tilesetRootProperty": {},
        "tilesetExtensionsUsed": [],
        "tilesetExtensionsRequired": ["MAXAR_content_geojson"],
        "tilesetMetadata": {},
        "tilesetSchema": {},
        "heightsLayer": format!("{INSTANCE}.terrain"),
    });
    match config {
        Value::Object(map) => map,
        _ => unreachable!(),
    }
}

fn terrain_layer(
    input: &Input,
    data_model: &DataModel,
    class_colors: &BTreeMap<String, BTreeMap<String, String>>,
) -> Result<TemplateLayer> {
    let mut config = json!({
        "description": "Terrain",
        "sourceUriContentTemplate": format!("{SOURCE_ROOT}{}", input.layout.terrain),
        "sourceS2ContentPackageLevel": input.levels.package,
        "sourceS2ContentMinLevel": input.levels.terrain.min,
        "sourceS2ContentMaxLevel": input.levels.terrain.max,
        "sourceS2ContentExtension": "glb",
        "rootGeometricError": input.geometric_error.terrain,
        "tilesetRootProperty": {},
        "tilesetExtensionsUsed": [],
        "tilesetExtensionsRequired": [],
        "tilesetMetadata": {},
        "tilesetSchema": {},
        "baseGlobeTerrainUri": BASE_GLOBE_TERRAIN_URI,
    });
    let rasters = &input.terrain.rasters;
    if let Some(elevation) = &rasters.elevation {
        config["elevationRasterContent"] = json!(elevation);
    }
    if let Some(imagery) = &rasters.imagery {
        config["imageryRasterContent"] = json!(imagery);
    }
    if !rasters.classes.is_empty() {
        let mut classes = Map::new();
        for (name, raster) in &rasters.classes {
            let colors = class_colors
                .get(name)
                .with_context(|| format!("No colors read for class raster {name}"))?;
            // Numeric order, as IDs, for reading
            let mut by_id = BTreeMap::new();
            for (id, color) in colors {
                let id: u8 = id
                    .parse()
                    .with_context(|| format!("Class raster {name}: class {id:?} isn't 0-255"))?;
                by_id.insert(id, color.clone());
            }
            classes.insert(
                name.clone(),
                json!({ "content": raster.content, "colors": by_id }),
            );
        }
        config["classRasters"] = Value::Object(classes);
    }
    let Value::Object(config) = config else {
        unreachable!()
    };
    Ok(TemplateLayer {
        name: "terrain".to_string(),
        config,
        group: json!({
            "class": "tileset",
            "properties": {
                "name": "Refined Terrain",
                "content_type": "MESH",
                "data_model_version": data_model.metadata.version,
                "refined_tp_version": input.product.refined_tp_version,
            }
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const INPUT: &str = r#"
        [product]
        id = "refined-ste-8.0"
        name = "Refined STE 3D Terrain Pack 8.0"
        refined_tp_version = "8.0"

        [data_model]
        path = "dm.json"

        [layout]
        terrain = "terrain.3tz"
        vectors = "vectors/{group}/{name}{suffix}.3tz"
        suffixes = { point = "Pnt", curve = "Crv", surface = "Srf" }
        schemas = "extensions/MAXAR_content_geojson/properties/{fcode}_{geometry}.schema.json"

        [levels]
        package = 7
        terrain = { min = 7, max = 12 }
        vectors = 12

        [geometric_error]
        terrain = 131072
        vectors = 4096
        models = 16384

        [dimensions]
        point = "3d"
        curve = "3d"
        surface = "2d"
        three_d = ["AL013_surface"]

        [[extra_layers]]
        group = "Navmesh"
        name = "Navmesh64m"
        fcode = "NAVMESH_64M"
        geometry = "surface"

        [models]
        inline = ["AL013"]
        tile_level = { AL013 = 14 }

        [terrain.rasters]
        elevation = "dtm/{FACE}/{LEVEL}/{COL}/{ROW}.tif"
        imagery = "imagery/{FACE}/{LEVEL}/{COL}/{ROW}.jpg"
        classes = { lulc = { content = "lulc/{FACE}/{LEVEL}/{COL}/{ROW}.png", colors = "lulc.toml" } }
    "#;

    fn data_model() -> DataModel {
        serde_json::from_value(json!({
            "metadata": { "version": "05-18-2026_1_4b0edb70aa" },
            "features": {
                "point": {
                    "AL013": { "group": "Population", "name": "Building",
                               "required_attributes": ["UFI"], "optional_attributes": ["OWT_MDL", "HGT"] },
                    "GC035": { "group": "Aeronautic", "name": "Aeronautical Aid to Navigation" }
                },
                "curve": {
                    "AT005": { "group": "UtilityInfrastructure", "name": "Cable (Power Transmission Line)",
                               "optional_attributes": ["OWT_MDL"] }
                },
                "surface": {
                    "AL013": { "group": "Population", "name": "Building" },
                    "BH082": { "group": "Hydrography", "name": "Inland Waterbody (e.g. Lake, Reservoir)" }
                }
            }
        }))
        .unwrap()
    }

    fn generate(input: &str) -> Result<Template> {
        let input: Input = toml::from_str(input).unwrap();
        let colors = BTreeMap::from([(
            "lulc".to_string(),
            BTreeMap::from([
                ("80".to_string(), "#0064c8".to_string()),
                ("10".to_string(), "#006400".to_string()),
            ]),
        )]);
        template(&input, &data_model(), &colors)
    }

    fn layer<'a>(template: &'a Template, name: &str) -> &'a TemplateLayer {
        template
            .layers
            .iter()
            .find(|l| l.name == name)
            .unwrap_or_else(|| panic!("no layer {name}"))
    }

    #[test]
    fn archive_names_drop_parentheses_and_join_words_as_they_are() {
        assert_eq!(archive_name("Cable (Power Transmission Line)"), "Cable");
        assert_eq!(
            archive_name("Aeronautical Aid to Navigation"),
            "AeronauticalAidtoNavigation"
        );
        assert_eq!(
            archive_name("Inland Waterbody (e.g. Lake, Reservoir)"),
            "InlandWaterbody"
        );
        assert_eq!(
            archive_name("Non-Building Structure"),
            "NonBuildingStructure"
        );
    }

    #[test]
    fn layers_come_from_the_data_model_and_the_extras() {
        let template = generate(INPUT).unwrap();
        let names: Vec<_> = template.layers.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "terrain",
                "Aeronautic.AeronauticalAidtoNavigationPnt",
                "Hydrography.InlandWaterbodySrf",
                "Navmesh.Navmesh64mSrf",
                "Population.BuildingPnt",
                "Population.BuildingMdl",
                "Population.BuildingSrf",
                "UtilityInfrastructure.CableCrv",
            ]
        );
        assert_eq!(template.data_model_version, "05-18-2026_1_4b0edb70aa");
    }

    #[test]
    fn vector_layers_are_configured_as_the_packages_hold_them() {
        let template = generate(INPUT).unwrap();
        let navmesh = layer(&template, "Navmesh.Navmesh64mSrf");
        assert_eq!(
            Value::Object(navmesh.config.clone()),
            json!({
                "sourceUriContentTemplate": "{SOURCE_ROOT}vectors/Navmesh/Navmesh64mSrf.3tz",
                "sourceS2ContentPackageLevel": 7,
                "sourceS2ContentMinLevel": 12,
                "sourceS2ContentMaxLevel": 12,
                "sourceS2ContentExtension": "geojson",
                "rootGeometricError": 4096.0,
                "tilesetRootProperty": {},
                "tilesetExtensionsUsed": [],
                "tilesetExtensionsRequired": ["MAXAR_content_geojson"],
                "tilesetMetadata": {},
                "tilesetSchema": {},
                "heightsLayer": "{INSTANCE}.terrain",
                "description": "Navmesh: Navmesh64m surfaces",
            })
        );
        assert_eq!(
            navmesh.group["properties"]["feature_geometry_types"],
            json!(["MultiSurface2d"])
        );

        // Points that place models load as far away as models do
        let buildings = layer(&template, "Population.BuildingPnt");
        assert_eq!(buildings.config["rootGeometricError"], json!(16384.0));
        // Whether a package has models is its own to say
        assert!(
            buildings.group["properties"]
                .get("models_present")
                .is_none()
        );
        assert_eq!(
            buildings.group["extensions"]["MAXAR_content_geojson"]["propertiesSchemaUri"],
            json!("extensions/MAXAR_content_geojson/properties/AL013_point.schema.json")
        );
        // 3D surfaces by exception
        let surfaces = layer(&template, "Population.BuildingSrf");
        assert_eq!(
            surfaces.group["properties"]["feature_geometry_types"],
            json!(["MultiSurface"])
        );
        assert_eq!(surfaces.config["rootGeometricError"], json!(4096.0));
        // Curves with models aren't inlined: the transform reads points
        let cables = layer(&template, "UtilityInfrastructure.CableCrv");
        assert_eq!(cables.config["rootGeometricError"], json!(4096.0));
    }

    #[test]
    fn model_layers_inline_their_point_layers_models() {
        let template = generate(INPUT).unwrap();
        let models = layer(&template, "Population.BuildingMdl");
        assert_eq!(
            models.config["sourceUriContentTemplate"],
            json!("{SOURCE_ROOT}vectors/Population/BuildingPnt.3tz")
        );
        assert_eq!(models.config["sourceS2ContentExtension"], json!("glb"));
        assert_eq!(models.config["tilesetExtensionsRequired"], json!([]));
        assert_eq!(
            models.config["contentTransforms"],
            json!([{ "name": "inline_owt_referenced_models", "tileLevel": 14 }])
        );
        assert_eq!(models.group["properties"]["content_type"], json!("MESH"));
        assert_eq!(
            models.group["properties"]["name"],
            json!("Population/BuildingPnt")
        );

        // "all": every point layer with OWT_MDL
        let all = generate(&INPUT.replace(r#"inline = ["AL013"]"#, r#"inline = "all""#)).unwrap();
        let model_layers: Vec<_> = all
            .layers
            .iter()
            .filter(|l| l.name.ends_with("Mdl"))
            .map(|l| l.name.as_str())
            .collect();
        assert_eq!(model_layers, ["Population.BuildingMdl"]);
    }

    #[test]
    fn terrain_has_its_rasters_and_the_instances_base_globe() {
        let template = generate(INPUT).unwrap();
        let terrain = &template.layers[0];
        assert_eq!(terrain.name, "terrain");
        assert_eq!(
            terrain.config["baseGlobeTerrainUri"],
            json!(BASE_GLOBE_TERRAIN_URI)
        );
        assert_eq!(terrain.config["sourceS2ContentMinLevel"], json!(7));
        assert_eq!(
            serde_json::to_string(&terrain.config["classRasters"]["lulc"]["colors"]).unwrap(),
            r##"{"10":"#006400","80":"#0064c8"}"##
        );
    }

    #[test]
    fn mistakes_in_the_input_are_errors() {
        let typo = INPUT.replace("three_d", "three_dee");
        assert!(toml::from_str::<Input>(&typo).is_err());
        let unknown = INPUT.replace(r#"["AL013_surface"]"#, r#"["XX999_surface"]"#);
        assert!(generate(&unknown).is_err());
        let not_points = INPUT.replace(r#"inline = ["AL013"]"#, r#"inline = ["AT005"]"#);
        assert!(generate(&not_points).is_err());
        let orphan_level = INPUT.replace(r#"inline = ["AL013"]"#, "inline = []");
        assert!(generate(&orphan_level).is_err());
    }
}
