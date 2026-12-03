//! Heights for the tiles Porter builds above a layer's packages, from a base
//! globe's tiles: each cell's height range is that of the base globe's tile for
//! it, or for its deepest ancestor the base globe has, widened by the layer's
//! margins.

use crate::layer_definition::{MAX_ELEV, MIN_ELEV};
use crate::s2_utils::{cell_id_from_face_level_col_row, is_valid_cell};
use crate::tiles3d;
use anyhow::Result;
use iri_string::types::{UriAbsoluteStr, UriReferenceStr};
use resource_io::ResourceLoader;
use s2::cellid::CellID;
use serde::Deserialize;
use std::collections::HashMap;
use std::sync::Arc;

/// Below the base globe's lowest height in a cell: room for features below
/// the ground (cuttings, underpasses, quarries) and for the base globe being
/// smoother than the packages, by up to 250m in alpine valleys and lakes in
/// OWT data. Tiles are seen from above, so a generous margin below costs
/// little: it only matters to a camera below the tile.
pub const DEFAULT_HEIGHTS_BELOW: f64 = 500.0;
/// Above the base globe's highest height in a cell: room for the tallest
/// buildings (828m and growing)
pub const DEFAULT_HEIGHTS_ABOVE: f64 = 1000.0;
/// Above the highest the sea surface gets over the ellipsoid (the geoid peaks
/// at about 85m). In the ocean, base globes give the sea floor, but packages
/// hold the sea surface too: 3000m higher, for one cell off Taiwan.
const SEA_SURFACE_MAX: f64 = 100.0;
/// Below the base globe's sea floor, as a share of its depth: base globes' sea
/// floor is smoother than the packages', by up to 6% of the depth off Taiwan
/// (393m at 6.8km)
const SEA_FLOOR_DEPTH_SHARE: f64 = 0.1;
// Base globe tiles cached, a few dozen bytes each: about every tile of a
// global base globe down to L7, which is 131k
const MAX_CACHED_TILES: u64 = 300_000;

/// A base globe tile: its height range, and its external tileset if any
struct GridTile {
    min: f64,
    max: f64,
    external: Option<String>,
}

/// The tiles of one of the base globe's tileset files, by cell
type GridTiles = HashMap<CellID, GridTile>;

/// Height ranges read from base globes, shared across layers
#[derive(Clone)]
pub struct BaseGlobeHeights {
    loader: ResourceLoader,
    files: moka::future::Cache<String, Arc<GridTiles>>,
}

impl BaseGlobeHeights {
    pub fn new(loader: ResourceLoader) -> Self {
        let files = moka::future::Cache::builder()
            .weigher(|_: &String, tiles: &Arc<GridTiles>| tiles.len().max(1) as u32)
            .max_capacity(MAX_CACHED_TILES)
            .build();
        Self { loader, files }
    }

    /// The height range of the deepest tile of the base globe at
    /// `base_globe_uri` that holds `cell`, if any. Fails only if the base globe
    /// couldn't be read, so tiles aren't built (and cached) without heights
    /// they should have.
    pub async fn range(&self, base_globe_uri: &str, cell: CellID) -> Result<Option<(f64, f64)>> {
        let mut file = format!("{base_globe_uri}/tileset.json");
        let mut best = None;
        loop {
            let tiles = self.tiles(&file).await?;
            // The deepest of the cell's ancestors (or itself) in this file
            let found = (0..=cell.level())
                .rev()
                .map(|level| cell.parent(level))
                .find_map(|ancestor| tiles.get(&ancestor).map(|tile| (ancestor, tile)));
            let Some((found_cell, tile)) = found else {
                return Ok(best);
            };
            best = Some((tile.min, tile.max));
            match &tile.external {
                Some(external) if found_cell != cell => file = external.clone(),
                _ => return Ok(best),
            }
        }
    }

    async fn tiles(&self, uri: &str) -> Result<Arc<GridTiles>> {
        let loader = self.loader.clone();
        let owned_uri = uri.to_string();
        self.files
            .try_get_with(owned_uri.clone(), async move {
                read_grid_tiles(&loader, &owned_uri).await.map(Arc::new)
            })
            .await
            .map_err(|e| anyhow::anyhow!("{e:#}"))
    }
}

/// The tiles in a base globe tileset file that name their cell and have a
/// region. A file that isn't there has none; one that can't be read fails.
async fn read_grid_tiles(loader: &ResourceLoader, uri: &str) -> Result<GridTiles> {
    let parsed = UriAbsoluteStr::new(uri)?;
    let bytes = match loader.read_async(parsed).await {
        Ok(bytes) => bytes,
        Err(e) if e.is_not_found() => return Ok(GridTiles::new()),
        Err(e) => return Err(e.into()),
    };
    let tileset = match serde_json::from_slice::<tiles3d::Tileset>(&bytes) {
        Ok(tileset) => tileset,
        Err(e) => {
            tracing::warn!(
                "Base globe tileset {uri} is not a tileset, so it gives no heights: {e}"
            );
            return Ok(GridTiles::new());
        }
    };
    let mut tiles = GridTiles::new();
    collect_grid_tiles(&tileset.root, parsed, &mut tiles);
    Ok(tiles)
}

#[derive(Deserialize)]
struct MaxarGrid {
    face: i32,
    level: i32,
    index: [i32; 2],
}

fn collect_grid_tiles(tile: &tiles3d::Tile, base: &UriAbsoluteStr, tiles: &mut GridTiles) {
    let grid = tile
        .root_property
        .get_extension::<MaxarGrid>("MAXAR_grid")
        .and_then(|grid| {
            let face = u8::try_from(grid.face).ok()?;
            let [col, row] = grid.index;
            is_valid_cell(face, grid.level, col, row)
                .then(|| cell_id_from_face_level_col_row(face, grid.level, col, row))
        });
    if let (Some(cell), tiles3d::BoundingVolumeShape::Region(region)) =
        (grid, &tile.bounding_volume.shape)
    {
        let external = tile
            .content
            .as_ref()
            .filter(|content| content.uri.ends_with(".json"))
            .and_then(|content| UriReferenceStr::new(&content.uri).ok())
            .map(|uri| uri.resolve_against(base).to_string());
        tiles.insert(
            cell,
            GridTile {
                min: region[4],
                max: region[5],
                external,
            },
        );
    }
    for child in &tile.children {
        collect_grid_tiles(child, base, tiles);
    }
}

/// The heights a cell's data can have, from the base globe's range for it:
/// up to the sea surface at least, then widened by the margins, and below sea
/// level by a share of the depth
pub fn with_margins((min, max): (f64, f64), below: f64, above: f64) -> (f64, f64) {
    let depth = (-min).max(0.0);
    (
        min - below - depth * SEA_FLOOR_DEPTH_SHARE,
        max.max(SEA_SURFACE_MAX) + above,
    )
}

/// The base globe's heights for the cells of a tile Porter builds and its
/// children, and the layer's margins around them
#[derive(Debug, Default)]
pub struct CellHeights {
    ground: HashMap<CellID, (f64, f64)>,
    below: f64,
    above: f64,
}

impl CellHeights {
    pub fn new(ground: HashMap<CellID, (f64, f64)>, below: f64, above: f64) -> Self {
        Self {
            ground,
            below,
            above,
        }
    }

    /// The heights a cell's tile spans: its data's, margins included, or the
    /// full range for a cell without heights
    pub fn get(&self, cell: CellID) -> (f64, f64) {
        self.ground
            .get(&cell)
            .map(|&range| with_margins(range, self.below, self.above))
            .unwrap_or((MIN_ELEV, MAX_ELEV))
    }

    /// The base globe's own heights for a cell, without margins: the ground's
    /// range, as a terrain tile's `MAXAR_grid` gives it. A cell without heights
    /// gets its tile's.
    pub fn ground(&self, cell: CellID) -> (f64, f64) {
        self.ground
            .get(&cell)
            .copied()
            .unwrap_or_else(|| self.get(cell))
    }

    /// The range holding every one of `cells`
    pub fn union(&self, cells: impl IntoIterator<Item = CellID>) -> (f64, f64) {
        cells
            .into_iter()
            .map(|cell| self.get(cell))
            .reduce(|(low, high), (min, max)| (low.min(min), high.max(max)))
            .unwrap_or((MIN_ELEV, MAX_ELEV))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use resource_io::ResourceLoaderConfig;
    use serde_json::json;

    fn tile(level: i32, col: i32, row: i32, min: f64, max: f64) -> serde_json::Value {
        json!({
            "boundingVolume": { "region": [0.0, 0.0, 0.1, 0.1, min, max] },
            "geometricError": 1.0,
            "extensions": { "MAXAR_grid": { "face": 1, "level": level, "index": [col, row] } }
        })
    }

    fn tileset(root: serde_json::Value) -> serde_json::Value {
        json!({ "asset": { "version": "1.1" }, "geometricError": 1.0, "root": root })
    }

    #[tokio::test]
    async fn heights_come_from_the_deepest_base_globe_tile_holding_the_cell() {
        // A base globe like OWT's: face roots in tileset.json, L0-L4 in each
        // face's file, L4-L7 in each L4 tile's file
        let dir = std::env::temp_dir().join(format!("porter-heights-{}", std::process::id()));
        let write = |path: &str, json: serde_json::Value| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, json.to_string()).unwrap();
        };
        let mut face = tile(0, 0, 0, -7751.0, 5863.0);
        face["content"] = json!({ "uri": "1/0/0/0.json" });
        write(
            "tileset.json",
            tileset(json!({
                "boundingVolume": { "region": [0.0, 0.0, 0.1, 0.1, -100007.0, 8764.0] },
                "geometricError": 1.0,
                "children": [face]
            })),
        );
        let mut l4 = tile(4, 13, 12, -3000.0, 3900.0);
        l4["content"] = json!({ "uri": "../../../1/4/13/12.json" });
        let mut l3 = tile(3, 6, 6, -5000.0, 3950.0);
        l3["children"] = json!([l4]);
        let mut face_root = tile(0, 0, 0, -7751.0, 5863.0);
        face_root["children"] = json!([l3]);
        write("1/0/0/0.json", tileset(face_root));
        let mut l6 = tile(6, 53, 51, -1084.0, 3886.0);
        l6["children"] = json!([tile(7, 106, 102, -58.0, 1392.0)]);
        let mut l4_root = tile(4, 13, 12, -3000.0, 3900.0);
        l4_root["children"] = json!([l6]);
        write("1/4/13/12.json", tileset(l4_root));

        let heights =
            BaseGlobeHeights::new(ResourceLoader::new(ResourceLoaderConfig::default()).await);
        let base = format!("file://{}", dir.display());
        let range = |token: &str| {
            let heights = heights.clone();
            let base = base.clone();
            let cell = CellID::from_token(token);
            async move { heights.range(&base, cell).await.unwrap() }
        };

        let l7 = CellID::from_token("34694");
        assert_eq!(range("34694").await, Some((-58.0, 1392.0)));
        // Deeper than the base globe: its deepest ancestor
        assert_eq!(
            range(&l7.child_begin().to_token()).await,
            Some((-58.0, 1392.0))
        );
        assert_eq!(
            range(&l7.parent(6).to_token()).await,
            Some((-1084.0, 3886.0))
        );
        assert_eq!(
            range(&l7.parent(3).to_token()).await,
            Some((-5000.0, 3950.0))
        );
        // Missing in the base globe below L3: the L3 tile's range
        assert_eq!(
            range(&l7.parent(3).child_begin().to_token()).await,
            Some((-5000.0, 3950.0))
        );
        // Another face, with no tile at all
        assert_eq!(range("1").await, None);

        // A base globe that isn't there gives no heights; it doesn't fail
        let missing = heights
            .range("file:///nowhere/terrain.3tz", l7)
            .await
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(missing, None);
    }

    #[test]
    fn cells_without_heights_get_the_full_range() {
        let a = CellID::from_token("34694");
        let b = CellID::from_token("3469c");
        let heights = CellHeights::new(
            HashMap::from([(a, (110.0, 220.0)), (b, (150.0, 400.0))]),
            10.0,
            100.0,
        );
        assert_eq!(heights.get(a), (100.0, 320.0));
        assert_eq!(heights.ground(a), (110.0, 220.0));
        assert_eq!(heights.union([a, b]), (100.0, 500.0));
        let missing = CellID::from_token("3");
        assert_eq!(heights.get(missing), (MIN_ELEV, MAX_ELEV));
        assert_eq!(heights.ground(missing), (MIN_ELEV, MAX_ELEV));
        assert_eq!(heights.union([]), (MIN_ELEV, MAX_ELEV));
    }

    #[test]
    fn ranges_reach_the_sea_surface_then_take_the_margins() {
        // Land: the margins alone
        assert_eq!(with_margins((84.0, 1392.0), 100.0, 1000.0), (-16.0, 2392.0));
        // Open ocean: the base globe gives the sea floor, the data the surface,
        // and the data's sea floor goes deeper than the base globe's
        assert_eq!(
            with_margins((-6000.0, -3076.0), 50.0, 50.0),
            (-6650.0, 150.0)
        );
        assert_eq!(with_margins((-20.0, 30.0), 0.0, 0.0), (-22.0, 100.0));
    }
}
