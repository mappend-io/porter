use crate::heights::CellHeights;
use crate::inline_owt_referenced_models;
use crate::s2_utils::{
    cell_id_from_face_level_col_row, face_level_col_row_from_cell_id, s2_rect_to_region,
    s2_token_to_s2_rect, s2_tokens_to_s2_rect,
};
use crate::{
    tiles3d,
    tiles3d::{Asset, Content, RootProperty, Tile},
};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

// TODO:
// - Need to buffer the rects from tokens for synthesized tiles so the BVs are coherent
pub const MIN_ELEV: f64 = -9000.0;
pub const MAX_ELEV: f64 = 9000.0;

/// Part of every layer hash: bump it when the tiles Porter builds change, so
/// clients don't mix tiles cached from older versions with new ones
const TILES_VERSION: u32 = 4;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LayerDefinition {
    #[serde(skip)]
    pub id: String,
    pub source_uri_content_template: String,
    pub source_s2_content_package_level: i32,
    pub source_s2_content_min_level: i32,
    pub source_s2_content_max_level: i32,
    pub source_s2_content_extension: String,
    pub source_s2_content_coverage_tokens: Vec<String>,
    pub root_geometric_error: f64,
    pub tileset_root_property: tiles3d::RootProperty,
    pub tileset_extensions_used: Vec<String>,
    pub tileset_extensions_required: Vec<String>,
    /// The root tileset's `metadata`, as packages' tilesets have it. A
    /// `{PROPERTIES_SCHEMA_URI}` in it is where `propertiesSchema` is served.
    pub tileset_metadata: Option<serde_json::Value>,
    /// The root tileset's metadata `schema`
    pub tileset_schema: Option<serde_json::Value>,
    // Arbitrary value, helps cache-busting if the underlying content changes
    pub version: i32,
    #[serde(default)]
    pub base_globe_terrain_uri: Option<String>,
    pub asset_id: i64,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub content_transforms: Vec<ContentTransform>,

    // Like: `dtm/{FACE}/{LEVEL}/{COL}/{ROW}.tif`
    #[serde(default, alias = "elevationPngContent")]
    pub elevation_raster_content: Option<String>,

    // Like: `imagery/{FACE}/{LEVEL}/{COL}/{ROW}.jpg`
    #[serde(default)]
    pub imagery_raster_content: Option<String>,

    // The base globe's imagery, where it's stored differently from the
    // packages': `imagery/{FACE}/{LEVEL}/{COL}/{ROW}.jpg` under WebP packages.
    // `imageryRasterContent` if not given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_globe_imagery_raster_content: Option<String>,

    // Rasters of class IDs by name, each served over WMTS with its own colors.
    // Not part of the 3D Tiles hash.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub class_rasters: BTreeMap<String, ClassRaster>,

    /// The layer whose base globe gives heights to the tiles Porter builds,
    /// like a terrain layer for a vector layer. Without it, a layer's own base
    /// globe gives them, if it has one.
    /// For a GeoJSON layer whose points place models (`OWT_MDL`): serve, for
    /// each cell at this level, every model its points place as one bundle,
    /// `{face}/{level}/{col}/{row}.models` beside the GeoJSON
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_bundle_level: Option<i32>,

    /// The properties schema of a GeoJSON layer's features, as packages hold
    /// it (`extensions/MAXAR_content_geojson/properties/…`)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub properties_schema: Option<serde_json::Value>,

    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heights_layer: Option<String>,
    /// Meters below the base globe's heights
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heights_below: Option<f64>,
    /// Meters above the base globe's heights
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub heights_above: Option<f64>,
    /// The Web Mercator zooms vector tiles are built for, for a GeoJSON layer.
    /// From the content level if not given: see `vector_tile_zooms`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_tile_min_zoom: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_tile_max_zoom: Option<u8>,
    /// Which of the features' properties are in a GeoJSON layer's vector
    /// tiles: all of them, if not given
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub vector_tile_properties: Option<VectorTileProperties>,
    /// The base globe giving heights, resolved from `heightsLayer` when the
    /// layer is loaded. Part of the hash, so a new one rebuilds the tiles.
    #[serde(skip)]
    pub heights_base_globe_uri: Option<String>,
    /// The instance whose layer this is, if it is one
    #[serde(skip)]
    pub instance: Option<String>,
}

impl LayerDefinition {
    pub fn geometric_error_for_level(&self, level: i32) -> f64 {
        self.root_geometric_error / 2f64.powi(level.max(0))
    }

    pub fn resolve_content_uri_template(&self, content_root_token: &str) -> String {
        self.source_uri_content_template
            .replace("{CONTENT_ROOT_TOKEN}", content_root_token)
    }

    /// The source content for the package holding this cell, if the cell is at
    /// or below the package level
    pub fn content_package_uri(&self, face: u8, level: i32, col: i32, row: i32) -> Option<String> {
        if level < self.source_s2_content_package_level {
            return None;
        }
        let token = cell_id_from_face_level_col_row(face, level, col, row)
            .parent(self.source_s2_content_package_level as u64)
            .to_token();
        Some(self.resolve_content_uri_template(&token))
    }

    /// The package's tileset for a package token from a request: `None` unless
    /// the token names a cell at the package level, so a request can't put
    /// anything else in the source URI
    pub fn package_tileset_uri(&self, token: &str) -> Option<String> {
        let cell = s2::cellid::CellID::from_token(token);
        let is_package = cell.is_valid()
            && cell.level() as i32 == self.source_s2_content_package_level
            && cell.to_token() == token;
        if !is_package {
            return None;
        }
        let mut uri = self.resolve_content_uri_template(token);
        if uri.ends_with(".3tz") {
            uri.push_str("/tileset.json");
        }
        Some(uri)
    }

    /// Whether tiles at and below the package level are the package's own,
    /// served as they are, rather than built by Porter. Content transforms
    /// build their own tiles from the source content.
    pub fn serves_package_tiles(&self) -> bool {
        self.content_transforms.is_empty()
    }

    /// The deepest level in the tree Porter builds: the package level, whose
    /// tiles are the packages', for layers that serve package tiles, else the
    /// content max level
    fn deepest_tree_level(&self) -> i32 {
        if self.serves_package_tiles() {
            self.source_s2_content_package_level
        } else {
            self.source_s2_content_max_level
        }
    }

    /// Whether Porter builds the tile JSON for a cell at `level`: above the
    /// package level for layers that serve package tiles, else down to the
    /// content level, or a content transform's `tileLevel` below it
    pub fn builds_tile(&self, level: i32) -> bool {
        if self.serves_package_tiles() {
            return level < self.source_s2_content_package_level;
        }
        let tile_level = self
            .inline_owt_referenced_models()
            .and_then(|options| options.tile_level)
            .unwrap_or(self.source_s2_content_max_level);
        level <= self.source_s2_content_max_level.max(tile_level)
    }

    /// The tile JSON for `cell`, from `up`, the way back to the layer's
    /// `{id}/{hash}/` directory: one Porter builds, or the package's own at the
    /// package level
    fn tile_uri(&self, cell: s2::cellid::CellID, up: &str) -> String {
        if !self.builds_tile(cell.level() as i32) {
            return format!("{up}c/{}/tileset.json", cell.to_token());
        }
        let (face, level, col, row) = face_level_col_row_from_cell_id(cell);
        format!("{up}t/{face}/{level}/{col}/{row}.json")
    }

    /// The package archives a viewer will soon read under this cell's tile:
    /// those of its children when they are package tiles, or of its own
    /// package when it's a tile Porter builds between the package and content
    /// levels
    pub fn packages_to_prefetch(&self, face: u8, level: i32, col: i32, row: i32) -> Vec<String> {
        let package_level = self.source_s2_content_package_level;
        if self.serves_package_tiles() {
            if level + 1 != package_level {
                return vec![];
            }
            let coverage = self.coverage_cell_union();
            return cell_id_from_face_level_col_row(face, level, col, row)
                .children()
                .iter()
                .filter(|child| coverage.intersects_cellid(child))
                .map(|child| self.resolve_content_uri_template(&child.to_token()))
                .collect();
        }
        if level < self.source_s2_content_min_level {
            return self
                .content_package_uri(face, level, col, row)
                .into_iter()
                .collect();
        }
        vec![]
    }

    pub fn hash(&self) -> String {
        // TODO: This is fragile if metadata fields are populated using any hashmap values.
        // Revisit this: canonicalize it somehow before hashing.
        // Class rasters don't change 3D Tiles responses, so editing their colors
        // keeps 3D Tiles cached. They have their own hash.
        let tiles_only = LayerDefinition {
            class_rasters: BTreeMap::new(),
            ..self.clone()
        };
        let json = serde_json::to_vec(&tiles_only).expect("Serialization for hash failed");
        let mut hasher = blake3::Hasher::new();
        hasher.update(&TILES_VERSION.to_le_bytes());
        hasher.update(&json);
        // Where heights come from, which heightsLayer only names
        if let Some(uri) = &self.heights_base_globe_uri {
            hasher.update(uri.as_bytes());
        }
        hasher.finalize().to_hex()[..16].to_string()
    }

    /// Hash for a class raster's tile URLs: changes with its source or colors
    pub fn class_raster_hash(&self, name: &str) -> Option<String> {
        let class_raster = self.class_rasters.get(name)?;
        let json = serde_json::to_vec(&(self.hash(), name, class_raster))
            .expect("Serialization for hash failed");
        Some(blake3::hash(&json).to_hex()[..16].to_string())
    }

    pub fn coverage_cell_union(&self) -> s2::cellunion::CellUnion {
        let mut ids = vec![];
        for token in &self.source_s2_content_coverage_tokens {
            ids.push(s2::cellid::CellID::from_token(token));
        }
        let mut union = s2::cellunion::CellUnion(ids);
        union.normalize();
        union
    }

    /// The faces the coverage tokens touch, the cells of the layer's top tiles
    pub fn face_cells(&self) -> Vec<s2::cellid::CellID> {
        self.content_coverage_tokens_by_s2_face()
            .into_keys()
            .map(|face| s2::cellid::CellID::from_face(face as u64))
            .collect()
    }

    /// The cells whose heights a tile Porter builds needs: its own, and its
    /// children's
    pub fn cells_for_heights(
        &self,
        face: u8,
        level: i32,
        col: i32,
        row: i32,
    ) -> Vec<s2::cellid::CellID> {
        let cell = cell_id_from_face_level_col_row(face, level, col, row);
        let mut cells = vec![cell];
        if level < self.deepest_tree_level() {
            let coverage = self.coverage_cell_union();
            cells.extend(
                cell.children()
                    .into_iter()
                    .filter(|child| coverage.intersects_cellid(child)),
            );
        }
        cells
    }

    pub fn root_tileset(&self, heights: &CellHeights) -> tiles3d::Tileset {
        let (min, max) = heights.union(self.face_cells());
        let bounding_volume = s2_rect_to_region(
            &s2_tokens_to_s2_rect(&self.source_s2_content_coverage_tokens),
            min,
            max,
        );

        let hash = self.hash();
        let mut root_property = self.tileset_root_property.clone();
        // Metadata and its schema, as packages' tilesets have them. The schema
        // is here, in the root, so clients find it for the packages' tiles'
        // metadata too.
        let not_empty = |v: &&serde_json::Value| v.as_object().is_none_or(|o| !o.is_empty());
        if let Some(metadata) = self.tileset_metadata.as_ref().filter(not_empty) {
            let uri = format!("{}/{hash}/properties.schema.json", self.id);
            root_property.other.insert(
                "metadata".into(),
                replace_strings(metadata, templates::PROPERTIES_SCHEMA_URI, &uri),
            );
        }
        if let Some(schema) = self.tileset_schema.as_ref().filter(not_empty) {
            root_property.other.insert("schema".into(), schema.clone());
        }
        // The tiles under it name their S2 cells, as packages' do: say so as
        // packages' tilesets do
        let extensions = root_property
            .extensions
            .get_or_insert_with(|| serde_json::json!({}));
        if let Some(extensions) = extensions.as_object_mut() {
            extensions
                .entry("MAXAR_grid")
                .or_insert_with(|| serde_json::json!({ "type": "s2" }));
        }

        tiles3d::Tileset {
            asset: Asset::default(),
            geometric_error: self.geometric_error_for_level(0) * 128.0,
            root: tiles3d::Tile {
                bounding_volume: bounding_volume.clone(),
                geometric_error: self.geometric_error_for_level(0) * 128.0,
                children: vec![],
                content: Some(Content {
                    bounding_volume: None,
                    uri: format!("{}/{hash}/tileset.json", self.id),
                    root_property: RootProperty::default(),
                }),
                refine: Some(tiles3d::RefineMode::Replace),
                root_property: RootProperty::default(),
            },
            root_property,
            extensions_used: self.built_extensions_used(),
            extensions_required: self.tileset_extensions_required.clone(),
        }
    }

    pub fn content_coverage_tokens_by_s2_face(&self) -> BTreeMap<u8, Vec<String>> {
        let mut tokens = BTreeMap::new();
        for token in &self.source_s2_content_coverage_tokens {
            let cell_id = s2::cellid::CellID::from_token(token);
            tokens
                .entry(cell_id.face())
                .or_insert(vec![])
                .push(token.clone());
        }
        tokens
    }

    pub fn synthesize_s2_root(&self, heights: &CellHeights) -> tiles3d::Tileset {
        let populated_faces = self.content_coverage_tokens_by_s2_face();
        let mut children = vec![];
        for (face, tokens) in populated_faces {
            let face_cell = s2::cellid::CellID::from_face(face as u64);
            let (min, max) = heights.get(face_cell);
            let bounding_volume = s2_rect_to_region(&s2_tokens_to_s2_rect(&tokens), min, max);

            let child = tiles3d::Tile {
                bounding_volume: bounding_volume.clone(),
                geometric_error: self.geometric_error_for_level(0) * 64.0,
                children: vec![],
                content: Some(tiles3d::Content {
                    uri: self.tile_uri(face_cell, ""),
                    bounding_volume: None,
                    root_property: RootProperty::default(),
                }),
                refine: None,
                root_property: grid_root_property(face_cell, heights),
            };
            children.push(child);
        }

        tiles3d::Tileset {
            asset: Asset::default(),
            extensions_required: self.tileset_extensions_required.clone(),
            extensions_used: self.built_extensions_used(),
            root_property: grid_tileset_root_property(),
            geometric_error: self.geometric_error_for_level(0) * 128.0,
            root: Tile {
                bounding_volume: self.root_tileset(heights).root.bounding_volume,
                geometric_error: self.geometric_error_for_level(0) * 128.0,
                children,
                content: None,
                refine: None,
                root_property: RootProperty::default(),
            },
        }
    }

    pub fn synthesize_tileset(
        &self,
        face: u8,
        level: i32,
        col: i32,
        row: i32,
        heights: &CellHeights,
    ) -> tiles3d::Tileset {
        let cell_id = cell_id_from_face_level_col_row(face, level, col, row);
        let token = cell_id.to_token();
        let (min, max) = heights.get(cell_id);
        let bounding_volume = s2_rect_to_region(&s2_token_to_s2_rect(&token), min, max);
        let content_token = cell_id
            .parent(self.source_s2_content_package_level as u64)
            .to_token();
        let content_union = self.coverage_cell_union();

        let mut children = vec![];
        let mut content = None;

        if level < self.source_s2_content_min_level {
            if self.base_globe_terrain_uri.is_some() && self.source_s2_content_extension == "glb" {
                content = Some(tiles3d::Content {
                    uri: format!("../../../../bgc/{face}/{level}/{col}/{row}.glb",),
                    bounding_volume: None,
                    root_property: RootProperty::default(),
                });
            }
        } else if level <= self.source_s2_content_max_level {
            content = Some(tiles3d::Content {
                uri: format!(
                    "../../../../c/{content_token}/{face}/{level}/{col}/{row}.{}",
                    self.source_s2_content_extension
                ),
                bounding_volume: None,
                root_property: RootProperty::default(),
            });
        }

        if level < self.deepest_tree_level() {
            for child_id in cell_id.children() {
                // Skip it if there's no content coverage
                if !content_union.intersects_cellid(&child_id) {
                    continue;
                }
                let child_token = child_id.to_token();
                let child_level = child_id.level() as i32;
                let (min, max) = heights.get(child_id);
                let child = tiles3d::Tile {
                    bounding_volume: s2_rect_to_region(
                        &s2_token_to_s2_rect(&child_token),
                        min,
                        max,
                    ),
                    children: vec![],
                    content: Some(Content {
                        bounding_volume: None,
                        uri: self.tile_uri(child_id, "../../../../"),
                        root_property: RootProperty::default(),
                    }),
                    geometric_error: self.geometric_error_for_level(child_level),
                    refine: None,
                    root_property: grid_root_property(child_id, heights),
                };
                children.push(child);
            }
        }

        let root = tiles3d::Tile {
            bounding_volume,
            children,
            content,
            geometric_error: self.geometric_error_for_level(level),
            refine: None,
            root_property: grid_root_property(cell_id, heights),
        };

        tiles3d::Tileset {
            asset: tiles3d::Asset::default(),
            extensions_required: self.tileset_extensions_required.clone(),
            extensions_used: self.built_extensions_used(),
            root_property: grid_tileset_root_property(),
            geometric_error: root.geometric_error,
            root,
        }
    }

    /// What Porter serves for a package that isn't there: a leaf tile for its
    /// cell, so clients refine its parent to the cell's siblings that are.
    /// Clients refining by replacement wait for every child of a tile to load
    /// before drawing any of them, and a child that fails never loads.
    /// Terrain draws the base globe's tile for the cell, when
    /// `base_globe_has_tile`; other layers draw nothing there.
    pub fn stand_in_package_tileset(
        &self,
        cell: s2::cellid::CellID,
        heights: &CellHeights,
        base_globe_has_tile: bool,
    ) -> tiles3d::Tileset {
        let (face, level, col, row) = face_level_col_row_from_cell_id(cell);
        let (min, max) = heights.get(cell);
        let content = (base_globe_has_tile
            && self.base_globe_terrain_uri.is_some()
            && self.source_s2_content_extension == "glb")
            .then(|| tiles3d::Content {
                uri: format!("../../bgc/{face}/{level}/{col}/{row}.glb"),
                bounding_volume: None,
                root_property: RootProperty::default(),
            });
        tiles3d::Tileset {
            asset: tiles3d::Asset::default(),
            extensions_required: self.tileset_extensions_required.clone(),
            extensions_used: self.built_extensions_used(),
            root_property: grid_tileset_root_property(),
            geometric_error: 0.0,
            root: tiles3d::Tile {
                bounding_volume: s2_rect_to_region(
                    &s2_token_to_s2_rect(&cell.to_token()),
                    min,
                    max,
                ),
                children: vec![],
                content,
                geometric_error: 0.0,
                refine: None,
                root_property: grid_root_property(cell, heights),
            },
        }
    }

    /// The layer's extensions, and `MAXAR_grid` on the tiles Porter builds
    fn built_extensions_used(&self) -> Vec<String> {
        let mut used = self.tileset_extensions_used.clone();
        if !used.iter().any(|name| name == "MAXAR_grid") {
            used.push("MAXAR_grid".to_string());
        }
        used
    }

    /// The zoom whose tiles are about as large as source tiles of S2 `level`:
    /// a level 12 cell is 2km across, as a zoom 14 tile is at the equator
    fn vector_tile_zoom_of_level(level: i32) -> u8 {
        (level + 2).clamp(0, crate::pmtiles::MAX_ZOOM as i32) as u8
    }

    /// The lowest zoom vector tiles can be built for from source tiles of S2
    /// `level`: each zoom below the source's has four times the source
    /// tiles under a tile, and six zooms below is every source tile of
    /// several packages. Only a sparse layer, like boundaries, has few enough
    /// of them that far out: a tile over too many is left out.
    fn lowest_vector_tile_zoom(level: i32) -> u8 {
        Self::vector_tile_zoom_of_level(level).saturating_sub(6)
    }

    /// The Web Mercator zooms vector tiles are built for, lowest and
    /// deepest, for layers whose content is GeoJSON. Unless the layer says
    /// otherwise, the deepest is the zoom whose tiles are as large as the
    /// source tiles (clients draw closer views from it), and the lowest two
    /// above, where a tile is cut from a few dozen source tiles.
    pub fn vector_tile_zooms(&self) -> Option<(u8, u8)> {
        if self.source_s2_content_extension != "geojson" {
            return None;
        }
        let max_zoom = self
            .vector_tile_max_zoom
            .unwrap_or_else(|| Self::vector_tile_zoom_of_level(self.source_s2_content_max_level));
        let min_zoom = self
            .vector_tile_min_zoom
            .unwrap_or_else(|| max_zoom.saturating_sub(2));
        Some((min_zoom, max_zoom))
    }

    /// Which of its features' properties are in its vector tiles
    pub fn vector_tile_property_filter(&self) -> crate::vector_source::PropertyFilter {
        self.vector_tile_properties
            .as_ref()
            .map(VectorTileProperties::filter)
            .unwrap_or_default()
    }

    /// The name of the layer in its vector tiles: the source layer's, like
    /// `Navmesh64mSrf`, or the layer's id
    pub fn vector_tile_layer_name(&self) -> String {
        match self.source_layer() {
            Some(layer) => layer.rsplit('/').next().unwrap_or(&layer).to_string(),
            None => self.id.clone(),
        }
    }

    /// The source layer the packages hold, as Group/Layer, from the archive's
    /// path under their `vectors/` folder: `…/vectors/Navmesh/Navmesh64mSrf.3tz`
    /// is `Navmesh/Navmesh64mSrf`. `None` for other layers, like terrain.
    pub fn source_layer(&self) -> Option<String> {
        let (_, path) = self
            .source_uri_content_template
            .split_once("{CONTENT_ROOT_TOKEN}")?;
        let (_, layer) = path.split_once("/vectors/")?;
        let layer = layer.strip_suffix(".3tz").unwrap_or(layer);
        (!layer.is_empty()).then(|| layer.to_string())
    }

    /// What the layer's content is, in the packages' terms: `VECTOR` for
    /// GeoJSON, `MESH` for glTF (terrain, and models combined from points)
    pub fn content_type(&self) -> &'static str {
        if self.source_s2_content_extension == "geojson" {
            "VECTOR"
        } else {
            "MESH"
        }
    }
}

/// `value` with `from` replaced by `to` in its strings
fn replace_strings(value: &serde_json::Value, from: &str, to: &str) -> serde_json::Value {
    match value {
        serde_json::Value::String(s) => serde_json::Value::String(s.replace(from, to)),
        serde_json::Value::Array(items) => {
            serde_json::Value::Array(items.iter().map(|v| replace_strings(v, from, to)).collect())
        }
        serde_json::Value::Object(map) => serde_json::Value::Object(
            map.iter()
                .map(|(k, v)| (k.clone(), replace_strings(v, from, to)))
                .collect(),
        ),
        other => other.clone(),
    }
}

/// Declares that a tileset's tiles name their S2 cells, as packages do
fn grid_tileset_root_property() -> RootProperty {
    RootProperty {
        extensions: Some(serde_json::json!({ "MAXAR_grid": { "type": "s2" } })),
        ..RootProperty::default()
    }
}

/// A built tile's S2 cell, as packages name theirs: the cell's bounds in its
/// face's ST coordinates, and the ground's heights there, without the margins
/// its region has
fn grid_root_property(cell: s2::cellid::CellID, heights: &CellHeights) -> RootProperty {
    let (face, level, col, row) = face_level_col_row_from_cell_id(cell);
    let size = 2f64.powi(level);
    let (min, max) = heights.ground(cell);
    RootProperty {
        extensions: Some(serde_json::json!({
            "MAXAR_grid": {
                "boundingBox": [
                    col as f64 / size,
                    row as f64 / size,
                    (col + 1) as f64 / size,
                    (row + 1) as f64 / size,
                    min,
                    max,
                ],
                "face": face,
                "index": [col, row],
                "level": level,
            }
        })),
        ..RootProperty::default()
    }
}

/// The properties of a layer's features that go into its vector tiles: only
/// those named in `include`, or all but those named in `exclude`.
/// `{ "exclude": ["UFI", "FUFI"] }` leaves out the identifiers that make every
/// feature its own, and most of a tile's bytes.
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct VectorTileProperties {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude: Option<Vec<String>>,
}

impl VectorTileProperties {
    pub fn filter(&self) -> crate::vector_source::PropertyFilter {
        use crate::vector_source::PropertyFilter;
        match (&self.include, &self.exclude) {
            (Some(include), _) => PropertyFilter::Only(include.iter().cloned().collect()),
            (None, Some(exclude)) => PropertyFilter::Except(exclude.iter().cloned().collect()),
            (None, None) => PropertyFilter::All,
        }
    }
}

/// A content transform, given by name alone or as an object with its options:
/// `"inline_owt_referenced_models"` or
/// `{ "name": "inline_owt_referenced_models", ... }`. Each transform owns its
/// options.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "ContentTransformRepr", into = "ContentTransformRepr")]
pub enum ContentTransform {
    InlineOwtReferencedModels(inline_owt_referenced_models::Options),
}

#[derive(Deserialize, Serialize)]
#[serde(untagged)]
enum ContentTransformRepr {
    Name(String),
    WithOptions {
        name: String,
        #[serde(flatten)]
        options: serde_json::Map<String, serde_json::Value>,
    },
}

impl TryFrom<ContentTransformRepr> for ContentTransform {
    type Error = String;

    fn try_from(repr: ContentTransformRepr) -> Result<Self, Self::Error> {
        let (name, options) = match repr {
            ContentTransformRepr::Name(name) => (name, serde_json::Map::new()),
            ContentTransformRepr::WithOptions { name, options } => (name, options),
        };
        let options = serde_json::Value::Object(options);
        match name.as_str() {
            inline_owt_referenced_models::NAME => serde_json::from_value(options)
                .map(Self::InlineOwtReferencedModels)
                .map_err(|e| format!("Invalid options for {name}: {e}")),
            _ => Err(format!("Unknown content transform {name}")),
        }
    }
}

impl From<ContentTransform> for ContentTransformRepr {
    fn from(transform: ContentTransform) -> Self {
        let (name, options) = match &transform {
            ContentTransform::InlineOwtReferencedModels(options) => (
                inline_owt_referenced_models::NAME,
                serde_json::to_value(options),
            ),
        };
        // Without options, keep the plain name, so existing layers hash the same
        match options {
            Ok(serde_json::Value::Object(options)) if !options.is_empty() => Self::WithOptions {
                name: name.to_string(),
                options,
            },
            _ => Self::Name(name.to_string()),
        }
    }
}

/// A raster of 8-bit class IDs, like land use and land cover, served over WMTS
/// as a PNG colored by class: `{ "content": "lulc/{FACE}/{LEVEL}/{COL}/{ROW}.png",
/// "colors": { "10": "#006400", "80": "#0064c8cc" } }`. Classes without a color
/// are transparent.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ClassRaster {
    pub content: String,
    pub colors: BTreeMap<u8, ClassColor>,
}

impl ClassRaster {
    pub fn palette(&self) -> terrarium::ClassColors {
        let mut palette = [[0; 4]; 256];
        for (&class, color) in &self.colors {
            palette[class as usize] = color.0;
        }
        palette
    }
}

/// RGBA, written `#rrggbb` or `#rrggbbaa`
#[derive(Clone, Copy, Debug, PartialEq, Deserialize, Serialize)]
#[serde(try_from = "String", into = "String")]
pub struct ClassColor(pub [u8; 4]);

impl TryFrom<String> for ClassColor {
    type Error = String;

    fn try_from(s: String) -> Result<Self, Self::Error> {
        let hex = s
            .strip_prefix('#')
            .filter(|hex| hex.len() == 6 || hex.len() == 8)
            .filter(|hex| hex.chars().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| format!("Color {s} is not #rrggbb or #rrggbbaa"))?;
        let mut rgba = [255; 4];
        for (i, channel) in rgba.iter_mut().take(hex.len() / 2).enumerate() {
            *channel = u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16)
                .map_err(|_| format!("Color {s} is not #rrggbb or #rrggbbaa"))?;
        }
        Ok(Self(rgba))
    }
}

impl From<ClassColor> for String {
    fn from(ClassColor([r, g, b, a]): ClassColor) -> Self {
        if a == 255 {
            format!("#{r:02x}{g:02x}{b:02x}")
        } else {
            format!("#{r:02x}{g:02x}{b:02x}{a:02x}")
        }
    }
}

impl LayerDefinition {
    /// Checks that need more than one field, or that would otherwise fail
    /// (or panic) at request time
    pub fn validate(&self) -> Result<(), String> {
        let (package, min, max) = (
            self.source_s2_content_package_level,
            self.source_s2_content_min_level,
            self.source_s2_content_max_level,
        );
        if !(0 <= package && package <= min && min <= max && max <= 30) {
            return Err(format!(
                "Content levels must satisfy 0 <= package {package} <= min {min} <= max {max} <= 30"
            ));
        }
        if !matches!(self.source_s2_content_extension.as_str(), "glb" | "geojson") {
            return Err(format!(
                "sourceS2ContentExtension {:?} must be glb or geojson",
                self.source_s2_content_extension
            ));
        }
        // Only file: and s3: sources can be read
        let sources = [
            (
                "sourceUriContentTemplate",
                Some(self.resolve_content_uri_template("0")),
            ),
            ("baseGlobeTerrainUri", self.base_globe_terrain_uri.clone()),
        ];
        for (field, uri) in sources
            .iter()
            .filter_map(|(f, u)| u.as_ref().map(|u| (f, u)))
        {
            let scheme = iri_string::types::UriAbsoluteStr::new(uri)
                .map_err(|e| format!("{field} {uri:?} is not an absolute URI: {e}"))?
                .scheme_str()
                .to_string();
            if !matches!(scheme.as_str(), "file" | "s3") {
                return Err(format!("{field} {uri:?} must be a file: or s3: URI"));
            }
        }
        if let Some(options) = self.inline_owt_referenced_models() {
            options.validate(self.source_s2_content_max_level)?;
        }
        if let Some(level) = self.model_bundle_level {
            if self.source_s2_content_extension != "geojson" {
                return Err("modelBundleLevel is for GeoJSON layers".to_string());
            }
            if !(self.source_s2_content_max_level..=30).contains(&level) {
                return Err(format!(
                    "modelBundleLevel {level} must be between the content level {} and 30",
                    self.source_s2_content_max_level
                ));
            }
        }
        if let Some(properties) = &self.vector_tile_properties {
            if self.source_s2_content_extension != "geojson" {
                return Err("vectorTileProperties is for GeoJSON layers".into());
            }
            if properties.include.is_some() && properties.exclude.is_some() {
                return Err(
                    "vectorTileProperties takes include or exclude, not both: name the \
                     properties to keep, or those to leave out"
                        .into(),
                );
            }
        }
        if self.vector_tile_min_zoom.is_some() || self.vector_tile_max_zoom.is_some() {
            let Some((min_zoom, max_zoom)) = self.vector_tile_zooms() else {
                return Err(
                    "vectorTileMinZoom and vectorTileMaxZoom are for GeoJSON layers".into(),
                );
            };
            let lowest = Self::lowest_vector_tile_zoom(max);
            if !(lowest <= min_zoom && min_zoom <= max_zoom && max_zoom <= crate::pmtiles::MAX_ZOOM)
            {
                return Err(format!(
                    "Vector tile zooms must satisfy {lowest} <= min {min_zoom} <= max {max_zoom} \
                     <= {}: a tile below zoom {lowest} would be over dozens of packages of level \
                     {max} source tiles",
                    crate::pmtiles::MAX_ZOOM
                ));
            }
        }
        for (field, margin) in [
            ("heightsBelow", self.heights_below),
            ("heightsAbove", self.heights_above),
        ] {
            if let Some(margin) = margin
                && !(margin.is_finite() && margin >= 0.0)
            {
                return Err(format!("{field} {margin} must be 0 or more meters"));
            }
        }
        for name in self.class_rasters.keys() {
            let url_safe = |c: char| c.is_ascii_alphanumeric() || c == '_' || c == '-';
            if name.is_empty() || !name.chars().all(url_safe) {
                return Err(format!(
                    "Class raster name {name:?} must be letters, digits, _ or -"
                ));
            }
        }
        Ok(())
    }

    // find_map is for when there is more than one transform
    #[allow(clippy::unnecessary_find_map)]
    pub fn inline_owt_referenced_models(&self) -> Option<&inline_owt_referenced_models::Options> {
        self.content_transforms
            .iter()
            .find_map(|transform| match transform {
                ContentTransform::InlineOwtReferencedModels(options) => Some(options),
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_transforms_accept_names_and_options() {
        let parse = |json: &str| serde_json::from_str::<Vec<ContentTransform>>(json);

        let by_name = parse(r#"["inline_owt_referenced_models"]"#).unwrap();
        let with_options = parse(r#"[{"name": "inline_owt_referenced_models"}]"#).unwrap();
        assert_eq!(by_name, with_options);
        assert_eq!(
            by_name,
            vec![ContentTransform::InlineOwtReferencedModels(
                inline_owt_referenced_models::Options::default()
            )]
        );

        // Serializes back to the plain name, which keeps layer hashes stable
        assert_eq!(
            serde_json::to_string(&with_options).unwrap(),
            r#"["inline_owt_referenced_models"]"#
        );

        assert!(parse(r#"["no_such_transform"]"#).is_err());
        assert!(parse(r#"[{"name": "inline_owt_referenced_models", "typo": 1}]"#).is_err());
    }

    #[test]
    fn class_raster_colors_parse_and_round_trip() {
        let parse = |json: &str| serde_json::from_str::<ClassRaster>(json);

        let raster =
            parse(r##"{"content": "lulc.png", "colors": {"10": "#006400", "80": "#0064C8cc"}}"##)
                .unwrap();
        let palette = raster.palette();
        assert_eq!(palette[10], [0, 100, 0, 255]);
        assert_eq!(palette[80], [0, 100, 200, 204]);
        assert_eq!(palette[0], [0, 0, 0, 0]);
        assert_eq!(
            serde_json::to_string(&raster).unwrap(),
            r##"{"content":"lulc.png","colors":{"10":"#006400","80":"#0064c8cc"}}"##
        );

        assert!(parse(r##"{"content": "x", "colors": {"256": "#000000"}}"##).is_err());
        assert!(parse(r##"{"content": "x", "colors": {"1": "000000"}}"##).is_err());
        assert!(parse(r##"{"content": "x", "colors": {"1": "#00000"}}"##).is_err());
        assert!(parse(r##"{"content": "x", "colors": {"1": "#gg0000"}}"##).is_err());
        assert!(parse(r##"{"content": "x", "colors": {"1": "#+f0000"}}"##).is_err());
        assert!(parse(r##"{"content": "x", "colors": {}, "typo": 1}"##).is_err());
    }

    #[test]
    fn validate_checks_levels_extension_and_sources() {
        let layer = |edit: &dyn Fn(&mut serde_json::Value)| {
            let mut json = serde_json::json!({
                "sourceUriContentTemplate": "s3://bucket/{CONTENT_ROOT_TOKEN}/terrain.3tz",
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
                "assetId": 1,
            });
            edit(&mut json);
            serde_json::from_value::<LayerDefinition>(json)
                .unwrap()
                .validate()
        };
        let set = |key: &'static str, value: serde_json::Value| {
            move |json: &mut serde_json::Value| json[key] = value.clone()
        };

        assert!(layer(&|_| {}).is_ok());
        assert!(layer(&set("baseGlobeTerrainUri", "file:///data/globe.3tz".into())).is_ok());
        assert!(
            layer(&set(
                "sourceUriContentTemplate",
                "s3://bucket/one.3tz".into()
            ))
            .is_ok()
        );

        assert!(layer(&set("sourceS2ContentMinLevel", 6.into())).is_err());
        assert!(layer(&set("sourceS2ContentMaxLevel", 6.into())).is_err());
        assert!(layer(&set("sourceS2ContentMaxLevel", 31.into())).is_err());
        assert!(layer(&set("sourceS2ContentExtension", "gltf".into())).is_err());
        assert!(
            layer(&set(
                "sourceUriContentTemplate",
                "https://host/x.3tz".into()
            ))
            .is_err()
        );
        assert!(layer(&set("sourceUriContentTemplate", "/data/x.3tz".into())).is_err());
        assert!(layer(&set("baseGlobeTerrainUri", "http://host/globe.3tz".into())).is_err());
        assert!(layer(&set("heightsAbove", 50.5.into())).is_ok());
        assert!(layer(&set("heightsBelow", 0.into())).is_ok());
        assert!(layer(&set("heightsBelow", (-1).into())).is_err());
        assert!(layer(&set("heightsAbove", (-0.5).into())).is_err());
        // Model bundles: GeoJSON layers, at or below their content level
        let bundles = |level: i32, extension: &'static str| {
            layer(&move |json: &mut serde_json::Value| {
                json["sourceS2ContentExtension"] = extension.into();
                json["modelBundleLevel"] = level.into();
            })
        };
        assert!(bundles(14, "geojson").is_ok());
        assert!(bundles(12, "geojson").is_ok());
        assert!(bundles(11, "geojson").is_err());
        assert!(bundles(31, "geojson").is_err());
        assert!(bundles(14, "glb").is_err());
    }

    #[test]
    fn class_rasters_have_their_own_hash() {
        let mut layer: LayerDefinition = serde_json::from_value(serde_json::json!({
            "sourceUriContentTemplate": "s3://bucket/{CONTENT_ROOT_TOKEN}/terrain.3tz",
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
            "assetId": 1,
        }))
        .unwrap();
        let tiles_hash = layer.hash();
        assert_eq!(layer.class_raster_hash("lulc"), None);

        let raster = |color: &str| ClassRaster {
            content: "lulc/{FACE}/{LEVEL}/{COL}/{ROW}.png".to_string(),
            colors: BTreeMap::from([(10, ClassColor::try_from(color.to_string()).unwrap())]),
        };
        layer
            .class_rasters
            .insert("lulc".to_string(), raster("#006400"));
        let lulc_hash = layer.class_raster_hash("lulc").unwrap();
        assert_eq!(layer.hash(), tiles_hash);

        layer
            .class_rasters
            .insert("lulc".to_string(), raster("#00ff00"));
        assert_ne!(layer.class_raster_hash("lulc").unwrap(), lulc_hash);
        assert_eq!(layer.hash(), tiles_hash);

        layer.version = 1;
        assert_ne!(layer.hash(), tiles_hash);
        assert_ne!(layer.class_raster_hash("lulc").unwrap(), lulc_hash);

        layer
            .class_rasters
            .insert("lulc/x".to_string(), raster("#00ff00"));
        assert!(layer.validate().is_err());
    }

    fn tree_layer(transforms: serde_json::Value) -> LayerDefinition {
        let mut layer: LayerDefinition = serde_json::from_value(serde_json::json!({
            "sourceUriContentTemplate": "s3://bucket/product_package_{CONTENT_ROOT_TOKEN}/vectors.3tz",
            "sourceS2ContentPackageLevel": 7,
            "sourceS2ContentMinLevel": 12,
            "sourceS2ContentMaxLevel": 12,
            "sourceS2ContentExtension": "geojson",
            "sourceS2ContentCoverageTokens": ["3"],
            "rootGeometricError": 4096,
            "tilesetRootProperty": {},
            "tilesetExtensionsUsed": [],
            "tilesetExtensionsRequired": [],
            "version": 0,
            "assetId": 1,
            "contentTransforms": transforms,
        }))
        .unwrap();
        layer.id = "layer".to_string();
        layer
    }

    fn child_uris(tileset: &tiles3d::Tileset) -> Vec<String> {
        tileset
            .root
            .children
            .iter()
            .map(|child| child.content.as_ref().unwrap().uri.clone())
            .collect()
    }

    #[test]
    fn package_tiles_are_linked_from_the_level_above() {
        let layer = tree_layer(serde_json::json!([]));
        assert!(layer.serves_package_tiles());
        assert!(layer.builds_tile(6));
        assert!(!layer.builds_tile(7));

        // L6 1/53/51 holds package 34694 (1/7/106/102) and its siblings
        let l6 = layer.synthesize_tileset(1, 6, 53, 51, &CellHeights::default());
        assert_eq!(
            child_uris(&l6),
            [
                "../../../../c/34684/tileset.json",
                "../../../../c/3468c/tileset.json",
                "../../../../c/34694/tileset.json",
                "../../../../c/3469c/tileset.json",
            ]
        );
        assert!(l6.root.content.is_none());

        let l5 = layer.synthesize_tileset(1, 5, 26, 25, &CellHeights::default());
        assert!(child_uris(&l5).contains(&"../../../../t/1/6/53/51.json".to_string()));
        assert_eq!(
            child_uris(&layer.synthesize_s2_root(&CellHeights::default()))[0],
            "t/1/0/0/0.json"
        );
    }

    #[test]
    fn missing_packages_stand_in_as_leaves() {
        let package = s2::cellid::CellID::from_token("34694");
        let vectors = tree_layer(serde_json::json!([]));
        let stand_in = vectors.stand_in_package_tileset(package, &CellHeights::default(), true);
        assert!(stand_in.root.children.is_empty());
        assert_eq!(stand_in.root.geometric_error, 0.0);
        // Vector layers have no base globe content
        assert!(stand_in.root.content.is_none());
        assert_eq!(
            stand_in
                .root
                .root_property
                .extensions
                .as_ref()
                .unwrap()
                .pointer("/MAXAR_grid/index"),
            Some(&serde_json::json!([106, 102]))
        );

        let mut terrain = tree_layer(serde_json::json!([]));
        terrain.source_s2_content_extension = "glb".to_string();
        terrain.base_globe_terrain_uri = Some("s3://bucket/globe.3tz".to_string());
        let stand_in = terrain.stand_in_package_tileset(package, &CellHeights::default(), true);
        assert_eq!(
            stand_in.root.content.unwrap().uri,
            "../../bgc/1/7/106/102.glb"
        );
        // Unless the base globe has no tile for the cell
        let stand_in = terrain.stand_in_package_tileset(package, &CellHeights::default(), false);
        assert!(stand_in.root.content.is_none());
    }

    #[test]
    fn transformed_layers_build_tiles_to_the_content_level() {
        let layer = tree_layer(serde_json::json!(["inline_owt_referenced_models"]));
        assert!(!layer.serves_package_tiles());
        assert!(layer.builds_tile(12));
        assert!(!layer.builds_tile(13));

        let l6 = layer.synthesize_tileset(1, 6, 53, 51, &CellHeights::default());
        assert!(child_uris(&l6).contains(&"../../../../t/1/7/106/102.json".to_string()));
        let l11 = layer.synthesize_tileset(1, 11, 1696, 1632, &CellHeights::default());
        assert!(child_uris(&l11).contains(&"../../../../t/1/12/3392/3264.json".to_string()));
        assert!(
            layer
                .synthesize_tileset(1, 12, 3392, 3264, &CellHeights::default())
                .root
                .children
                .is_empty()
        );

        // A transform's tileLevel builds tiles below the content level
        let sub_tiled = tree_layer(serde_json::json!([
            { "name": "inline_owt_referenced_models", "tileLevel": 14 }
        ]));
        assert!(sub_tiled.builds_tile(14));
        assert!(!sub_tiled.builds_tile(15));
    }

    #[test]
    fn package_tokens_must_name_a_package_cell() {
        let layer = tree_layer(serde_json::json!([]));
        assert_eq!(
            layer.package_tileset_uri("34694").as_deref(),
            Some("s3://bucket/product_package_34694/vectors.3tz/tileset.json")
        );
        // A parent, a child, not canonical, not a token
        for token in ["3469", "346944", "34694000", "34694/../x", "x", ""] {
            assert_eq!(layer.package_tileset_uri(token), None, "{token}");
        }
    }

    #[test]
    fn package_prefetches_follow_the_tree() {
        let layer = tree_layer(serde_json::json!([]));
        assert_eq!(layer.packages_to_prefetch(1, 6, 53, 51).len(), 4);
        assert!(layer.packages_to_prefetch(1, 5, 26, 25).is_empty());

        let transformed = tree_layer(serde_json::json!(["inline_owt_referenced_models"]));
        assert_eq!(
            transformed.packages_to_prefetch(1, 8, 212, 204),
            ["s3://bucket/product_package_34694/vectors.3tz"]
        );
        assert!(transformed.packages_to_prefetch(1, 6, 53, 51).is_empty());
    }

    fn heights_of(tile: &tiles3d::Tile) -> (f64, f64) {
        match tile.bounding_volume.shape {
            tiles3d::BoundingVolumeShape::Region(r) => (r[4], r[5]),
            _ => panic!("not a region"),
        }
    }

    fn grid_of(tile: &tiles3d::Tile) -> serde_json::Value {
        tile.root_property.extensions.as_ref().unwrap()["MAXAR_grid"].clone()
    }

    #[test]
    fn built_tiles_take_their_cells_heights() {
        use s2::cellid::CellID;
        let layer = tree_layer(serde_json::json!([]));
        let l6 = CellID::from_token("3469");
        let package = CellID::from_token("34694");
        assert_eq!(layer.cells_for_heights(1, 6, 53, 51).len(), 5);
        assert_eq!(layer.cells_for_heights(1, 6, 53, 51)[0], l6);

        let heights = CellHeights::new(
            std::collections::HashMap::from([(l6, (-1084.0, 3886.0)), (package, (-58.0, 1392.0))]),
            100.0,
            1000.0,
        );
        let tileset = layer.synthesize_tileset(1, 6, 53, 51, &heights);
        assert_eq!(heights_of(&tileset.root), heights.get(l6));
        let package_tile = tileset
            .root
            .children
            .iter()
            .find(|c| c.content.as_ref().unwrap().uri.contains("/c/34694/"))
            .unwrap();
        assert_eq!(heights_of(package_tile), heights.get(package));
        // Cells without heights get the full range
        let sibling = tileset
            .root
            .children
            .iter()
            .find(|c| c.content.as_ref().unwrap().uri.contains("/c/3469c/"))
            .unwrap();
        assert_eq!(heights_of(sibling), (MIN_ELEV, MAX_ELEV));

        // The top tiles take their faces' heights
        let face = CellID::from_face(1);
        let heights = CellHeights::new(
            std::collections::HashMap::from([(face, (-7751.0, 5863.0))]),
            100.0,
            1000.0,
        );
        assert_eq!(layer.face_cells(), [face]);
        let top = layer.synthesize_s2_root(&heights);
        assert_eq!(heights_of(&top.root), heights.get(face));
        assert_eq!(heights_of(&top.root.children[0]), heights.get(face));
    }

    #[test]
    fn built_tiles_name_their_cells_with_the_grounds_heights() {
        use s2::cellid::CellID;
        let layer = tree_layer(serde_json::json!([]));
        let package = CellID::from_token("34694");
        let heights = CellHeights::new(
            std::collections::HashMap::from([(package, (-58.0, 1392.0))]),
            500.0,
            1000.0,
        );
        let tileset = layer.synthesize_tileset(1, 6, 53, 51, &heights);
        assert!(tileset.extensions_used.contains(&"MAXAR_grid".to_string()));
        assert_eq!(
            tileset.root_property.extensions.unwrap()["MAXAR_grid"],
            serde_json::json!({ "type": "s2" })
        );

        // As the package names its own: the cell's ST bounds and the ground's
        // heights, while the region keeps the margins
        let package_tile = tileset
            .root
            .children
            .iter()
            .find(|c| c.content.as_ref().unwrap().uri.contains("/c/34694/"))
            .unwrap();
        assert_eq!(
            grid_of(package_tile),
            serde_json::json!({
                "boundingBox": [0.828125, 0.796875, 0.8359375, 0.8046875, -58.0, 1392.0],
                "face": 1, "index": [106, 102], "level": 7
            })
        );
        assert_eq!(heights_of(package_tile), heights.get(package));
        assert_eq!(
            grid_of(&tileset.root),
            serde_json::json!({
                "boundingBox": [0.828125, 0.796875, 0.84375, 0.8125, MIN_ELEV, MAX_ELEV],
                "face": 1, "index": [53, 51], "level": 6
            })
        );

        let top = layer.synthesize_s2_root(&heights);
        assert!(top.root.root_property.extensions.is_none());
        assert_eq!(grid_of(&top.root.children[0])["level"], 0);
    }

    #[test]
    fn source_layers_and_content_types_come_from_the_config() {
        let mut layer = tree_layer(serde_json::json!([]));
        assert_eq!(layer.source_layer(), None);
        assert_eq!(layer.content_type(), "VECTOR");

        layer.source_uri_content_template = "s3://bucket/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/vectors/Navmesh/Navmesh64mSrf.3tz".to_string();
        assert_eq!(
            layer.source_layer().as_deref(),
            Some("Navmesh/Navmesh64mSrf")
        );

        layer.source_uri_content_template =
            "s3://bucket/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/terrain.3tz"
                .to_string();
        layer.source_s2_content_extension = "glb".to_string();
        assert_eq!(layer.source_layer(), None);
        assert_eq!(layer.content_type(), "MESH");
    }

    #[test]
    fn vector_tile_zooms_follow_the_content_level() {
        let mut layer = tree_layer(serde_json::json!([]));
        // Level 12 source tiles are about zoom 14 tiles
        assert_eq!(layer.vector_tile_zooms(), Some((12, 14)));
        assert_eq!(layer.vector_tile_layer_name(), "layer");
        let hash = layer.hash();
        layer.source_s2_content_max_level = 13;
        assert_eq!(layer.vector_tile_zooms(), Some((13, 15)));
        // No deeper than an archive can hold
        layer.source_s2_content_max_level = 16;
        assert_eq!(layer.vector_tile_zooms(), Some((13, 15)));
        layer.source_s2_content_max_level = 12;
        assert_eq!(layer.hash(), hash);

        // As the layer says, each on its own
        layer.vector_tile_min_zoom = Some(8);
        assert_eq!(layer.vector_tile_zooms(), Some((8, 14)));
        assert_eq!(layer.validate(), Ok(()));
        assert_ne!(layer.hash(), hash);
        layer.vector_tile_min_zoom = None;
        layer.vector_tile_max_zoom = Some(15);
        assert_eq!(layer.vector_tile_zooms(), Some((13, 15)));
        assert_eq!(layer.validate(), Ok(()));

        for (min_zoom, max_zoom) in [
            (Some(7), None),
            (Some(15), None),
            (None, Some(16)),
            (Some(14), Some(13)),
        ] {
            layer.vector_tile_min_zoom = min_zoom;
            layer.vector_tile_max_zoom = max_zoom;
            let error = layer.validate().unwrap_err();
            assert!(error.contains("Vector tile zooms"), "{error}");
        }

        // Properties are named to keep, or to leave out
        let properties = |json: serde_json::Value| {
            let mut layer = layer.clone();
            layer.vector_tile_min_zoom = None;
            layer.vector_tile_max_zoom = None;
            layer.vector_tile_properties = Some(serde_json::from_value(json).unwrap());
            layer
        };
        let all = properties(serde_json::json!({}));
        assert!(all.vector_tile_property_filter().keeps("UFI"));
        assert_eq!(all.validate(), Ok(()));
        let without = properties(serde_json::json!({ "exclude": ["UFI", "FUFI"] }));
        let filter = without.vector_tile_property_filter();
        assert!(!filter.keeps("UFI") && !filter.keeps("FUFI") && filter.keeps("HGT"));
        assert_eq!(without.validate(), Ok(()));
        let only = properties(serde_json::json!({ "include": ["HGT"] }));
        let filter = only.vector_tile_property_filter();
        assert!(filter.keeps("HGT") && !filter.keeps("UFI"));
        assert_eq!(only.validate(), Ok(()));
        // No properties at all is a choice too
        let none = properties(serde_json::json!({ "include": [] }));
        assert!(!none.vector_tile_property_filter().keeps("HGT"));
        // It changes the tiles, and so the hash
        assert_ne!(without.hash(), all.hash());
        assert_ne!(without.hash(), only.hash());
        let both = properties(serde_json::json!({ "include": ["HGT"], "exclude": ["UFI"] }));
        assert!(both.validate().unwrap_err().contains("not both"));
        assert!(
            serde_json::from_value::<VectorTileProperties>(serde_json::json!({ "only": [] }))
                .is_err()
        );
        let mut terrain = without.clone();
        terrain.source_s2_content_extension = "glb".to_string();
        assert!(terrain.validate().unwrap_err().contains("GeoJSON layers"));

        // The name of the layer in the tiles is the source layer's
        layer.source_uri_content_template = "s3://bucket/product_package_{CONTENT_ROOT_TOKEN}/vricon_ste_refined/vectors/Navmesh/Navmesh64mSrf.3tz".to_string();
        assert_eq!(layer.vector_tile_layer_name(), "Navmesh64mSrf");

        // Only GeoJSON is cut into vector tiles
        layer.source_s2_content_extension = "glb".to_string();
        assert_eq!(layer.vector_tile_zooms(), None);
        assert!(layer.validate().unwrap_err().contains("GeoJSON layers"));
        layer.vector_tile_min_zoom = None;
        layer.vector_tile_max_zoom = None;
        assert_eq!(layer.validate(), Ok(()));
    }

    #[test]
    fn root_tilesets_carry_the_layers_metadata_and_schema() {
        let mut layer = tree_layer(serde_json::json!([]));
        // Plain configs' empty metadata and schema: none in the tileset, and
        // the config serializes (and so hashes) as it did
        layer.tileset_metadata = Some(serde_json::json!({}));
        layer.tileset_schema = Some(serde_json::json!({}));
        let json = serde_json::to_string(&layer).unwrap();
        assert!(json.contains(r#""tilesetMetadata":{},"tilesetSchema":{}"#));
        assert!(!json.contains("propertiesSchema"));
        let plain = layer.root_tileset(&CellHeights::default());
        assert!(plain.root_property.other.is_empty());
        // Its tiles name their cells
        assert!(plain.extensions_used.contains(&"MAXAR_grid".to_string()));
        assert_eq!(
            plain.root_property.extensions.unwrap()["MAXAR_grid"],
            serde_json::json!({ "type": "s2" })
        );

        layer.tileset_metadata = Some(serde_json::json!({
            "class": "tileset",
            "properties": { "content_type": "VECTOR" },
            "extensions": {
                "MAXAR_content_geojson": { "propertiesSchemaUri": "{PROPERTIES_SCHEMA_URI}" }
            }
        }));
        layer.tileset_schema = Some(serde_json::json!({ "id": "refined_ste_8_0", "classes": {} }));
        let tileset = layer.root_tileset(&CellHeights::default());
        let other = &tileset.root_property.other;
        assert_eq!(
            other["metadata"]["extensions"]["MAXAR_content_geojson"]["propertiesSchemaUri"],
            serde_json::json!(format!("layer/{}/properties.schema.json", layer.hash()))
        );
        assert_eq!(other["metadata"]["properties"]["content_type"], "VECTOR");
        assert_eq!(other["schema"]["id"], "refined_ste_8_0");
    }
}
