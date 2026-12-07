//! A template from a TOML description of a product and the OWT data model it
//! names: terrain, a vector layer per feature type the data model defines
//! (and any it doesn't), and model layers inlining point layers' models. Each
//! layer has the tileset metadata, schema and extensions its packages give
//! it, and each vector layer the properties schema of its features.

use crate::{BASE_GLOBE_TERRAIN_URI, INSTANCE, SOURCE_ROOT, Template, TemplateLayer};
use anyhow::{Context, Result, bail};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};

/// The inputs a TOML description gives: the description itself, or with
/// `[variants.<name>]` sections, one per variant, each its section merged over
/// the rest of the description. A variant's product id is `{id}-{name}` and its
/// name `{name} ({NAME})`, unless the variant sets them.
pub fn inputs(toml_text: &str) -> Result<Vec<Input>> {
    let mut base: toml::Table = toml::from_str(toml_text)?;
    let variants = match base.remove("variants") {
        None => return Ok(vec![base.try_into()?]),
        Some(toml::Value::Table(variants)) if !variants.is_empty() => variants,
        Some(_) => bail!("variants must be a table of variants"),
    };
    let product = |key: &str| -> Result<String> {
        base.get("product")
            .and_then(|p| p.get(key))
            .and_then(toml::Value::as_str)
            .map(str::to_string)
            .with_context(|| format!("product.{key} is missing"))
    };
    let (id, name) = (product("id")?, product("name")?);
    variants
        .into_iter()
        .map(|(variant, overrides)| {
            let toml::Value::Table(overrides) = overrides else {
                bail!("variants.{variant} must be a table");
            };
            let mut merged = base.clone();
            let defaults: toml::Table = toml::from_str(&format!(
                "[product]\nid = {:?}\nname = {:?}\n",
                format!("{id}-{variant}"),
                format!("{name} ({})", variant.to_uppercase()),
            ))?;
            merge(&mut merged, defaults);
            merge(&mut merged, overrides);
            merged
                .try_into()
                .with_context(|| format!("Variant {variant}"))
        })
        .collect()
}

/// `overrides` merged into `table`: tables key by key, anything else replaced
fn merge(table: &mut toml::Table, overrides: toml::Table) {
    for (key, value) in overrides {
        match (table.get_mut(&key), value) {
            (Some(toml::Value::Table(existing)), toml::Value::Table(value)) => {
                merge(existing, value)
            }
            (_, value) => {
                table.insert(key, value);
            }
        }
    }
}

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
    pub tileset: Tilesets,
    #[serde(default)]
    pub properties_schema: PropertiesSchema,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Product {
    pub id: String,
    pub name: String,
}

/// What vector layers' properties schemas have besides the data model's
/// attributes
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PropertiesSchema {
    /// Attributes every schema starts with, like `F_CODE`
    #[serde(default)]
    pub leading: Vec<ExtraAttribute>,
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
    /// Model layers, and the point layers whose points place models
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

    /// A layer's geometry type, as packages' tileset metadata gives it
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

    /// The GeoJSON geometry type, as properties schemas give it
    fn geojson_type(self) -> &'static str {
        match self {
            Geometry::Point => "MultiPoint",
            Geometry::Curve => "MultiLineString",
            Geometry::Surface => "MultiPolygon",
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
    /// Its features' attributes, besides `F_CODE`
    #[serde(default)]
    pub attributes: Vec<ExtraAttribute>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ExtraAttribute {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    pub r#type: AttributeType,
    #[serde(default)]
    pub required: bool,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Models {
    /// The attribute a feature places its model by, like `OWT_MDL`: the point
    /// layers whose features have it are the ones "all" selects
    #[serde(default)]
    pub attribute: Option<String>,
    /// Semantics that the properties schemas of the points that place models
    /// give attributes, like `{ OWT_MDL = "MODEL_URI" }`
    #[serde(default)]
    pub semantics: BTreeMap<String, String>,
    /// Point layers (by F-code) whose points place models: their properties
    /// schemas have the `semantics`, and they load as far away as models do
    #[serde(default)]
    pub points: Selection,
    /// Of those, the ones also served as inlined models (`Mdl` layers)
    #[serde(default)]
    pub inline: Selection,
    /// A model layer's `tileLevel`, by F-code
    #[serde(default)]
    pub tile_level: BTreeMap<String, i32>,
    /// The level at which the points that place models serve bundles of
    /// every model a cell's points place (`modelBundleLevel`)
    #[serde(default)]
    pub bundle_level: Option<i32>,
}

/// Point layers by F-code, or "all": every point layer whose features carry
/// `OWT_MDL`
#[derive(Debug, Default, Deserialize)]
#[serde(untagged)]
pub enum Selection {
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

impl Selection {
    fn contains(&self, layer: &VectorLayer) -> bool {
        layer.geometry == Geometry::Point
            && match self {
                Selection::None => false,
                Selection::All(_) => layer.has_models,
                Selection::Some(fcodes) => fcodes.contains(&layer.fcode),
            }
    }

    fn named(&self) -> impl Iterator<Item = &String> {
        match self {
            Selection::Some(fcodes) => Some(fcodes.iter()),
            _ => None,
        }
        .into_iter()
        .flatten()
    }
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

/// What each layer's root tileset has, as its packages' tilesets have it
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Tilesets {
    /// The metadata schema of every layer (classes `tileset` and `tile`), a
    /// JSON file relative to the TOML. Its id is the product's.
    pub schema: String,
    /// Metadata properties of every layer
    #[serde(default)]
    pub properties: Map<String, Value>,
    #[serde(default)]
    pub terrain: KindTileset,
    #[serde(default)]
    pub vectors: KindTileset,
    #[serde(default)]
    pub models: KindTileset,
}

/// The tileset of one kind of layer. Its strings can name the layer's
/// variables (see `Variables`).
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KindTileset {
    /// The layer's description
    #[serde(default)]
    pub description: Option<String>,
    /// Metadata properties of the kind, over those of every layer
    #[serde(default)]
    pub properties: Map<String, Value>,
    /// The metadata's extensions
    #[serde(default)]
    pub metadata_extensions: Map<String, Value>,
    #[serde(default)]
    pub extensions_used: Vec<String>,
    #[serde(default)]
    pub extensions_required: Vec<String>,
    /// The tileset's extensions
    #[serde(default)]
    pub extensions: Map<String, Value>,
}

/// Files the TOML names, read: class raster colors by name, and the tileset
/// schema
pub struct Resources {
    pub class_colors: BTreeMap<String, BTreeMap<String, String>>,
    pub tileset_schema: Value,
}

/// A layer's variables, named `{name}` in the TOML's tileset strings:
/// `{data_model_version}` for every layer, and for vector and model layers
/// `{group}`, `{name}` (the data model's), `{layer}` (its archive's name, like
/// `BuildingPnt`), `{fcode}`, `{geometry}`, `{geometry_type}` (like
/// `MultiSurface2d`) and `{geometry_plural}`. Placeholders in capitals, like
/// `{PROPERTIES_SCHEMA_URI}`, are left as they are, for Porter.
type Variables = BTreeMap<&'static str, String>;

/// `value` with its strings' variables filled in. A lowercase `{name}` that
/// isn't a variable is an error, as a typo.
fn fill(value: &Value, vars: &Variables) -> Result<Value> {
    Ok(match value {
        Value::String(s) => Value::String(fill_str(s, vars)?),
        Value::Array(items) => {
            Value::Array(items.iter().map(|v| fill(v, vars)).collect::<Result<_>>()?)
        }
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(k, v)| Ok((k.clone(), fill(v, vars)?)))
                .collect::<Result<_>>()?,
        ),
        other => other.clone(),
    })
}

fn fill_str(s: &str, vars: &Variables) -> Result<String> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let name = after.find('}').map(|end| &after[..end]).filter(|name| {
            !name.is_empty() && name.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        });
        match name {
            Some(name) => {
                let value = vars
                    .get(name)
                    .with_context(|| format!("No variable {{{name}}} for {s:?}"))?;
                out.push_str(value);
                rest = &after[name.len() + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// A layer's tileset metadata: every layer's properties and its kind's,
/// and its kind's metadata extensions, filled in
fn tileset_metadata(tilesets: &Tilesets, kind: &KindTileset, vars: &Variables) -> Result<Value> {
    let mut properties = Map::new();
    for (key, value) in tilesets.properties.iter().chain(&kind.properties) {
        properties.insert(key.clone(), fill(value, vars)?);
    }
    let mut metadata = json!({ "class": "tileset", "properties": properties });
    if !kind.metadata_extensions.is_empty() {
        metadata["extensions"] = fill(&Value::Object(kind.metadata_extensions.clone()), vars)?;
    }
    Ok(metadata)
}

/// A layer's description, from its kind's, filled in
fn description(kind: &KindTileset, vars: &Variables) -> Result<Option<Value>> {
    kind.description
        .as_ref()
        .map(|d| Ok(json!(fill_str(d, vars)?)))
        .transpose()
}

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

/// A feature attribute, as properties schemas list it
#[derive(Clone)]
struct SchemaAttribute {
    id: String,
    name: String,
    description: String,
    r#type: AttributeType,
    required: bool,
}

/// One vector layer to generate
struct VectorLayer {
    group: String,
    name: String,
    fcode: String,
    geometry: Geometry,
    /// Whether the data model gives its features `OWT_MDL`
    has_models: bool,
    attributes: Vec<SchemaAttribute>,
}

impl VectorLayer {
    fn key(&self) -> String {
        format!("{}_{}", self.fcode, self.geometry.as_str())
    }

    fn from_data_model(
        geometry: Geometry,
        fcode: &str,
        feature: &Feature,
        attributes: &BTreeMap<String, Attribute>,
        model_attribute: Option<&str>,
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
            has_models: model_attribute.is_some_and(|model| {
                feature
                    .required_attributes
                    .iter()
                    .chain(&feature.optional_attributes)
                    .any(|id| id == model)
            }),
            attributes,
        })
    }

    /// Its features' properties schema, as packages hold them at
    /// `extensions/MAXAR_content_geojson/properties/{fcode}_{geometry}.schema.json`:
    /// the leading attributes, then the layer's own, each with its semantic
    /// if the layer's points place models
    fn properties_schema(
        &self,
        leading: &[ExtraAttribute],
        semantics: Option<&BTreeMap<String, String>>,
    ) -> Value {
        let leading = leading.iter().map(|a| SchemaAttribute {
            id: a.id.clone(),
            name: a.name.clone(),
            description: a.description.clone(),
            r#type: a.r#type,
            required: a.required,
        });
        let properties: Vec<Value> = leading
            .chain(self.attributes.iter().map(SchemaAttribute::clone))
            .map(|attribute| {
                let mut property = json!({
                    "description": format!("{} - {}", attribute.name, attribute.description),
                    "id": attribute.id,
                    "required": attribute.required,
                    "type": attribute.r#type.schema_type(),
                });
                if let Some(semantic) = semantics.and_then(|s| s.get(&attribute.id)) {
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

/// The schema id of a product: its id as an identifier
fn schema_id(product_id: &str) -> String {
    let id: String = product_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    if id.starts_with(|c: char| c.is_ascii_digit()) {
        format!("_{id}")
    } else {
        id
    }
}

/// The template for `input`, with the data model and the files it names read
pub fn template(input: &Input, data_model: &DataModel, resources: &Resources) -> Result<Template> {
    let models = &input.models;
    let mut vectors = vec![];
    for (&geometry, features) in &data_model.features {
        for (fcode, feature) in features {
            vectors.push(VectorLayer::from_data_model(
                geometry,
                fcode,
                feature,
                &data_model.attributes,
                models.attribute.as_deref(),
            )?);
        }
    }
    vectors.extend(input.extra_layers.iter().map(|extra| {
        VectorLayer {
            group: extra.group.clone(),
            name: extra.name.clone(),
            fcode: extra.fcode.clone(),
            geometry: extra.geometry,
            has_models: false,
            attributes: extra
                .attributes
                .iter()
                .map(|a| SchemaAttribute {
                    id: a.id.clone(),
                    name: a.name.clone(),
                    description: a.description.clone(),
                    r#type: a.r#type,
                    required: a.required,
                })
                .collect(),
        }
    }));

    let mut named: BTreeMap<String, (String, VectorLayer)> = BTreeMap::new();
    for layer in vectors {
        let suffix = input
            .layout
            .suffixes
            .get(&layer.geometry)
            .with_context(|| format!("No suffix for {} layers", layer.geometry.as_str()))?;
        let archive = format!("{}{suffix}", archive_name(&layer.name));
        let name = format!("{}.{archive}", layer.group);
        if let Some((_, other)) = named.get(&name) {
            bail!("{name} is both {} and {}", other.key(), layer.key());
        }
        named.insert(name, (archive, layer));
    }

    let keys: BTreeSet<String> = named.values().map(|(_, l)| l.key()).collect();
    for key in input
        .dimensions
        .three_d
        .iter()
        .chain(&input.dimensions.two_d)
    {
        if !keys.contains(key) {
            bail!("Dimension exception {key} names no layer");
        }
    }
    let selects_all =
        matches!(models.points, Selection::All(_)) || matches!(models.inline, Selection::All(_));
    if selects_all && models.attribute.is_none() {
        bail!("models \"all\" needs models.attribute, the attribute features place models by");
    }
    for fcode in models.points.named().chain(models.inline.named()) {
        if !keys.contains(&format!("{fcode}_point")) {
            bail!("Models {fcode} names no point layer");
        }
    }
    let points = |layer: &VectorLayer| models.points.contains(layer);
    let inline = |layer: &VectorLayer| models.inline.contains(layer);
    for (_, layer) in named.values() {
        if inline(layer) && !points(layer) {
            bail!(
                "Inlined models {} aren't among the points that place models",
                layer.fcode
            );
        }
    }

    let tileset = &input.tileset;
    let data_model_version = data_model.metadata.version.clone();
    let mut layers = vec![terrain_layer(input, &data_model_version, resources)?];
    for (name, (archive, layer)) in &named {
        let path = input
            .layout
            .vectors
            .replace("{group}", &layer.group)
            .replace("{name}", &archive_name(&layer.name))
            .replace("{suffix}", input.layout.suffixes[&layer.geometry].as_str());
        let dimension = if input.dimensions.three_d.contains(&layer.key()) {
            Dimension::ThreeD
        } else if input.dimensions.two_d.contains(&layer.key()) {
            Dimension::TwoD
        } else {
            match layer.geometry {
                Geometry::Point => input.dimensions.point,
                Geometry::Curve => input.dimensions.curve,
                Geometry::Surface => input.dimensions.surface,
            }
        };
        let places_models = points(layer);
        let geometric_error = if places_models {
            input.geometric_error.models
        } else {
            input.geometric_error.vectors
        };
        let vars: Variables = BTreeMap::from([
            ("data_model_version", data_model_version.clone()),
            ("group", layer.group.clone()),
            ("name", layer.name.clone()),
            ("layer", archive.clone()),
            ("fcode", layer.fcode.clone()),
            ("geometry", layer.geometry.as_str().to_string()),
            ("geometry_type", layer.geometry.geometry_type(dimension)),
            ("geometry_plural", layer.geometry.plural().to_string()),
        ]);

        let metadata = tileset_metadata(tileset, &tileset.vectors, &vars)
            .with_context(|| format!("Layer {name}"))?;
        let mut config = layer_config(input, &tileset.vectors, &path, geometric_error, metadata);
        if let Some(description) = description(&tileset.vectors, &vars)? {
            config.insert("description".into(), description);
        }
        let semantics = places_models.then_some(&models.semantics);
        config.insert(
            "propertiesSchema".into(),
            layer.properties_schema(&input.properties_schema.leading, semantics),
        );
        if places_models && let Some(level) = models.bundle_level {
            config.insert("modelBundleLevel".into(), json!(level));
        }
        layers.push(TemplateLayer {
            name: name.clone(),
            config,
        });

        if inline(layer) {
            let metadata = tileset_metadata(tileset, &tileset.models, &vars)
                .with_context(|| format!("Models of {name}"))?;
            let mut config = layer_config(
                input,
                &tileset.models,
                &path,
                input.geometric_error.models,
                metadata,
            );
            config.insert("sourceS2ContentExtension".into(), json!("glb"));
            let transform = match models.tile_level.get(&layer.fcode) {
                Some(level) => {
                    json!({ "name": "inline_owt_referenced_models", "tileLevel": level })
                }
                None => json!("inline_owt_referenced_models"),
            };
            config.insert("contentTransforms".into(), json!([transform]));
            if let Some(description) = description(&tileset.models, &vars)? {
                config.insert("description".into(), description);
            }
            let point_suffix = input.layout.suffixes[&Geometry::Point].as_str();
            let model_name = format!(
                "{}.{}Mdl",
                layer.group,
                archive.trim_end_matches(point_suffix)
            );
            layers.push(TemplateLayer {
                name: model_name,
                config,
            });
        }
    }

    if let Some(level) = models.bundle_level
        && !(input.levels.vectors..=30).contains(&level)
    {
        bail!(
            "bundle_level {level} must be between the vector level {} and 30",
            input.levels.vectors
        );
    }
    for fcode in models.tile_level.keys() {
        if !named.values().any(|(_, l)| l.fcode == *fcode && inline(l)) {
            bail!("tile_level {fcode} names no model layer");
        }
    }

    let mut tileset_schema = resources.tileset_schema.clone();
    let Some(schema) = tileset_schema.as_object_mut() else {
        bail!("The tileset schema isn't a JSON object");
    };
    schema.insert("id".into(), json!(schema_id(&input.product.id)));

    Ok(Template {
        id: input.product.id.clone(),
        name: input.product.name.clone(),
        tileset_schema: Some(tileset_schema),
        layers,
    })
}

/// What every vector and model layer's config has
fn layer_config(
    input: &Input,
    kind: &KindTileset,
    path: &str,
    geometric_error: f64,
    metadata: Value,
) -> Map<String, Value> {
    let config = json!({
        "sourceUriContentTemplate": format!("{SOURCE_ROOT}{path}"),
        "sourceS2ContentPackageLevel": input.levels.package,
        "sourceS2ContentMinLevel": input.levels.vectors,
        "sourceS2ContentMaxLevel": input.levels.vectors,
        "sourceS2ContentExtension": "geojson",
        "rootGeometricError": geometric_error,
        "tilesetRootProperty": root_property(kind),
        "tilesetExtensionsUsed": kind.extensions_used,
        "tilesetExtensionsRequired": kind.extensions_required,
        "tilesetMetadata": metadata,
        "heightsLayer": format!("{INSTANCE}.terrain"),
    });
    match config {
        Value::Object(map) => map,
        _ => unreachable!(),
    }
}

/// A kind's tileset extensions, as a layer's `tilesetRootProperty`
fn root_property(kind: &KindTileset) -> Value {
    if kind.extensions.is_empty() {
        json!({})
    } else {
        json!({ "extensions": kind.extensions })
    }
}

fn terrain_layer(
    input: &Input,
    data_model_version: &str,
    resources: &Resources,
) -> Result<TemplateLayer> {
    let kind = &input.tileset.terrain;
    let vars: Variables = BTreeMap::from([("data_model_version", data_model_version.to_string())]);
    let mut config = json!({
        "sourceUriContentTemplate": format!("{SOURCE_ROOT}{}", input.layout.terrain),
        "sourceS2ContentPackageLevel": input.levels.package,
        "sourceS2ContentMinLevel": input.levels.terrain.min,
        "sourceS2ContentMaxLevel": input.levels.terrain.max,
        "sourceS2ContentExtension": "glb",
        "rootGeometricError": input.geometric_error.terrain,
        "tilesetRootProperty": root_property(kind),
        "tilesetExtensionsUsed": kind.extensions_used,
        "tilesetExtensionsRequired": kind.extensions_required,
        "tilesetMetadata": tileset_metadata(&input.tileset, kind, &vars).context("Terrain")?,
        "baseGlobeTerrainUri": BASE_GLOBE_TERRAIN_URI,
    });
    if let Some(description) = description(kind, &vars)? {
        config["description"] = description;
    }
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
            let colors = resources
                .class_colors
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
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const INPUT: &str = r#"
        [product]
        id = "refined-ste-8.0"
        name = "Refined STE 3D Terrain Pack 8.0"

        [data_model]
        path = "dm.json"

        [layout]
        terrain = "terrain.3tz"
        vectors = "vectors/{group}/{name}{suffix}.3tz"
        suffixes = { point = "Pnt", curve = "Crv", surface = "Srf" }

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
        attributes = [{ id = "TERRAIN_TYPE", name = "Terrain type", type = "integer", required = true }]

        [models]
        attribute = "OWT_MDL"
        semantics = { OWT_MDL = "MODEL_URI", AOO = "MODEL_ROTATION_Z_CW" }
        points = ["AL013"]
        inline = ["AL013"]
        tile_level = { AL013 = 14 }
        bundle_level = 14

        [terrain.rasters]
        elevation = "dtm/{FACE}/{LEVEL}/{COL}/{ROW}.tif"
        classes = { lulc = { content = "lulc/{FACE}/{LEVEL}/{COL}/{ROW}.png", colors = "lulc.toml" } }

        [tileset]
        schema = "schema.json"
        properties = { schema = "wff/18", wff_version = "1.8", refined_tp_version = "8.0", data_model_version = "{data_model_version}" }

        [tileset.terrain]
        description = "Terrain"
        properties = { name = "Refined Terrain", content_type = "MESH", geometry_model = "BARE_EARTH" }
        extensions_used = ["3DTILES_content_gltf", "VRICON_class"]
        extensions_required = ["3DTILES_content_gltf"]
        extensions = { VRICON_class = { texture = [{ class = 4352, name = "owt_lulc" }] } }

        [tileset.vectors]
        description = "{group}: {name} {geometry_plural}"
        properties = { name = "{group}/{layer}", content_type = "VECTOR", geometry_model = "OBJECTS", f_codes = ["{fcode}"], feature_geometry_types = ["{geometry_type}"] }
        metadata_extensions = { MAXAR_content_geojson = { propertiesSchemaUri = "{PROPERTIES_SCHEMA_URI}" } }
        extensions_used = ["MAXAR_content_geojson"]
        extensions_required = ["MAXAR_content_geojson"]
        extensions = { MAXAR_content_geojson = { extras = { draftVersion = "0.0.0" } } }

        [tileset.models]
        description = "{group}: {name} models"
        properties = { name = "{group}/{layer}", content_type = "MESH", geometry_model = "OBJECTS", f_codes = ["{fcode}"] }

        [properties_schema]
        leading = [{ id = "F_CODE", name = "Feature Code", description = "The code that defines what the feature is.", type = "string", required = true }]
    "#;

    fn data_model() -> DataModel {
        serde_json::from_value(json!({
            "metadata": { "version": "05-18-2026_1_4b0edb70aa" },
            "features": {
                "point": {
                    "AL013": { "group": "Population", "name": "Building",
                               "required_attributes": ["UFI", "HGT"], "optional_attributes": ["OWT_MDL", "AOO"] },
                    "GC035": { "group": "Aeronautic", "name": "Aeronautical Aid to Navigation" },
                    "AL241": { "group": "Structure", "name": "Tower", "optional_attributes": ["OWT_MDL"] }
                },
                "curve": {
                    "AT005": { "group": "UtilityInfrastructure", "name": "Cable (Power Transmission Line)",
                               "optional_attributes": ["OWT_MDL"] }
                },
                "surface": {
                    "AL013": { "group": "Population", "name": "Building" },
                    "BH082": { "group": "Hydrography", "name": "Inland Waterbody (e.g. Lake, Reservoir)" }
                }
            },
            "attributes": {
                "UFI": { "name": "Unique Entity Identifier", "description": "A unique identifier.", "type": "string" },
                "HGT": { "name": "Height Above Surface Level", "description": "The height.", "type": "real", "unit": "Metre" },
                "OWT_MDL": { "name": "Model", "description": "The model.", "type": "string" },
                "AOO": { "name": "Angle of Orientation", "description": "The angle.", "type": "real" }
            }
        }))
        .unwrap()
    }

    fn generate(input: &str) -> Result<Template> {
        let input: Input = toml::from_str(input).unwrap();
        let resources = Resources {
            class_colors: BTreeMap::from([(
                "lulc".to_string(),
                BTreeMap::from([
                    ("80".to_string(), "#0064c8".to_string()),
                    ("10".to_string(), "#006400".to_string()),
                ]),
            )]),
            tileset_schema: json!({ "classes": { "tileset": {}, "tile": {} } }),
        };
        template(&input, &data_model(), &resources)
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
                "Structure.TowerPnt",
                "UtilityInfrastructure.CableCrv",
            ]
        );
        assert_eq!(
            template.tileset_schema,
            Some(json!({ "id": "refined_ste_8_0", "classes": { "tileset": {}, "tile": {} } }))
        );
    }

    #[test]
    fn vector_layers_are_configured_as_the_packages_hold_them() {
        let template = generate(INPUT).unwrap();
        let navmesh = layer(&template, "Navmesh.Navmesh64mSrf");
        let mut config = navmesh.config.clone();
        config.remove("propertiesSchema");
        assert_eq!(
            Value::Object(config),
            json!({
                "sourceUriContentTemplate": "{SOURCE_ROOT}vectors/Navmesh/Navmesh64mSrf.3tz",
                "sourceS2ContentPackageLevel": 7,
                "sourceS2ContentMinLevel": 12,
                "sourceS2ContentMaxLevel": 12,
                "sourceS2ContentExtension": "geojson",
                "rootGeometricError": 4096.0,
                "tilesetRootProperty": {
                    "extensions": { "MAXAR_content_geojson": { "extras": { "draftVersion": "0.0.0" } } }
                },
                "tilesetExtensionsUsed": ["MAXAR_content_geojson"],
                "tilesetExtensionsRequired": ["MAXAR_content_geojson"],
                "tilesetMetadata": {
                    "class": "tileset",
                    "properties": {
                        "content_type": "VECTOR",
                        "data_model_version": "05-18-2026_1_4b0edb70aa",
                        "f_codes": ["NAVMESH_64M"],
                        "feature_geometry_types": ["MultiSurface2d"],
                        "geometry_model": "OBJECTS",
                        "name": "Navmesh/Navmesh64mSrf",
                        "refined_tp_version": "8.0",
                        "schema": "wff/18",
                        "wff_version": "1.8",
                    },
                    "extensions": {
                        "MAXAR_content_geojson": { "propertiesSchemaUri": "{PROPERTIES_SCHEMA_URI}" }
                    }
                },
                "heightsLayer": "{INSTANCE}.terrain",
                "description": "Navmesh: Navmesh64m surfaces",
            })
        );

        // Points that place models load as far away as models do; other
        // points with OWT_MDL don't, nor do curves
        let buildings = layer(&template, "Population.BuildingPnt");
        assert_eq!(buildings.config["rootGeometricError"], json!(16384.0));
        let towers = layer(&template, "Structure.TowerPnt");
        assert_eq!(towers.config["rootGeometricError"], json!(4096.0));
        // Points that place models serve bundles of them
        assert_eq!(buildings.config["modelBundleLevel"], json!(14));
        assert!(!towers.config.contains_key("modelBundleLevel"));
        let cables = layer(&template, "UtilityInfrastructure.CableCrv");
        assert_eq!(cables.config["rootGeometricError"], json!(4096.0));
        // 3D surfaces by exception
        let surfaces = layer(&template, "Population.BuildingSrf");
        assert_eq!(
            surfaces.config["tilesetMetadata"]["properties"]["feature_geometry_types"],
            json!(["MultiSurface"])
        );
    }

    #[test]
    fn properties_schemas_come_from_the_data_models_attributes() {
        let template = generate(INPUT).unwrap();
        // F_CODE, then required attributes, then optional, in the data
        // model's order; model attributes marked where points place models
        assert_eq!(
            layer(&template, "Population.BuildingPnt").config["propertiesSchema"],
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
        let towers = &layer(&template, "Structure.TowerPnt").config["propertiesSchema"];
        assert!(towers["properties"][1].get("semantic").is_none());
        let navmesh = &layer(&template, "Navmesh.Navmesh64mSrf").config["propertiesSchema"];
        assert_eq!(navmesh["name"], json!("Navmesh64m (Surface)"));
        assert_eq!(navmesh["geometry"]["type"], json!("MultiPolygon"));
        assert_eq!(
            navmesh["properties"][1],
            json!({ "description": "Terrain type - ", "id": "TERRAIN_TYPE",
                    "required": true, "type": "Integer" })
        );
        assert_eq!(
            layer(&template, "UtilityInfrastructure.CableCrv").config["propertiesSchema"]["geometry"]
                ["type"],
            json!("MultiLineString")
        );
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
        assert_eq!(models.config["tilesetRootProperty"], json!({}));
        assert!(!models.config.contains_key("propertiesSchema"));
        assert_eq!(
            models.config["contentTransforms"],
            json!([{ "name": "inline_owt_referenced_models", "tileLevel": 14 }])
        );
        assert_eq!(
            models.config["tilesetMetadata"]["properties"]["content_type"],
            json!("MESH")
        );
        assert_eq!(
            models.config["tilesetMetadata"]["properties"]["name"],
            json!("Population/BuildingPnt")
        );

        // "all": every point layer with OWT_MDL
        let all = generate(
            &INPUT
                .replace(r#"points = ["AL013"]"#, r#"points = "all""#)
                .replace(r#"inline = ["AL013"]"#, r#"inline = "all""#),
        )
        .unwrap();
        let model_layers: Vec<_> = all
            .layers
            .iter()
            .filter(|l| l.name.ends_with("Mdl"))
            .map(|l| l.name.as_str())
            .collect();
        assert_eq!(
            model_layers,
            ["Population.BuildingMdl", "Structure.TowerMdl"]
        );
    }

    #[test]
    fn terrain_has_its_rasters_metadata_and_the_instances_base_globe() {
        let template = generate(INPUT).unwrap();
        let terrain = &template.layers[0];
        assert_eq!(terrain.name, "terrain");
        assert_eq!(
            terrain.config["baseGlobeTerrainUri"],
            json!(BASE_GLOBE_TERRAIN_URI)
        );
        assert_eq!(
            serde_json::to_string(&terrain.config["classRasters"]["lulc"]["colors"]).unwrap(),
            r##"{"10":"#006400","80":"#0064c8"}"##
        );
        assert_eq!(
            terrain.config["tilesetMetadata"],
            json!({ "class": "tileset", "properties": {
                "content_type": "MESH",
                "data_model_version": "05-18-2026_1_4b0edb70aa",
                "geometry_model": "BARE_EARTH",
                "name": "Refined Terrain",
                "refined_tp_version": "8.0",
                "schema": "wff/18",
                "wff_version": "1.8",
            }})
        );
        assert_eq!(
            terrain.config["tilesetExtensionsRequired"],
            json!(["3DTILES_content_gltf"])
        );
        assert_eq!(
            terrain.config["tilesetRootProperty"]["extensions"]["VRICON_class"]["texture"][0]["class"],
            json!(4352)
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
        let not_placing = INPUT.replace(r#"inline = ["AL013"]"#, r#"inline = ["AL241"]"#);
        assert!(generate(&not_placing).is_err());
        let orphan_level = INPUT.replace(r#"inline = ["AL013"]"#, "inline = []");
        assert!(generate(&orphan_level).is_err());
        let coarse_bundles = INPUT.replace("bundle_level = 14", "bundle_level = 11");
        assert!(generate(&coarse_bundles).is_err());
    }

    #[test]
    fn variants_are_merged_over_the_description() {
        assert_eq!(inputs(INPUT).unwrap()[0].product.id, "refined-ste-8.0");

        let with_variants = format!(
            "{INPUT}\n{}",
            r#"
            [variants.rvct]
            levels.terrain.max = 13
            tileset.terrain.properties.max_leaf_texture_resolution = 0.5

            [variants.ngc]
            product.name = "NGC globe"
            tileset.terrain.properties.max_leaf_texture_resolution = 1.0
            "#
        );
        let variants = inputs(&with_variants).unwrap();
        let ids: Vec<_> = variants.iter().map(|v| v.product.id.as_str()).collect();
        assert_eq!(ids, ["refined-ste-8.0-ngc", "refined-ste-8.0-rvct"]);
        let (ngc, rvct) = (&variants[0], &variants[1]);
        assert_eq!(ngc.product.name, "NGC globe");
        assert_eq!(rvct.product.name, "Refined STE 3D Terrain Pack 8.0 (RVCT)");
        // Tables merge key by key: the rest of what they override stays
        assert_eq!((rvct.levels.terrain.min, rvct.levels.terrain.max), (7, 13));
        assert_eq!((ngc.levels.terrain.min, ngc.levels.terrain.max), (7, 12));
        let resolution =
            |v: &Input| v.tileset.terrain.properties["max_leaf_texture_resolution"].clone();
        assert_eq!(resolution(rvct), json!(0.5));
        assert_eq!(resolution(ngc), json!(1.0));
        assert_eq!(
            rvct.tileset.terrain.properties["geometry_model"],
            json!("BARE_EARTH")
        );

        let typo = format!("{INPUT}\n[variants.rvct]\nlevels.terrain.maxx = 13\n");
        assert!(inputs(&typo).is_err());
    }

    #[test]
    fn tileset_strings_name_the_layers_variables() {
        let vars: Variables = BTreeMap::from([
            ("group", "Population".to_string()),
            ("layer", "BuildingPnt".to_string()),
        ]);
        assert_eq!(
            fill_str("{group}/{layer}", &vars).unwrap(),
            "Population/BuildingPnt"
        );
        // Capitals are Porter's, and braces that aren't variables stay
        assert_eq!(
            fill_str("{PROPERTIES_SCHEMA_URI} {FACE}/{} {not a var}", &vars).unwrap(),
            "{PROPERTIES_SCHEMA_URI} {FACE}/{} {not a var}"
        );
        assert!(fill_str("{groop}", &vars).is_err());
        assert_eq!(
            fill(&json!({ "f": ["{layer}"], "n": 1 }), &vars).unwrap(),
            json!({ "f": ["BuildingPnt"], "n": 1 })
        );

        // Terrain has no vector layer's variables
        let terrain_group =
            INPUT.replace(r#"name = "Refined Terrain""#, r#"name = "{group} Terrain""#);
        assert!(generate(&terrain_group).is_err());
        // "all" needs the attribute that features place models by
        let all_without_attribute = INPUT
            .replace("attribute = \"OWT_MDL\"\n", "")
            .replace(r#"points = ["AL013"]"#, r#"points = "all""#);
        assert!(generate(&all_without_attribute).is_err());
    }
}
