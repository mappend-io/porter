//! Templates for OWT Refined terrain packs (dapper's `vricon_ste_refined`
//! packages): terrain, a vector layer per feature type in the OWT data model,
//! navmesh, and model layers for buildings and bridges. The packs' conventions
//! (how archives are named, what each layer's tileset says, which layers
//! place models) are written down here as they are, not configured: this is
//! the one product it's for. What varies between datasets of it is given:
//! the data model, the terrain's leaf level and texture resolution.

use crate::{
    BASE_GLOBE_TERRAIN_URI, INSTANCE, PROPERTIES_SCHEMA_URI, SOURCE_ROOT, Template, TemplateLayer,
};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// The finest and coarsest leaf texture resolution in meters, as packs'
/// `min_leaf_texture_resolution` and `max_leaf_texture_resolution` give it:
/// written `0.5`, or `0.5..1.0` where some leaf textures are coarser (OWT-O's,
/// away from extracted and inset sources)
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct LeafTextureResolution {
    pub min: f64,
    pub max: f64,
}

impl std::str::FromStr for LeafTextureResolution {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let meters = |part: &str| {
            part.trim()
                .parse::<f64>()
                .ok()
                .filter(|m| m.is_finite() && *m > 0.0)
                .ok_or_else(|| format!("{part:?} isn't a resolution in meters"))
        };
        let (min, max) = match s.split_once("..") {
            Some((min, max)) => (meters(min)?, meters(max)?),
            None => (meters(s)?, meters(s)?),
        };
        if min > max {
            return Err(format!("{s:?}: the finest resolution comes first"));
        }
        Ok(Self { min, max })
    }
}

/// How the packs store the terrain's imagery: in its glTF textures and in the
/// rasters beside them. The base globe's stays JPEG.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub enum ImageryFormat {
    #[default]
    Jpg,
    /// OWT-O's, with `EXT_texture_webp` in the glTF
    Webp,
}

impl ImageryFormat {
    fn extension(self) -> &'static str {
        match self {
            ImageryFormat::Jpg => "jpg",
            ImageryFormat::Webp => "webp",
        }
    }
}

impl std::str::FromStr for ImageryFormat {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "jpg" => Ok(ImageryFormat::Jpg),
            "webp" => Ok(ImageryFormat::Webp),
            _ => Err(format!("{s:?} isn't jpg or webp")),
        }
    }
}

/// What varies between templates of Refined packs
pub struct Options {
    /// What instances name the template by, e.g. `refined-ste-8.0-ngc`
    pub id: String,
    pub name: String,
    /// The terrain's deepest level: 12 for NGC (1.0m), 13 for RVCT (0.5m)
    pub terrain_leaf_level: i32,
    /// The terrain's leaf texture resolution in meters
    pub leaf_texture_resolution: LeafTextureResolution,
    pub imagery_format: ImageryFormat,
    /// The F-codes of the point layers whose models the packs bake into
    /// `{Name}Mdl.3tz` beside the points, one mesh per terrain leaf tile, as
    /// dapper's `inline_point_models` and `point_model_f_codes` do: `AL013` for
    /// OWT-O. Their points lose their model references, and other points'
    /// models are dropped. Empty where points reference their models
    /// (`OWT_MDL`), as in NGC and RVCT packs.
    pub inline_point_models: Vec<String>,
    /// The packs hold models extracted from the surface, in
    /// `extracted_veg.3tz` and `extracted_bridges.3tz`, as dapper's
    /// `restore_dhm_models` makes them: OWT-O's
    pub extracted_models: bool,
    /// As packs' metadata gives it, e.g. `8.0`
    pub refined_tp_version: String,
}

impl Options {
    /// Points reference their models (`OWT_MDL`) rather than the packs
    /// inlining them
    fn points_reference_models(&self) -> bool {
        self.inline_point_models.is_empty()
    }

    /// The geometric error at L0 of every tileset of the packs, halving each
    /// level down, as dapper gives it (`level_0_geometric_error` in its
    /// finalize): 8 times the finest leaf imagery resolution at the leaf
    /// level. The tiles Porter builds above the packages continue it upwards,
    /// so errors only fall on the way down into a package. 32768 for NGC
    /// (1.0m at L12), RVCT and OWT-O (0.5m at L13).
    fn level_0_geometric_error(&self) -> f64 {
        self.leaf_texture_resolution.min * 8.0 * 2f64.powi(self.terrain_leaf_level)
    }
}

// The packs: a package per S2 L7 cell, terrain from L7, vector content at L12
const PACKAGE_LEVEL: i32 = 7;
const TERRAIN_MIN_LEVEL: i32 = 7;
const VECTOR_LEVEL: i32 = 12;
const TERRAIN_ARCHIVE: &str = "terrain.3tz";

/// Surfaces that aren't draped, as `{fcode}`: building surfaces, inland
/// waterbodies and tidal water. Other surfaces are 2D; points and curves 3D.
const SURFACES_3D: [&str; 3] = ["AL013", "BA040", "BH082"];

/// Layers the data model doesn't define: (group, name, F-code)
const NAVMESH: [(&str, &str, &str); 2] = [
    ("Navmesh", "Navmesh32m", "NAVMESH_32M"),
    ("Navmesh", "Navmesh64m", "NAVMESH_64M"),
];

/// The attribute features place models by. dapper marks it, and the models'
/// rotation, in the properties schema of a layer whose package has models: in
/// practice, point layers. A template is for every package, so every point
/// layer whose features can carry it gets them.
const MODEL_ATTRIBUTE: &str = "OWT_MDL";
/// Where points reference their models: the point layers whose models Porter
/// serves as models too: inlined (`Mdl` layers) and bundled per cell.
/// Buildings, bridge spans and bridge piers, mostly a model each; trees and
/// walls, a few models placed many times, are read by their points.
const MODEL_POINTS: [&str; 3] = ["AL013", "AQ045", "AQ056"];
/// Inlined models' `tileLevel`, by F-code
const MODEL_TILE_LEVELS: [(&str, i32); 1] = [("AL013", 14)];
/// Models extracted from the surface, where packs have them: (layer and
/// archive name, what packs title them)
const EXTRACTED_MODELS: [(&str, &str); 2] = [
    ("extracted_veg", "Extracted Vegetation"),
    ("extracted_bridges", "Extracted Bridges"),
];
/// The level of model bundles of the points that place models
const MODEL_BUNDLE_LEVEL: i32 = 14;

const TILESET_SCHEMA: &str = include_str!("../owt_refined/tileset-schema.json");
const LULC_COLORS: &str = include_str!("../owt_refined/lulc-colors.toml");

/// The parts of the OWT data model's single JSON file the template needs
#[derive(Debug, Deserialize)]
pub struct DataModel {
    pub metadata: DataModelMetadata,
    pub features: BTreeMap<Geometry, BTreeMap<String, Feature>>,
    #[serde(default)]
    pub attributes: BTreeMap<String, Attribute>,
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
    #[serde(default)]
    pub extras: FeatureExtras,
}

#[derive(Debug, Default, Deserialize)]
pub struct FeatureExtras {
    /// For the producer's own use, like model deconfliction: not in packs
    /// that are released
    #[serde(default)]
    pub internal_feature: bool,
}

#[derive(Debug, Deserialize)]
pub struct Attribute {
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub r#type: AttributeType,
}

#[derive(Clone, Copy, Debug, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AttributeType {
    Enum,
    Integer,
    Real,
    String,
}

impl AttributeType {
    /// The type properties schemas give: coded values are integers
    fn schema_type(self) -> &'static str {
        match self {
            AttributeType::Enum | AttributeType::Integer => "Integer",
            AttributeType::Real => "Float",
            AttributeType::String => "String",
        }
    }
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

    /// Its archives' suffix
    fn suffix(self) -> &'static str {
        match self {
            Geometry::Point => "Pnt",
            Geometry::Curve => "Crv",
            Geometry::Surface => "Srf",
        }
    }

    fn title(self) -> &'static str {
        match self {
            Geometry::Point => "Point",
            Geometry::Curve => "Curve",
            Geometry::Surface => "Surface",
        }
    }

    fn plural(self) -> &'static str {
        match self {
            Geometry::Point => "points",
            Geometry::Curve => "curves",
            Geometry::Surface => "surfaces",
        }
    }

    /// The geometry type packs' tileset metadata gives: 2D for draped
    fn geometry_type(self, fcode: &str) -> String {
        match self {
            Geometry::Point => "MultiPoint".to_string(),
            Geometry::Curve => "MultiCurve".to_string(),
            Geometry::Surface if SURFACES_3D.contains(&fcode) => "MultiSurface".to_string(),
            Geometry::Surface => "MultiSurface2d".to_string(),
        }
    }

    /// The GeoJSON geometry type, as properties schemas give it
    fn geojson_type(self) -> &'static str {
        match self {
            Geometry::Point => "MultiPoint",
            Geometry::Curve => "MultiLineString",
            Geometry::Surface => "MultiPolygon",
        }
    }
}

/// A feature name as packs' archives name it: what's in parentheses dropped,
/// the words joined as they are. "Cable (Power Transmission Line)" is
/// `Cable`, "Aeronautical Aid to Navigation" is `AeronauticalAidtoNavigation`.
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

/// A feature attribute, as properties schemas list it
struct SchemaAttribute {
    id: String,
    name: String,
    description: String,
    r#type: AttributeType,
    required: bool,
}

/// One vector layer
struct VectorLayer {
    group: String,
    name: String,
    fcode: String,
    geometry: Geometry,
    attributes: Vec<SchemaAttribute>,
}

impl VectorLayer {
    /// Its features can carry the model attribute
    fn has_model_attribute(&self) -> bool {
        self.attributes.iter().any(|a| a.id == MODEL_ATTRIBUTE)
    }

    /// Its properties schema marks the model and its rotation: points whose
    /// features can place models
    fn marks_models(&self) -> bool {
        self.geometry == Geometry::Point && self.has_model_attribute()
    }

    fn key(&self) -> String {
        format!("{}_{}", self.fcode, self.geometry.as_str())
    }

    /// Its archive's name, like `BuildingPnt`
    fn archive(&self) -> String {
        format!("{}{}", archive_name(&self.name), self.geometry.suffix())
    }

    /// Its name in an instance, like `Population.BuildingPnt`
    fn layer_name(&self) -> String {
        format!("{}.{}", self.group, self.archive())
    }

    /// Porter serves its points' models as models too (see `MODEL_POINTS`)
    fn places_models(&self) -> bool {
        self.geometry == Geometry::Point && MODEL_POINTS.contains(&self.fcode.as_str())
    }

    fn from_data_model(
        geometry: Geometry,
        fcode: &str,
        feature: &Feature,
        attributes: &BTreeMap<String, Attribute>,
    ) -> Result<Self> {
        let required = feature.required_attributes.iter().map(|id| (id, true));
        let optional = feature.optional_attributes.iter().map(|id| (id, false));
        let attributes = required
            .chain(optional)
            .map(|(id, required)| {
                let attribute = attributes
                    .get(id)
                    .with_context(|| format!("{fcode}_{}: no attribute {id}", geometry.as_str()))?;
                Ok(SchemaAttribute {
                    id: id.clone(),
                    name: attribute.name.clone(),
                    description: attribute.description.clone().unwrap_or_default(),
                    r#type: attribute.r#type,
                    required,
                })
            })
            .collect::<Result<_>>()?;
        Ok(VectorLayer {
            group: feature.group.clone(),
            name: feature.name.clone(),
            fcode: fcode.to_string(),
            geometry,
            attributes,
        })
    }

    fn navmesh((group, name, fcode): (&str, &str, &str)) -> Self {
        VectorLayer {
            group: group.to_string(),
            name: name.to_string(),
            fcode: fcode.to_string(),
            geometry: Geometry::Surface,
            attributes: vec![SchemaAttribute {
                id: "TERRAIN_TYPE".to_string(),
                name: "Terrain type".to_string(),
                description: String::new(),
                r#type: AttributeType::Integer,
                required: true,
            }],
        }
    }

    /// Its features' properties schema, as packs hold them at
    /// `extensions/MAXAR_content_geojson/properties/{fcode}_{geometry}.schema.json`:
    /// F_CODE, then the required and optional attributes in the data model's
    /// order; where points place models, their model and its rotation marked,
    /// if points reference their models
    fn properties_schema(&self, points_reference_models: bool) -> Value {
        let marks_models = points_reference_models && self.marks_models();
        let f_code = SchemaAttribute {
            id: "F_CODE".to_string(),
            name: "Feature Code".to_string(),
            description: "The code that defines what the feature is.".to_string(),
            r#type: AttributeType::String,
            required: true,
        };
        let properties: Vec<Value> = std::iter::once(&f_code)
            .chain(&self.attributes)
            .map(|attribute| {
                let mut property = json!({
                    "description": format!("{} - {}", attribute.name, attribute.description),
                    "id": attribute.id,
                    "required": attribute.required,
                    "type": attribute.r#type.schema_type(),
                });
                let semantic = match attribute.id.as_str() {
                    MODEL_ATTRIBUTE if marks_models => Some("MODEL_URI"),
                    "AOO" if marks_models => Some("MODEL_ROTATION_Z_CW"),
                    _ => None,
                };
                if let Some(semantic) = semantic {
                    property["semantic"] = json!(semantic);
                }
                property
            })
            .collect();
        json!({
            "geometry": { "dimensions": 3, "type": self.geometry.geojson_type() },
            "name": format!("{} ({})", archive_name(&self.name), self.geometry.title()),
            "properties": properties,
            "semantic": self.key(),
        })
    }
}

/// The template of Refined packs built with `data_model`
pub fn template(options: &Options, data_model: &DataModel) -> Result<Template> {
    if !(TERRAIN_MIN_LEVEL..=30).contains(&options.terrain_leaf_level) {
        bail!(
            "The terrain leaf level must be between {TERRAIN_MIN_LEVEL} and 30, not {}",
            options.terrain_leaf_level
        );
    }
    let mut vectors = BTreeMap::new();
    let all = data_model
        .features
        .iter()
        .flat_map(|(&geometry, features)| {
            features
                .iter()
                .filter(|(_, feature)| !feature.extras.internal_feature)
                .map(move |(fcode, feature)| {
                    VectorLayer::from_data_model(geometry, fcode, feature, &data_model.attributes)
                })
        });
    for layer in all.chain(NAVMESH.into_iter().map(|n| Ok(VectorLayer::navmesh(n)))) {
        let layer = layer?;
        if let Some(other) = vectors.insert(layer.layer_name(), layer) {
            bail!("Two layers would be named {}", other.layer_name());
        }
    }
    let referenced = options.points_reference_models();
    if referenced {
        for fcode in MODEL_POINTS {
            if !vectors
                .values()
                .any(|l| l.fcode == fcode && l.places_models())
            {
                bail!("The data model has no {fcode} points, which place models");
            }
        }
    }
    for fcode in &options.inline_point_models {
        if !vectors
            .values()
            .any(|l| l.fcode == *fcode && l.marks_models())
        {
            bail!("The data model has no {fcode} points with models to inline");
        }
    }

    let common = |options: &Options| {
        json!({
            "data_model_version": data_model.metadata.version,
            "refined_tp_version": options.refined_tp_version,
            "schema": "wff/18",
            "wff_version": "1.8",
        })
    };
    let mut layers = vec![terrain_layer(options, common(options))];
    for (name, layer) in &vectors {
        let path = format!(
            "vectors/{}/{}{}.3tz",
            layer.group,
            archive_name(&layer.name),
            layer.geometry.suffix()
        );
        let source_layer = format!("{}/{}", layer.group, layer.archive());

        let mut properties = common(options);
        properties["name"] = json!(source_layer);
        properties["content_type"] = json!("VECTOR");
        properties["geometry_model"] = json!("OBJECTS");
        properties["f_codes"] = json!([layer.fcode]);
        properties["feature_geometry_types"] = json!([layer.geometry.geometry_type(&layer.fcode)]);
        let metadata = json!({
            "class": "tileset",
            "properties": properties,
            "extensions": {
                "MAXAR_content_geojson": { "propertiesSchemaUri": PROPERTIES_SCHEMA_URI }
            }
        });
        // Points that place models Porter serves as models
        let places_models = referenced && layer.places_models();
        let mut config = vector_config(options, &path, metadata);
        config["tilesetRootProperty"] = json!({
            "extensions": { "MAXAR_content_geojson": { "extras": { "draftVersion": "0.0.0" } } }
        });
        config["tilesetExtensionsUsed"] = json!(["MAXAR_content_geojson"]);
        config["tilesetExtensionsRequired"] = json!(["MAXAR_content_geojson"]);
        config["description"] = json!(format!(
            "{}: {} {}",
            layer.group,
            layer.name,
            layer.geometry.plural()
        ));
        config["propertiesSchema"] = layer.properties_schema(referenced);
        if places_models {
            config["modelBundleLevel"] = json!(MODEL_BUNDLE_LEVEL);
        }
        layers.push(template_layer(name.clone(), config));

        let model_name = format!("{}.{}Mdl", layer.group, archive_name(&layer.name));
        // Its models as the packs inline them, beside its points
        if layer.geometry == Geometry::Point && options.inline_point_models.contains(&layer.fcode) {
            let path = format!(
                "vectors/{}/{}Mdl.3tz",
                layer.group,
                archive_name(&layer.name)
            );
            let title = format!("{} Models", archive_name(&layer.name));
            let description = format!("{}: {} models", layer.group, layer.name);
            layers.push(package_models_layer(
                options,
                common(options),
                model_name,
                &path,
                &title,
                &description,
            ));
        }
        // Its models, inlined by Porter: one glTF per tile
        else if places_models {
            let mut properties = common(options);
            properties["name"] = json!(source_layer);
            properties["content_type"] = json!("MESH");
            properties["geometry_model"] = json!("OBJECTS");
            properties["f_codes"] = json!([layer.fcode]);
            let metadata = json!({ "class": "tileset", "properties": properties });
            let mut config = vector_config(options, &path, metadata);
            config["sourceS2ContentExtension"] = json!("glb");
            let tile_level = MODEL_TILE_LEVELS
                .iter()
                .find(|(fcode, _)| *fcode == layer.fcode);
            config["contentTransforms"] = json!([match tile_level {
                Some((_, level)) => {
                    json!({ "name": "inline_owt_referenced_models", "tileLevel": level })
                }
                None => json!("inline_owt_referenced_models"),
            }]);
            config["description"] = json!(format!("{}: {} models", layer.group, layer.name));
            layers.push(template_layer(model_name, config));
        }
    }
    if options.extracted_models {
        for (name, title) in EXTRACTED_MODELS {
            let path = format!("{name}.3tz");
            layers.push(package_models_layer(
                options,
                common(options),
                name.to_string(),
                &path,
                title,
                title,
            ));
        }
    }

    let mut tileset_schema: Value =
        serde_json::from_str(TILESET_SCHEMA).context("The tileset schema doesn't parse")?;
    tileset_schema["id"] = json!(schema_id(&options.id));

    Ok(Template {
        id: options.id.clone(),
        name: options.name.clone(),
        tileset_schema: Some(tileset_schema),
        layers,
    })
}

fn template_layer(name: String, config: Value) -> TemplateLayer {
    let Value::Object(config) = config else {
        unreachable!("A layer config is an object")
    };
    TemplateLayer { name, config }
}

/// What every vector and model layer's config has
fn vector_config(options: &Options, path: &str, metadata: Value) -> Value {
    json!({
        "sourceUriContentTemplate": format!("{SOURCE_ROOT}{path}"),
        "sourceS2ContentPackageLevel": PACKAGE_LEVEL,
        "sourceS2ContentMinLevel": VECTOR_LEVEL,
        "sourceS2ContentMaxLevel": VECTOR_LEVEL,
        "sourceS2ContentExtension": "geojson",
        "rootGeometricError": options.level_0_geometric_error(),
        "tilesetRootProperty": {},
        "tilesetExtensionsUsed": [],
        "tilesetExtensionsRequired": [],
        "tilesetMetadata": metadata,
        "heightsLayer": format!("{INSTANCE}.terrain"),
    })
}

fn terrain_layer(options: &Options, mut properties: Value) -> TemplateLayer {
    properties["name"] = json!("Refined Terrain");
    properties["content_type"] = json!("MESH");
    properties["capture_platform"] = json!("SATELLITE");
    properties["capture_sensor"] = json!("ELECTRO_OPTICAL");
    properties["geometry_model"] = json!("BARE_EARTH");
    properties["texture_features"] = json!(["owt_lulc"]);
    properties["max_leaf_texture_resolution"] = json!(options.leaf_texture_resolution.max);
    properties["min_leaf_texture_resolution"] = json!(options.leaf_texture_resolution.min);
    let colors: BTreeMap<String, String> =
        toml::from_str(LULC_COLORS).expect("The lulc colors parse");
    let colors: BTreeMap<u8, String> = colors
        .into_iter()
        .map(|(id, color)| (id.parse().expect("A class is 0-255"), color))
        .collect();
    let imagery = format!(
        "imagery/{{FACE}}/{{LEVEL}}/{{COL}}/{{ROW}}.{}",
        options.imagery_format.extension()
    );
    let mut config = json!({
        "description": "Terrain",
        "sourceUriContentTemplate": format!("{SOURCE_ROOT}{TERRAIN_ARCHIVE}"),
        "sourceS2ContentPackageLevel": PACKAGE_LEVEL,
        "sourceS2ContentMinLevel": TERRAIN_MIN_LEVEL,
        "sourceS2ContentMaxLevel": options.terrain_leaf_level,
        "sourceS2ContentExtension": "glb",
        "rootGeometricError": options.level_0_geometric_error(),
        "tilesetRootProperty": textured_mesh_root_property(options),
        "tilesetExtensionsUsed": ["3DTILES_content_gltf", "VRICON_class"],
        "tilesetExtensionsRequired": ["3DTILES_content_gltf"],
        "tilesetMetadata": { "class": "tileset", "properties": properties },
        "baseGlobeTerrainUri": BASE_GLOBE_TERRAIN_URI,
        "elevationRasterContent": "dtm/{FACE}/{LEVEL}/{COL}/{ROW}.tif",
        "imageryRasterContent": imagery,
        "classRasters": {
            "lulc": { "content": "lulc/{FACE}/{LEVEL}/{COL}/{ROW}.png", "colors": colors }
        },
    });
    if options.imagery_format != ImageryFormat::Jpg {
        config["baseGlobeImageryRasterContent"] = json!("imagery/{FACE}/{LEVEL}/{COL}/{ROW}.jpg");
    }
    template_layer("terrain".to_string(), config)
}

/// The tileset extensions of the packs' textured meshes, terrain and models:
/// their glTF's, and the land cover class texture
fn textured_mesh_root_property(options: &Options) -> Value {
    let mut gltf_required = vec!["KHR_texture_transform"];
    let mut gltf_used = vec![
        "EXT_mesh_features",
        "EXT_structural_metadata",
        "KHR_materials_unlit",
        "KHR_texture_transform",
        "MAXAR_image_ortho",
    ];
    if options.imagery_format == ImageryFormat::Webp {
        gltf_required.push("EXT_texture_webp");
        gltf_used.push("EXT_texture_webp");
        gltf_required.sort();
        gltf_used.sort();
    }
    json!({ "extensions": {
        "3DTILES_content_gltf": {
            "extensionsRequired": gltf_required,
            "extensionsUsed": gltf_used,
            "extras": { "draftVersion": "0.0.0" },
        },
        "VRICON_class": { "texture": [{ "class": 4352, "name": "owt_lulc" }] },
    }})
}

/// A model tileset the packs hold, served as they hold it: textured meshes
/// down to the terrain's leaf level, at `path` in each package
fn package_models_layer(
    options: &Options,
    mut properties: Value,
    name: String,
    path: &str,
    title: &str,
    description: &str,
) -> TemplateLayer {
    properties["name"] = json!(title);
    properties["content_type"] = json!("MESH");
    properties["geometry_model"] = json!("OBJECTS");
    properties["capture_platform"] = json!("SATELLITE");
    properties["capture_sensor"] = json!("ELECTRO_OPTICAL");
    properties["texture_features"] = json!(["owt_lulc"]);
    let metadata = json!({ "class": "tileset", "properties": properties });
    let mut config = vector_config(options, path, metadata);
    config["sourceS2ContentExtension"] = json!("glb");
    config["sourceS2ContentMinLevel"] = json!(options.terrain_leaf_level);
    config["sourceS2ContentMaxLevel"] = json!(options.terrain_leaf_level);
    config["tilesetRootProperty"] = textured_mesh_root_property(options);
    config["tilesetExtensionsUsed"] = json!(["3DTILES_content_gltf", "VRICON_class"]);
    config["tilesetExtensionsRequired"] = json!(["3DTILES_content_gltf"]);
    config["description"] = json!(description);
    template_layer(name, config)
}

/// The schema id of a template: its id as an identifier
fn schema_id(id: &str) -> String {
    let id: String = id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if id.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{id}")
    } else {
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Map;

    fn data_model() -> DataModel {
        serde_json::from_value(json!({
            "metadata": { "version": "05-18-2026_1_4b0edb70aa" },
            "features": {
                "point": {
                    "AL013": { "group": "Population", "name": "Building",
                               "required_attributes": ["UFI", "HGT"], "optional_attributes": ["OWT_MDL", "AOO"] },
                    "AQ045": { "group": "TransportationGround", "name": "Bridge Span",
                               "optional_attributes": ["OWT_MDL"] },
                    "AQ056": { "group": "TransportationGround", "name": "Bridge Pier",
                               "optional_attributes": ["OWT_MDL"] },
                    "GC035": { "group": "Aeronautic", "name": "Aeronautical Aid to Navigation" },
                    "AL241": { "group": "Structure", "name": "Tower", "optional_attributes": ["OWT_MDL"] }
                },
                "curve": {
                    "AT005": { "group": "UtilityInfrastructure", "name": "Cable (Power Transmission Line)",
                               "optional_attributes": ["OWT_MDL"] }
                },
                "surface": {
                    "AL013": { "group": "Population", "name": "Building" },
                    "EC015": { "group": "Vegetation", "name": "Forest" },
                    // Internal: not a layer
                    "OT012": { "group": "Information", "name": "Building Function",
                               "extras": { "internal_feature": true } }
                }
            },
            "attributes": {
                "UFI": { "name": "Unique Entity Identifier", "description": "A unique identifier.", "type": "string" },
                "HGT": { "name": "Height Above Surface Level", "description": "The height.", "type": "real" },
                "OWT_MDL": { "name": "Model", "description": "The model.", "type": "string" },
                "AOO": { "name": "Angle of Orientation", "description": "The angle.", "type": "real" }
            }
        }))
        .unwrap()
    }

    fn ngc() -> Options {
        Options {
            id: "refined-ste-8.0-ngc".to_string(),
            name: "Refined STE 3D Terrain Pack 8.0 (NGC)".to_string(),
            terrain_leaf_level: 12,
            leaf_texture_resolution: "1.0".parse().unwrap(),
            imagery_format: ImageryFormat::Jpg,
            inline_point_models: vec![],
            extracted_models: false,
            refined_tp_version: "8.0".to_string(),
        }
    }

    fn layer<'a>(template: &'a Template, name: &str) -> &'a Map<String, Value> {
        &template
            .layers
            .iter()
            .find(|l| l.name == name)
            .unwrap_or_else(|| panic!("no layer {name}"))
            .config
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
    fn layers_are_terrain_the_data_models_navmesh_and_models() {
        let template = template(&ngc(), &data_model()).unwrap();
        let names: Vec<_> = template.layers.iter().map(|l| l.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "terrain",
                "Aeronautic.AeronauticalAidtoNavigationPnt",
                "Navmesh.Navmesh32mSrf",
                "Navmesh.Navmesh64mSrf",
                "Population.BuildingPnt",
                "Population.BuildingMdl",
                "Population.BuildingSrf",
                "Structure.TowerPnt",
                "TransportationGround.BridgePierPnt",
                "TransportationGround.BridgePierMdl",
                "TransportationGround.BridgeSpanPnt",
                "TransportationGround.BridgeSpanMdl",
                "UtilityInfrastructure.CableCrv",
                "Vegetation.ForestSrf",
            ]
        );
        assert_eq!(
            template.tileset_schema.unwrap()["id"],
            "refined_ste_8_0_ngc"
        );
    }

    #[test]
    fn terrain_has_the_leaf_level_and_resolution_given() {
        let mut rvct = ngc();
        rvct.terrain_leaf_level = 13;
        rvct.leaf_texture_resolution = "0.5".parse().unwrap();
        let template = template(&rvct, &data_model()).unwrap();
        let terrain = layer(&template, "terrain");
        assert_eq!(terrain["sourceS2ContentMaxLevel"], 13);
        let properties = &terrain["tilesetMetadata"]["properties"];
        assert_eq!(properties["max_leaf_texture_resolution"], 0.5);
        assert_eq!(properties["min_leaf_texture_resolution"], 0.5);

        // OWT-O: coarser leaf textures away from extracted sources
        let mut owt_o = rvct;
        owt_o.leaf_texture_resolution = "0.5..1.0".parse().unwrap();
        let template = super::template(&owt_o, &data_model()).unwrap();
        let properties = &layer(&template, "terrain")["tilesetMetadata"]["properties"];
        assert_eq!(properties["min_leaf_texture_resolution"], 0.5);
        assert_eq!(properties["max_leaf_texture_resolution"], 1.0);
        for bad in ["1.0..0.5", "0", "-1", "a", "0.5..", "..1"] {
            assert!(bad.parse::<LeafTextureResolution>().is_err(), "{bad}");
        }
        assert_eq!(properties["data_model_version"], "05-18-2026_1_4b0edb70aa");
        assert_eq!(terrain["classRasters"]["lulc"]["colors"]["80"], "#0064c8");

        let mut bad = ngc();
        bad.terrain_leaf_level = 6;
        assert!(super::template(&bad, &data_model()).is_err());
    }

    #[test]
    fn every_layer_has_the_packs_geometric_error() {
        // 8 times the finest leaf imagery at the leaf level, as dapper's
        // presets come to: NGC 1.0m at L12, RVCT and OWT-O 0.5m at L13
        let mut rvct = ngc();
        rvct.terrain_leaf_level = 13;
        rvct.leaf_texture_resolution = "0.5".parse().unwrap();
        let mut owt_o = ngc();
        owt_o.terrain_leaf_level = 13;
        owt_o.leaf_texture_resolution = "0.5..1.0".parse().unwrap();
        for options in [ngc(), rvct, owt_o] {
            let template = template(&options, &data_model()).unwrap();
            for layer in &template.layers {
                assert_eq!(
                    layer.config["rootGeometricError"], 32768.0,
                    "{}",
                    layer.name
                );
            }
        }
    }

    #[test]
    fn webp_imagery_is_in_the_rasters_and_the_gltf_but_not_the_base_globe() {
        let template = template(&ngc(), &data_model()).unwrap();
        let jpg = layer(&template, "terrain");
        assert_eq!(
            jpg["imageryRasterContent"],
            "imagery/{FACE}/{LEVEL}/{COL}/{ROW}.jpg"
        );
        assert!(!jpg.contains_key("baseGlobeImageryRasterContent"));

        let mut owt_o = ngc();
        owt_o.imagery_format = "webp".parse().unwrap();
        let template = super::template(&owt_o, &data_model()).unwrap();
        let webp = layer(&template, "terrain");
        assert_eq!(
            webp["imageryRasterContent"],
            "imagery/{FACE}/{LEVEL}/{COL}/{ROW}.webp"
        );
        assert_eq!(
            webp["baseGlobeImageryRasterContent"],
            "imagery/{FACE}/{LEVEL}/{COL}/{ROW}.jpg"
        );
        // As OWT-O packs declare it
        let gltf = &webp["tilesetRootProperty"]["extensions"]["3DTILES_content_gltf"];
        assert_eq!(
            gltf["extensionsRequired"],
            json!(["EXT_texture_webp", "KHR_texture_transform"])
        );
        assert_eq!(
            gltf["extensionsUsed"],
            json!([
                "EXT_mesh_features",
                "EXT_structural_metadata",
                "EXT_texture_webp",
                "KHR_materials_unlit",
                "KHR_texture_transform",
                "MAXAR_image_ortho"
            ])
        );
        assert!("png".parse::<ImageryFormat>().is_err());
    }

    #[test]
    fn vector_layers_are_as_the_packs_hold_them() {
        let template = template(&ngc(), &data_model()).unwrap();
        let forest = layer(&template, "Vegetation.ForestSrf");
        assert_eq!(
            forest["sourceUriContentTemplate"],
            "{SOURCE_ROOT}vectors/Vegetation/ForestSrf.3tz"
        );
        assert_eq!(forest["rootGeometricError"], 32768.0);
        assert_eq!(forest["heightsLayer"], "{INSTANCE}.terrain");
        assert_eq!(forest["description"], "Vegetation: Forest surfaces");
        let properties = &forest["tilesetMetadata"]["properties"];
        assert_eq!(properties["name"], "Vegetation/ForestSrf");
        assert_eq!(
            properties["feature_geometry_types"],
            json!(["MultiSurface2d"])
        );
        assert!(!forest.contains_key("modelBundleLevel"));
        // Building surfaces aren't draped
        let surfaces = layer(&template, "Population.BuildingSrf");
        assert_eq!(
            surfaces["tilesetMetadata"]["properties"]["feature_geometry_types"],
            json!(["MultiSurface"])
        );
        // Points that place models serve bundles
        let buildings = layer(&template, "Population.BuildingPnt");
        assert_eq!(buildings["modelBundleLevel"], 14);
        // Other points with OWT_MDL don't
        let towers = layer(&template, "Structure.TowerPnt");
        assert!(!towers.contains_key("modelBundleLevel"));
    }

    #[test]
    fn properties_schemas_come_from_the_data_models_attributes() {
        let template = template(&ngc(), &data_model()).unwrap();
        assert_eq!(
            layer(&template, "Population.BuildingPnt")["propertiesSchema"],
            json!({
                "geometry": { "dimensions": 3, "type": "MultiPoint" },
                "name": "Building (Point)",
                "properties": [
                    { "description": "Feature Code - The code that defines what the feature is.",
                      "id": "F_CODE", "required": true, "type": "String" },
                    { "description": "Unique Entity Identifier - A unique identifier.",
                      "id": "UFI", "required": true, "type": "String" },
                    { "description": "Height Above Surface Level - The height.",
                      "id": "HGT", "required": true, "type": "Float" },
                    { "description": "Model - The model.",
                      "id": "OWT_MDL", "required": false, "type": "String", "semantic": "MODEL_URI" },
                    { "description": "Angle of Orientation - The angle.",
                      "id": "AOO", "required": false, "type": "Float", "semantic": "MODEL_ROTATION_Z_CW" },
                ],
                "semantic": "AL013_point",
            })
        );
        let towers = &layer(&template, "Structure.TowerPnt")["propertiesSchema"];
        // Every point layer that can place models marks them, as dapper marks
        // a package's layer that has models; curves don't
        assert_eq!(towers["properties"][1]["id"], "OWT_MDL");
        assert_eq!(towers["properties"][1]["semantic"], "MODEL_URI");
        let cables = &layer(&template, "UtilityInfrastructure.CableCrv")["propertiesSchema"];
        assert!(cables["properties"][1].get("semantic").is_none());
        let navmesh = &layer(&template, "Navmesh.Navmesh64mSrf")["propertiesSchema"];
        assert_eq!(navmesh["name"], "Navmesh64m (Surface)");
        assert_eq!(
            navmesh["properties"][1],
            json!({ "description": "Terrain type - ", "id": "TERRAIN_TYPE",
                    "required": true, "type": "Integer" })
        );
    }

    #[test]
    fn model_layers_inline_the_points_models() {
        let template = template(&ngc(), &data_model()).unwrap();
        let models = layer(&template, "Population.BuildingMdl");
        assert_eq!(
            models["sourceUriContentTemplate"],
            "{SOURCE_ROOT}vectors/Population/BuildingPnt.3tz"
        );
        assert_eq!(models["sourceS2ContentExtension"], "glb");
        assert_eq!(
            models["contentTransforms"],
            json!([{ "name": "inline_owt_referenced_models", "tileLevel": 14 }])
        );
        assert_eq!(
            layer(&template, "TransportationGround.BridgeSpanMdl")["contentTransforms"],
            json!(["inline_owt_referenced_models"])
        );
        assert_eq!(
            models["tilesetMetadata"]["properties"]["content_type"],
            "MESH"
        );
        assert!(!models.contains_key("propertiesSchema"));
    }

    #[test]
    fn packs_with_inlined_and_extracted_models_serve_them_as_stored() {
        // OWT-O: building models inlined by the packs, other points' dropped
        let mut owt_o = ngc();
        owt_o.terrain_leaf_level = 13;
        owt_o.imagery_format = ImageryFormat::Webp;
        owt_o.leaf_texture_resolution = "0.5..1.0".parse().unwrap();
        owt_o.inline_point_models = vec!["AL013".to_string()];
        owt_o.extracted_models = true;
        let template = template(&owt_o, &data_model()).unwrap();
        let names: Vec<_> = template.layers.iter().map(|l| l.name.as_str()).collect();
        assert!(!names.contains(&"TransportationGround.BridgeSpanMdl"));
        assert_eq!(
            names[names.len() - 2..],
            ["extracted_veg", "extracted_bridges"]
        );

        let models = layer(&template, "Population.BuildingMdl");
        assert_eq!(
            models["sourceUriContentTemplate"],
            "{SOURCE_ROOT}vectors/Population/BuildingMdl.3tz"
        );
        assert!(!models.contains_key("contentTransforms"));
        assert_eq!(models["sourceS2ContentMaxLevel"], 13);
        assert_eq!(
            models["tilesetMetadata"]["properties"]["name"],
            "Building Models"
        );
        let gltf = &models["tilesetRootProperty"]["extensions"]["3DTILES_content_gltf"];
        assert!(
            gltf["extensionsRequired"]
                .as_array()
                .unwrap()
                .contains(&json!("EXT_texture_webp"))
        );
        assert_eq!(
            layer(&template, "extracted_veg")["sourceUriContentTemplate"],
            "{SOURCE_ROOT}extracted_veg.3tz"
        );

        // Points don't place models: no model semantics or bundles
        let buildings = layer(&template, "Population.BuildingPnt");
        assert!(!buildings.contains_key("modelBundleLevel"));
        assert_eq!(buildings["rootGeometricError"], 32768.0);
        assert!(
            !buildings["propertiesSchema"]
                .to_string()
                .contains("MODEL_URI")
        );

        owt_o.inline_point_models = vec!["EC015".to_string()];
        assert!(super::template(&owt_o, &data_model()).is_err());
    }

    #[test]
    fn a_data_model_without_the_model_points_is_an_error() {
        let mut data_model = data_model();
        data_model
            .features
            .get_mut(&Geometry::Point)
            .unwrap()
            .remove("AQ056");
        assert!(template(&ngc(), &data_model).is_err());
    }
}
