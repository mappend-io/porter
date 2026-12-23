//! Vector tiles of GeoJSON layers, served as a PMTiles archive.
//!
//! A layer's features are in its packages, as GeoJSON tiles of S2 cells.
//! Porter cuts them into Web Mercator vector tiles as they're asked for, and
//! serves those as byte ranges of a PMTiles archive that isn't stored
//! anywhere (see `pmtiles`): the tiles, and the directories that list them,
//! are built when a client reads the range of the file they'd be in.
//!
//! Tiles are built a block at a time: the tiles a directory lists, up to 16
//! of them around each other, from the source tiles that reach under them,
//! which each package's tileset says. A client
//! reads a block's directory before any of its tiles, so the tiles are ready
//! by the time it asks for them, and a view's tiles are in a few blocks.

use crate::app_state::AppState;
use crate::layer_definition::LayerDefinition;
use crate::mvt;
use crate::pmtiles::{self, Segment};
use crate::tiles3d;
use crate::utils::{maxar_grid_cell, read_error_status};
use crate::vector_source::{Bbox, PropertyFilter, SourceCell, project};
use axum::http::StatusCode;
use bytes::Bytes;
use futures::StreamExt;
use iri_string::types::{UriAbsoluteStr, UriAbsoluteString, UriReferenceStr};
use metrics::counter;
use moka::future::Cache;
use s2::cellid::CellID;
use std::io::Write;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

/// Part of every archive's hash: bump it when tiles or the archive's layout
/// change, so clients don't read new tiles with old directories
const VERSION: u32 = 4;
/// How long what was built without a package that isn't there is kept: as
/// long as a 404, so a package added later is served soon
pub const MISSING_PACKAGE_TTL: Duration = Duration::from_secs(60);
/// The most tileset files a package's source tiles are looked for in: a
/// package of Porter's kind has seven
const MAX_PACKAGE_TILESETS: usize = 4096;
/// How far past its package's cell a feature is looked for, as a fraction of
/// the world's width: several hundred meters
const PACKAGE_MARGIN: f64 = 2e-5;
/// The most source tiles one tile is cut from. A tile from far out is over
/// thousands of a dense layer's, which would take seconds and gigabytes to
/// read, for a tile too large to send: it's left out instead.
const MAX_SOURCE_TILES: usize = 1024;
/// Source cells read at once for a block
const CELL_READ_CONCURRENCY: usize = 64;
/// How long a source tile asked for ahead isn't asked for ahead again
const PREFETCH_TTL: Duration = Duration::from_secs(60);
/// Blocks one range request may have built: clients ask for one directory or
/// one tile at a time, so more is a range read for some other reason
pub const MAX_BUILT_PER_REQUEST: usize = 4;

fn gzip_tile(tile: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(
        Vec::with_capacity(tile.len() / 3),
        flate2::Compression::new(6),
    );
    encoder.write_all(tile).expect("writing to a Vec");
    encoder.finish().expect("writing to a Vec")
}

/// What the compressor makes of a sample, in every archive's hash: tiles'
/// lengths are in directories that clients and CDNs keep, so a Porter built
/// with a compressor that packs tiles differently must serve them at other
/// URLs
static COMPRESSOR_FINGERPRINT: LazyLock<[u8; 8]> = LazyLock::new(|| {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let sample: Vec<u8> = (0..1 << 16)
        .map(|i: u32| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            // Runs and repeats, like tiles have, with some noise
            if i % 64 < 48 {
                (i / 64) as u8
            } else {
                (state >> 32) as u8 & 0x1f
            }
        })
        .collect();
    let hash = blake3::hash(&gzip_tile(&sample));
    hash.as_bytes()[..8].try_into().expect("8 bytes")
});

/// A layer's archive: where its parts are, and what it's called
pub struct Archive {
    pub layout: pmtiles::Layout,
    /// Changes whenever a byte of the archive could
    pub hash: String,
    /// The one layer in its tiles
    pub layer_name: String,
}

impl Archive {
    /// The archive of a layer, if it's a vector layer
    pub fn of(layer: &LayerDefinition) -> Option<Result<Archive, String>> {
        let (min_zoom, max_zoom) = layer.vector_tile_zooms()?;
        let layer_name = layer.vector_tile_layer_name();
        let filter = layer.vector_tile_property_filter();

        let mut fields = serde_json::Map::new();
        let properties = layer
            .properties_schema
            .as_ref()
            .and_then(|schema| schema.get("properties")?.as_array());
        for property in properties.into_iter().flatten() {
            let Some(id) = property.get("id").and_then(|id| id.as_str()) else {
                continue;
            };
            if !filter.keeps(id) {
                continue;
            }
            let field_type = match property.get("type").and_then(|t| t.as_str()) {
                Some("Integer" | "Float" | "Real" | "Double" | "Number") => "Number",
                Some("Boolean") => "Boolean",
                _ => "String",
            };
            fields.insert(id.to_string(), field_type.into());
        }
        let mut metadata = serde_json::json!({
            "name": layer.id,
            "format": "pbf",
            "type": "overlay",
            "vector_layers": [{
                "id": layer_name,
                "fields": fields,
                "minzoom": min_zoom,
                "maxzoom": max_zoom,
            }],
        });
        if let Some(description) = &layer.description {
            metadata["description"] = description.clone().into();
            metadata["vector_layers"][0]["description"] = description.clone().into();
        }

        let coverage =
            crate::s2_utils::s2_tokens_to_s2_rect(&layer.source_s2_content_coverage_tokens);
        let (mut west, mut east) = (coverage.lo().lng.deg(), coverage.hi().lng.deg());
        // Across the antimeridian: all the way round
        if coverage.is_empty() || west >= east {
            (west, east) = (-180.0, 180.0);
        }
        let limit = |lat: f64| lat.clamp(-85.051_128, 85.051_128);
        let (south, north) = match coverage.is_empty() {
            true => (limit(-90.0), limit(90.0)),
            false => (
                limit(coverage.lo().lat.deg()),
                limit(coverage.hi().lat.deg()),
            ),
        };

        let layout = pmtiles::Layout::new(&pmtiles::Description {
            min_zoom,
            max_zoom,
            bounds: [west.max(-180.0), south, east.min(180.0), north],
            metadata,
        });
        Some(layout.map(|layout| Archive {
            layout,
            hash: Self::hash_of(layer),
            layer_name,
        }))
    }

    /// The hash of a layer's archive: its zooms are in the layer's own
    fn hash_of(layer: &LayerDefinition) -> String {
        let mut hasher = blake3::Hasher::new();
        hasher.update(layer.hash().as_bytes());
        hasher.update(&VERSION.to_le_bytes());
        hasher.update(&*COMPRESSOR_FINGERPRINT);
        hasher.finalize().to_hex()[..16].to_string()
    }

    /// Where the archive is served, under the base URL
    pub fn path(&self, layer_id: &str) -> String {
        format!("pmtiles/{layer_id}/{}.pmtiles", self.hash)
    }

    /// Where a layer's archive is served, if it's a vector layer, without
    /// laying the archive out: for listing many layers
    pub fn path_of(layer: &LayerDefinition) -> Option<String> {
        layer.vector_tile_zooms()?;
        Some(format!(
            "pmtiles/{}/{}.pmtiles",
            layer.id,
            Self::hash_of(layer)
        ))
    }
}

/// The tiles of a block that have features, by tile ID, gzipped
pub struct Block {
    tiles: Vec<(u64, Bytes)>,
    /// Whether every package under it was there. One that isn't may be later.
    pub complete: bool,
}

impl Block {
    fn tile(&self, tile_id: u64) -> Option<&Bytes> {
        let index = self.tiles.binary_search_by_key(&tile_id, |(id, _)| *id);
        index.ok().map(|index| &self.tiles[index].1)
    }

    fn weight(&self) -> usize {
        std::mem::size_of::<Block>()
            + self
                .tiles
                .iter()
                .map(|(_, tile)| tile.len() + 48)
                .sum::<usize>()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct BlockKey {
    layer_id: String,
    hash: String,
    z: u8,
    block: u64,
}

/// Blocks built without some package are kept only briefly
struct BlockExpiry;

impl moka::Expiry<BlockKey, Arc<Block>> for BlockExpiry {
    fn expire_after_create(
        &self,
        _key: &BlockKey,
        block: &Arc<Block>,
        _created_at: std::time::Instant,
    ) -> Option<Duration> {
        (!block.complete).then_some(MISSING_PACKAGE_TTL)
    }
}

/// A source tile of a package: where its features are, as its tile in the
/// package's tileset bounds them, and where it is
struct SourceTile {
    bounds: Bbox,
    uri: String,
}

/// A package's source tiles, from its tileset
struct PackageIndex {
    tiles: Vec<SourceTile>,
}

/// Packages that aren't there are only remembered briefly
struct PackageExpiry;

impl moka::Expiry<String, Option<Arc<PackageIndex>>> for PackageExpiry {
    fn expire_after_create(
        &self,
        _uri: &String,
        index: &Option<Arc<PackageIndex>>,
        _created_at: std::time::Instant,
    ) -> Option<Duration> {
        index.is_none().then_some(MISSING_PACKAGE_TTL)
    }
}

/// The bytes of a range of an archive
pub struct RangeBody {
    pub bytes: Bytes,
    /// Whether the range can be cached for good: not if it would change when
    /// a package that isn't there yet is added
    pub complete: bool,
}

/// Parsed source cells, and the tiles built from them
#[derive(Clone)]
pub struct VectorTiles {
    /// By the source tile's GeoJSON URI, and which properties were kept of
    /// it if not all
    sources: Cache<String, Arc<SourceCell>>,
    blocks: Cache<BlockKey, Arc<Block>>,
    /// Packages' source tiles, by the package's tileset URI: `None` for a
    /// package that isn't there, for a while
    packages: Cache<String, Option<Arc<PackageIndex>>>,
    /// Source tiles read ahead lately, by URI
    prefetched: Cache<String, ()>,
}

impl VectorTiles {
    pub fn new(source_cache_bytes: u64, tile_cache_bytes: u64) -> Self {
        let weight = |bytes: usize| u32::try_from(bytes).unwrap_or(u32::MAX);
        VectorTiles {
            sources: Cache::builder()
                .max_capacity(source_cache_bytes)
                .weigher(move |uri: &String, cell: &Arc<SourceCell>| {
                    weight(uri.len() + cell.weight())
                })
                .build(),
            blocks: Cache::builder()
                .max_capacity(tile_cache_bytes)
                .weigher(move |key: &BlockKey, block: &Arc<Block>| {
                    weight(key.layer_id.len() + key.hash.len() + block.weight())
                })
                .expire_after(BlockExpiry)
                .build(),
            // A package's layer is up to a thousand source tiles
            packages: Cache::builder()
                .max_capacity(64 << 20)
                .weigher(move |uri: &String, index: &Option<Arc<PackageIndex>>| {
                    let tiles = index.as_ref().map_or(0, |index| {
                        index
                            .tiles
                            .iter()
                            .map(|tile| tile.uri.len() + std::mem::size_of::<SourceTile>())
                            .sum()
                    });
                    weight(uri.len() + tiles + 64)
                })
                .expire_after(PackageExpiry)
                .build(),
            prefetched: Cache::builder()
                .max_capacity(100_000)
                .time_to_live(PREFETCH_TTL)
                .build(),
        }
    }

    /// `len` bytes of a layer's archive from `start`, or fewer: up to the end
    /// of the file, or of what one request may have built
    pub async fn read(
        &self,
        app_state: &AppState,
        layer: &Arc<LayerDefinition>,
        archive: &Archive,
        start: u64,
        len: u64,
    ) -> Result<RangeBody, StatusCode> {
        let segments = archive.layout.segments(start, len, MAX_BUILT_PER_REQUEST);
        let mut complete = true;
        let mut parts = Vec::with_capacity(segments.len());
        for segment in segments {
            let part = match segment {
                Segment::Bytes(bytes) => bytes,
                Segment::Zeros(len) => Bytes::from(vec![0; len]),
                Segment::BlockDirectory {
                    z,
                    block,
                    skip,
                    len,
                } => {
                    let built = self.block(app_state, layer, archive, z, block).await?;
                    complete &= built.complete;
                    let tiles: Vec<_> = built.tiles.iter().map(|(id, t)| (*id, t.len())).collect();
                    let directory = archive
                        .layout
                        .block_directory(z, block, &tiles)
                        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
                    Bytes::from(directory).slice(skip..skip + len)
                }
                Segment::Tile { tile_id, skip, len } => {
                    let (z, block) = archive
                        .layout
                        .tile_block(tile_id)
                        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
                    let built = self.block(app_state, layer, archive, z, block).await?;
                    complete &= built.complete;
                    slot_bytes(built.tile(tile_id), skip, len)
                }
            };
            parts.push(part);
        }
        let bytes = match parts.len() {
            // A tile, most often: as it is, without a copy
            1 => parts.remove(0),
            _ => parts.concat().into(),
        };
        Ok(RangeBody { bytes, complete })
    }

    async fn block(
        &self,
        app_state: &AppState,
        layer: &Arc<LayerDefinition>,
        archive: &Archive,
        z: u8,
        block: u64,
    ) -> Result<Arc<Block>, StatusCode> {
        let key = BlockKey {
            layer_id: layer.id.clone(),
            hash: archive.hash.clone(),
            z,
            block,
        };
        self.blocks
            .try_get_with(key, self.build_block(app_state, layer, archive, z, block))
            .await
            .map_err(|status: Arc<StatusCode>| *status)
    }

    async fn build_block(
        &self,
        app_state: &AppState,
        layer: &Arc<LayerDefinition>,
        archive: &Archive,
        z: u8,
        block: u64,
    ) -> Result<Arc<Block>, StatusCode> {
        let ids = archive
            .layout
            .block_tile_ids(z, block)
            .ok_or(StatusCode::NOT_FOUND)?;
        let tiles: Vec<(u64, u32, u32)> = ids
            .map(|id| {
                let (_, x, y) = pmtiles::tile_id_to_zxy(id);
                (id, x, y)
            })
            .collect();
        let mut bounds = Bbox::EMPTY;
        for &(_, x, y) in &tiles {
            bounds.union(&mvt::tile_bounds(z, x, y));
        }

        let started = std::time::Instant::now();
        let (mut wanted, complete) = self.source_tiles(app_state, layer, &bounds).await?;
        if wanted.len() > MAX_SOURCE_TILES {
            let (_, x, y) = tiles[0];
            tracing::warn!(
                "Layer {}'s vector tile {z}/{x}/{y} would be cut from {} source tiles, more \
                 than {MAX_SOURCE_TILES}: left out. Raise vectorTileMinZoom for a layer this dense",
                layer.id,
                wanted.len()
            );
            wanted.clear();
        }
        // A view moves on to the ground beside it: have its source tiles on
        // the way before they're asked for
        if z + 2 >= archive.layout.max_zoom && reads_ahead(layer) {
            let (width, height) = (bounds.max[0] - bounds.min[0], bounds.max[1] - bounds.min[1]);
            let around = Bbox {
                min: [bounds.min[0] - width, bounds.min[1] - height],
                max: [bounds.max[0] + width, bounds.max[1] + height],
            };
            let (this, app_state, layer) = (self.clone(), app_state.clone(), layer.clone());
            let inside = wanted.clone();
            tokio::spawn(async move { this.prefetch(&app_state, &layer, &around, &inside).await });
        }
        let cells = self.cells(app_state, layer, wanted).await?;
        let cells = Arc::new(cells);
        let cells_time = started.elapsed();
        let layer_name: Arc<str> = archive.layer_name.as_str().into();
        let built = futures::future::join_all(tiles.into_iter().map(|(id, x, y)| {
            let (cells, layer_name) = (cells.clone(), layer_name.clone());
            async move {
                let tile = resource_io::cpu::run(move || {
                    let started = std::time::Instant::now();
                    let mut builder = mvt::TileBuilder::new(&layer_name, z, x, y);
                    for cell in cells.iter() {
                        builder.add_cell(cell);
                    }
                    let tile = builder.finish();
                    let cut = started.elapsed();
                    let tile = tile.map(|tile| (tile.len(), gzip_tile(&tile)));
                    (tile, cut, started.elapsed() - cut)
                })
                .await;
                (id, x, y, tile)
            }
        }))
        .await;

        let mut tiles = vec![];
        let (mut cut_time, mut gzip_time, mut raw_len) = (Duration::ZERO, Duration::ZERO, 0);
        for (id, x, y, tile) in built {
            let (tile, cut, gzip) = tile.map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            cut_time += cut;
            gzip_time += gzip;
            let tile = tile.map(|(len, tile)| {
                raw_len += len;
                tile
            });
            match tile {
                None => {}
                Some(tile) if tile.len() as u64 > pmtiles::TILE_SLOT => tracing::warn!(
                    "Layer {}'s vector tile {z}/{x}/{y} is {} bytes, more than a PMTiles archive \
                     of Porter's holds: left out. Raise vectorTileMinZoom to have less in a tile",
                    layer.id,
                    tile.len()
                ),
                Some(tile) => tiles.push((id, Bytes::from(tile))),
            }
        }
        counter!("porter_vector_tile_blocks_total", "zoom_level" => z.to_string()).increment(1);
        counter!("porter_vector_tiles_total", "zoom_level" => z.to_string())
            .increment(tiles.len() as u64);
        tracing::debug!(
            "Built {} block {z}/{block} in {:.1?}: {} source tiles in {cells_time:.1?}, {} tiles \
             ({} bytes, {raw_len} before gzip) cut in {cut_time:.1?} and gzipped in {gzip_time:.1?} of \
             CPU",
            layer.id,
            started.elapsed(),
            cells.len(),
            tiles.len(),
            tiles.iter().map(|(_, tile)| tile.len()).sum::<usize>(),
        );
        Ok(Arc::new(Block { tiles, complete }))
    }

    /// The source tiles with features in `bounds`, by URI, in order, and
    /// whether the packages they'd be in were all there.
    ///
    /// Which source tiles those are is the packages' to say: a source tile
    /// holds the features of an S2 cell, but whole, so a road reaches a
    /// little past its cell and a boundary across most of its package. Each
    /// package's tileset bounds what every one of its tiles holds.
    async fn source_tiles(
        &self,
        app_state: &AppState,
        layer: &LayerDefinition,
        bounds: &Bbox,
    ) -> Result<(Vec<String>, bool), StatusCode> {
        let indexes = futures::future::join_all(
            packages_in(layer, bounds)
                .into_iter()
                .map(|package| self.package(app_state, layer, package)),
        )
        .await;
        let mut complete = true;
        let mut uris = vec![];
        for index in indexes {
            let Some(index) = index? else {
                complete = false;
                continue;
            };
            let inside = index
                .tiles
                .iter()
                .filter(|tile| tile.bounds.intersects(bounds));
            uris.extend(inside.map(|tile| tile.uri.clone()));
        }
        // Tiles must come out the same whatever order things arrived in
        uris.sort();
        uris.dedup();
        Ok((uris, complete))
    }

    /// The parsed source tiles at `uris` that have features, in that order
    async fn cells(
        &self,
        app_state: &AppState,
        layer: &LayerDefinition,
        uris: Vec<String>,
    ) -> Result<Vec<Arc<SourceCell>>, StatusCode> {
        let filter = Arc::new(layer.vector_tile_property_filter());
        let mut loaded: Vec<_> =
            futures::stream::iter(uris.into_iter().enumerate().map(|(i, uri)| {
                let filter = filter.clone();
                async move { (i, self.cell(app_state, uri, filter).await) }
            }))
            .buffer_unordered(CELL_READ_CONCURRENCY)
            .collect()
            .await;
        loaded.sort_by_key(|(i, _)| *i);

        let mut sources = vec![];
        for (_, source) in loaded {
            let source = source?;
            if !source.features.is_empty() {
                sources.push(source);
            }
        }
        Ok(sources)
    }

    /// Read the source tiles with features in `around` from S3 into the
    /// loader's cache of archive entries, still compressed, so that building
    /// a block from them later waits for no round trip. They aren't parsed:
    /// that takes a few milliseconds when a block wants them, and ten times
    /// the memory until then. `inside` are those being read anyway.
    async fn prefetch(
        &self,
        app_state: &AppState,
        layer: &LayerDefinition,
        around: &Bbox,
        inside: &[String],
    ) {
        let Ok((uris, _)) = self.source_tiles(app_state, layer, around).await else {
            return;
        };
        let parsed_as = layer.vector_tile_property_filter().cache_key();
        let mut ahead = vec![];
        for uri in uris {
            // Not what's parsed already, or was asked for a moment ago
            let parsed = self.sources.contains_key(&format!("{uri}{parsed_as}"));
            if parsed || inside.binary_search(&uri).is_ok() || self.prefetched.contains_key(&uri) {
                continue;
            }
            self.prefetched.insert(uri.clone(), ()).await;
            ahead.push(uri);
        }
        let ahead: Vec<&UriAbsoluteStr> = ahead
            .iter()
            .filter_map(|uri| UriAbsoluteStr::new(uri).ok())
            .collect();
        if ahead.is_empty() {
            return;
        }
        counter!("porter_vector_source_prefetches_total").increment(ahead.len() as u64);
        // Entries near each other in an archive come in one read. What fails
        // is found out when it's wanted.
        app_state.resource_loader.read_many_entries(&ahead).await;
    }

    /// A package's source tiles, or `None` if the package isn't there.
    /// Remembered for a while when it isn't: a layer covering the world is
    /// mostly asked for these.
    async fn package(
        &self,
        app_state: &AppState,
        layer: &LayerDefinition,
        package: CellID,
    ) -> Result<Option<Arc<PackageIndex>>, StatusCode> {
        let uri = layer
            .package_tileset_uri(&package.to_token())
            .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
        let load = async {
            let root = UriAbsoluteStr::new(&uri).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let index = package_index(&app_state.resource_loader, root, package).await?;
            Ok(index.map(Arc::new))
        };
        self.packages
            .try_get_with_by_ref(&uri, load)
            .await
            .map_err(|status: Arc<StatusCode>| *status)
    }

    async fn cell(
        &self,
        app_state: &AppState,
        uri: String,
        filter: Arc<PropertyFilter>,
    ) -> Result<Arc<SourceCell>, StatusCode> {
        let key = format!("{uri}{}", filter.cache_key());
        let load = async {
            let failed = |status: StatusCode| status;
            let absolute =
                UriAbsoluteStr::new(&uri).map_err(|_| failed(StatusCode::INTERNAL_SERVER_ERROR))?;
            // An exact read of the entry: cells are a few to a megabyte
            // block of an archive, in no order
            let mut read = app_state
                .resource_loader
                .read_many_entries(&[absolute])
                .await;
            let entry = match read.remove(absolute) {
                Some(Ok(entry)) => entry,
                // Its package's tileset has a tile for it, without content
                Some(Err(e)) if e.is_not_found() => {
                    tracing::warn!("Source tile {uri} is in its package's tileset, but not there");
                    return Ok(Arc::new(SourceCell::default()));
                }
                Some(Err(e)) => return Err(failed(read_error_status(&e))),
                None => return Err(failed(StatusCode::INTERNAL_SERVER_ERROR)),
            };
            counter!("porter_vector_source_cells_total").increment(1);
            let parsed = resource_io::cpu::run(move || {
                let geojson = entry.decompress().map_err(|e| e.to_string())?;
                SourceCell::parse_with(&geojson, &filter).map_err(|e| e.to_string())
            })
            .await
            .map_err(|_| failed(StatusCode::INTERNAL_SERVER_ERROR))?;
            parsed.map(Arc::new).map_err(|e| {
                tracing::warn!("Source tile {uri} couldn't be read as GeoJSON: {e}");
                failed(StatusCode::BAD_GATEWAY)
            })
        };
        self.sources
            .try_get_with_by_ref(&key, load)
            .await
            .map_err(|status: Arc<StatusCode>| *status)
    }
}

/// Whether a package's source is an archive, whose index says what's in it
fn is_archive(uri: &str) -> bool {
    uri.ends_with(".3tz") || uri.ends_with(".zip")
}

/// `len` bytes from `skip` of a tile's slot: the tile, then nothing
fn slot_bytes(tile: Option<&Bytes>, skip: usize, len: usize) -> Bytes {
    match tile {
        // All of it, as clients ask
        Some(tile) if skip == 0 && len == tile.len() => tile.clone(),
        Some(tile) if skip < tile.len() => {
            let mut bytes = Vec::with_capacity(len);
            bytes.extend_from_slice(&tile[skip..tile.len().min(skip + len)]);
            bytes.resize(len, 0);
            bytes.into()
        }
        _ => Bytes::from(vec![0; len]),
    }
}

/// Whether a layer's source tiles are read ahead: those read from archives
/// on S3. Local sources are quick to read as they are.
fn reads_ahead(layer: &LayerDefinition) -> bool {
    let source = &layer.source_uri_content_template;
    source.starts_with("s3:") && is_archive(source)
}

/// The packages whose features may reach into `bounds`, a box of the Web
/// Mercator world: those of the layer's coverage it touches
fn packages_in(layer: &LayerDefinition, bounds: &Bbox) -> Vec<CellID> {
    let lon = |x: f64| (x * 360.0 - 180.0).clamp(-180.0, 180.0);
    let lat = |y: f64| {
        (std::f64::consts::PI * (1.0 - 2.0 * y.clamp(0.0, 1.0)))
            .sinh()
            .atan()
            .to_degrees()
    };
    let rect = terrarium::Wgs84Rect2d {
        south_west: terrarium::Wgs84Coord2d {
            lon: lon(bounds.min[0] - PACKAGE_MARGIN),
            lat: lat(bounds.max[1] + PACKAGE_MARGIN),
        },
        north_east: terrarium::Wgs84Coord2d {
            lon: lon(bounds.max[0] + PACKAGE_MARGIN),
            lat: lat(bounds.min[1] - PACKAGE_MARGIN),
        },
    };
    let coverage = layer.coverage_cell_union();
    let mut packages =
        terrarium::gd_rect_to_s2_coverage(&rect, layer.source_s2_content_package_level);
    packages.retain(|package| coverage.intersects_cellid(package));
    packages.sort();
    packages.dedup();
    packages
}

/// What a tile's bounding volume covers of the Web Mercator world. Only
/// regions say: anything else is taken to cover everything.
fn volume_bounds(volume: &tiles3d::BoundingVolume) -> Bbox {
    let everything = Bbox {
        min: [f64::NEG_INFINITY; 2],
        max: [f64::INFINITY; 2],
    };
    let tiles3d::BoundingVolumeShape::Region([west, south, east, north, ..]) = volume.shape else {
        return everything;
    };
    // Across the antimeridian
    if west > east {
        return everything;
    }
    let (north_west, south_east) = (
        project(west.to_degrees(), north.to_degrees()),
        project(east.to_degrees(), south.to_degrees()),
    );
    Bbox {
        min: north_west,
        max: south_east,
    }
}

/// The source tiles under `tile`, a tile of the tileset at `base`, into
/// `tiles`, and the tilesets it points to into `external`. Tiles of other
/// cells than the package's, or over it, aren't looked under.
fn collect_source_tiles(
    base: &UriAbsoluteStr,
    package_dir: &str,
    tile: &tiles3d::Tile,
    package: CellID,
    tiles: &mut Vec<SourceTile>,
    external: &mut Vec<UriAbsoluteString>,
) {
    if let Some(cell) = maxar_grid_cell(tile)
        && !(cell.contains(&package) || package.contains(&cell))
    {
        return;
    }
    let content = tile.content.as_ref().and_then(|content| {
        let uri = UriReferenceStr::new(&content.uri).ok()?;
        let uri = uri.resolve_against(base).to_string();
        // Content elsewhere than in the package isn't its source
        let uri = uri.starts_with(package_dir).then_some(uri)?;
        Some((content, UriAbsoluteString::try_from(uri).ok()?))
    });
    match content {
        Some((_, uri)) if uri.as_str().ends_with(".json") => external.push(uri),
        Some((content, uri)) if uri.as_str().ends_with(".geojson") => {
            let volume = content
                .bounding_volume
                .as_ref()
                .unwrap_or(&tile.bounding_volume);
            tiles.push(SourceTile {
                bounds: volume_bounds(volume),
                uri: uri.into(),
            });
        }
        _ => {}
    }
    for child in &tile.children {
        collect_source_tiles(base, package_dir, child, package, tiles, external);
    }
}

/// The source tiles of the package whose tileset is at `root`, read from the
/// tileset and those it points to. `None` if the package isn't there.
async fn package_index(
    loader: &resource_io::ResourceLoader,
    root: &UriAbsoluteStr,
    package: CellID,
) -> Result<Option<PackageIndex>, StatusCode> {
    let package_dir = &root.as_str()[..=root.as_str().rfind('/').unwrap_or(0)];
    let parse = |uri: &UriAbsoluteStr, bytes: &[u8]| {
        serde_json::from_slice::<tiles3d::Tileset>(bytes).map_err(|e| {
            tracing::warn!("Package tileset {uri} isn't a tileset: {e}");
            StatusCode::BAD_GATEWAY
        })
    };
    let tileset = match loader.read_async(root).await {
        Ok(bytes) => parse(root, &bytes)?,
        Err(e) if e.is_not_found() => return Ok(None),
        Err(e) => return Err(read_error_status(&e)),
    };

    let mut tiles = vec![];
    let mut read = 1;
    // A level of the tilesets' tree at a time, each level's files together
    let mut tilesets = vec![(root.to_owned(), tileset)];
    while !tilesets.is_empty() {
        let mut external = vec![];
        for (base, tileset) in tilesets.drain(..) {
            collect_source_tiles(
                &base,
                package_dir,
                &tileset.root,
                package,
                &mut tiles,
                &mut external,
            );
        }
        read += external.len();
        if read > MAX_PACKAGE_TILESETS {
            tracing::warn!(
                "Package tileset {root} points to more than {MAX_PACKAGE_TILESETS} tilesets"
            );
            return Err(StatusCode::BAD_GATEWAY);
        }
        let fetched = futures::future::join_all(external.into_iter().map(|uri| async move {
            let bytes = loader.read_async(&uri).await;
            (uri, bytes)
        }))
        .await;
        for (uri, bytes) in fetched {
            match bytes {
                Ok(bytes) => tilesets.push((uri.clone(), parse(&uri, &bytes)?)),
                // Nothing under it, then
                Err(e) if e.is_not_found() => {}
                Err(e) => return Err(read_error_status(&e)),
            }
        }
    }
    counter!("porter_vector_package_indexes_total").increment(1);
    Ok(Some(PackageIndex { tiles }))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::pmtiles::Entry;
    use crate::pmtiles::tests::{Header, deserialize_directory, find_tile, gunzip, parse_header};
    use crate::s2_utils::face_level_col_row_from_cell_id;
    use crate::vector_source::{PropValue, project};
    use serde_json::json;
    use std::collections::BTreeMap;

    /// A layer config folder with a vector layer, `navmesh`, over S2 face 1,
    /// and one package of it, holding the features given
    pub(crate) struct Fixture {
        pub dir: std::path::PathBuf,
        pub app: AppState,
        pub layer: Arc<LayerDefinition>,
        pub archive: Archive,
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// The level 12 cell at a longitude and latitude
    fn cell_at(lon: f64, lat: f64) -> CellID {
        CellID::from(s2::latlng::LatLng::from_degrees(lat, lon)).parent(12)
    }

    /// The Web Mercator tile at a longitude and latitude
    pub(crate) fn tile_at(z: u8, lon: f64, lat: f64) -> (u32, u32) {
        let [x, y] = project(lon, lat);
        let tiles = (1u32 << z) as f64;
        ((x * tiles) as u32, (y * tiles) as u32)
    }

    /// Every position in a geometry's coordinates
    fn positions(coordinates: &serde_json::Value, into: &mut Vec<[f64; 2]>) {
        match coordinates[0].as_f64() {
            Some(lon) => into.push([lon, coordinates[1].as_f64().unwrap()]),
            None => {
                for inner in coordinates.as_array().unwrap() {
                    positions(inner, into);
                }
            }
        }
    }

    /// `features` are written whole to the source tiles of the cells their
    /// first coordinates are in, all in the package of the first, as packages
    /// hold features. The package's tileset bounds what each source tile
    /// holds, through a tileset it points to.
    pub(crate) async fn fixture(name: &str, features: &[serde_json::Value]) -> Fixture {
        let dir = std::env::temp_dir().join(format!("porter-{name}-{}", std::process::id()));
        let mut by_cell: BTreeMap<CellID, Vec<serde_json::Value>> = BTreeMap::new();
        for feature in features {
            let mut position = &feature["geometry"]["coordinates"];
            while position[0].is_array() {
                position = &position[0];
            }
            let (lon, lat) = (position[0].as_f64().unwrap(), position[1].as_f64().unwrap());
            by_cell
                .entry(cell_at(lon, lat))
                .or_default()
                .push(feature.clone());
        }
        let package = by_cell.keys().next().unwrap().parent(7);
        let stored = |json: serde_json::Value| {
            resource_io::archive_entry::ArchiveEntry::stored(json.to_string().into())
        };
        let grid = |cell: CellID| {
            let (face, level, col, row) = face_level_col_row_from_cell_id(cell);
            json!({ "MAXAR_grid": { "face": face, "level": level, "index": [col, row] } })
        };
        let mut tiles = vec![];
        let mut entries: Vec<(String, resource_io::archive_entry::ArchiveEntry)> = by_cell
            .iter()
            .map(|(cell, features)| {
                assert_eq!(cell.parent(7), package, "features are in one package");
                let (face, level, col, row) = face_level_col_row_from_cell_id(*cell);
                let mut all = vec![];
                for feature in features {
                    positions(&feature["geometry"]["coordinates"], &mut all);
                }
                let bound = |axis: usize, most: bool| {
                    let values = all.iter().map(|position| position[axis]);
                    let bound = if most {
                        values.fold(f64::MIN, f64::max)
                    } else {
                        values.fold(f64::MAX, f64::min)
                    };
                    bound.to_radians()
                };
                tiles.push(json!({
                    "boundingVolume": { "region": [
                        bound(0, false), bound(1, false), bound(0, true), bound(1, true), 0.0, 0.0
                    ] },
                    "geometricError": 32.0,
                    "content": { "uri": format!("../../{face}/{level}/{col}/{row}.geojson") },
                    "extensions": grid(*cell),
                }));
                let geojson = json!({ "type": "FeatureCollection", "features": features });
                (
                    format!("{face}/{level}/{col}/{row}.geojson"),
                    stored(geojson),
                )
            })
            .collect();
        let region = json!({ "region": [2.0, 0.4, 2.2, 0.5, 0.0, 0.0] });
        let tileset = |root: serde_json::Value| json!({ "asset": { "version": "1.1" }, "geometricError": 1024.0, "root": root });
        entries.push((
            "tileset.json".to_string(),
            stored(tileset(json!({
                "boundingVolume": region, "geometricError": 1024.0, "extensions": grid(package),
                "children": [
                    {
                        "boundingVolume": region, "geometricError": 512.0,
                        "content": { "uri": "1/8/under.json" }
                    },
                    // Another package's tiles, which a package's tileset doesn't
                    // have: not looked under, or the file not being there would show
                    {
                        "boundingVolume": region, "geometricError": 512.0,
                        "content": { "uri": "1/8/elsewhere.json" },
                        "extensions": grid(CellID::from_token("3469c"))
                    },
                    // What isn't a source tile isn't one
                    {
                        "boundingVolume": region, "geometricError": 512.0,
                        "content": { "uri": "models/a.glb" }
                    }
                ]
            }))),
        ));
        entries.push((
            "1/8/under.json".to_string(),
            stored(tileset(json!({
                "boundingVolume": region, "geometricError": 512.0, "children": tiles
            }))),
        ));
        let entries: Vec<_> = entries.iter().map(|(path, e)| (path.as_str(), e)).collect();
        let archive = resource_io::archive_writer::write_3tz(&entries).unwrap();
        let package_dir = dir.join(format!(
            "data/product_package_{}/vectors/Navmesh",
            package.to_token()
        ));
        std::fs::create_dir_all(&package_dir).unwrap();
        std::fs::write(package_dir.join("Navmesh64mSrf.3tz"), archive).unwrap();

        let layers = dir.join("layers");
        std::fs::create_dir_all(&layers).unwrap();
        let layer = json!({
            "sourceUriContentTemplate": format!(
                "file://{}/data/product_package_{{CONTENT_ROOT_TOKEN}}/vectors/Navmesh/Navmesh64mSrf.3tz",
                dir.display()
            ),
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
            "assetId": 0,
            "propertiesSchema": { "properties": [
                { "id": "F_CODE", "type": "String" },
                { "id": "TERRAIN_TYPE", "type": "Integer" }
            ] }
        });
        std::fs::write(layers.join("navmesh.json"), layer.to_string()).unwrap();
        // A terrain layer beside it has no vector tiles
        let mut terrain = layer.clone();
        terrain["sourceS2ContentExtension"] = "glb".into();
        std::fs::write(layers.join("terrain.json"), terrain.to_string()).unwrap();

        let app = crate::app_state::tests::state(&layers).await;
        let layer = app.get_layer_definition("navmesh").await.unwrap();
        let archive = Archive::of(&layer).unwrap().unwrap();
        Fixture {
            dir,
            app,
            layer,
            archive,
        }
    }

    impl Fixture {
        pub(crate) async fn read(&self, start: u64, len: u64) -> RangeBody {
            let tiles = &self.app.vector_tiles;
            tiles
                .read(&self.app, &self.layer, &self.archive, start, len)
                .await
                .unwrap()
        }

        pub(crate) async fn header(&self) -> Header {
            parse_header(&self.read(0, pmtiles::FIRST_READ_LEN as u64).await.bytes)
        }

        /// As a client finds a tile: the range of its block's directory in
        /// the file, and the directory
        pub(crate) async fn block_directory(
            &self,
            z: u8,
            x: u32,
            y: u32,
        ) -> ((u64, u64), Vec<Entry>) {
            let header = self.header().await;
            let tile_id = pmtiles::zxy_to_tile_id(z, x, y);
            let (mut at, mut len) = header.root;
            loop {
                let body = self.read(at, len).await;
                let directory = deserialize_directory(&gunzip(&body.bytes));
                if directory[0].run_length > 0 {
                    return ((at, len), directory);
                }
                let entry = find_tile(&directory, tile_id).unwrap();
                (at, len) = (header.leaf_offset + entry.offset, entry.length);
            }
        }

        /// The source tiles a tile at a place is cut from, as paths in the package
        async fn source_tile_names(&self, z: u8, lon: f64, lat: f64) -> Vec<String> {
            let (x, y) = tile_at(z, lon, lat);
            let bounds = mvt::tile_bounds(z, x, y);
            let found = self
                .app
                .vector_tiles
                .source_tiles(&self.app, &self.layer, &bounds);
            let (uris, complete) = found.await.unwrap();
            assert!(complete);
            let name = |uri: &String| uri.rsplit_once(".3tz/").unwrap().1.to_string();
            uris.iter().map(name).collect()
        }

        /// The fields the archive's metadata says its tiles' features have
        pub(crate) async fn fields(&self) -> serde_json::Value {
            let (at, len) = self.header().await.metadata;
            let metadata: serde_json::Value =
                serde_json::from_slice(&gunzip(&self.read(at, len).await.bytes)).unwrap();
            metadata["vector_layers"][0]["fields"].clone()
        }

        /// A tile's features, read as a client does, if the tile is listed
        pub(crate) async fn tile(
            &self,
            z: u8,
            x: u32,
            y: u32,
        ) -> Option<Vec<mvt::decode::Feature>> {
            let header = self.header().await;
            let (_, directory) = self.block_directory(z, x, y).await;
            let entry = find_tile(&directory, pmtiles::zxy_to_tile_id(z, x, y))?;
            let body = self
                .read(header.tile_offset + entry.offset, entry.length)
                .await;
            assert_eq!(body.bytes.len() as u64, entry.length);
            let mut layers = mvt::decode::tile(&gunzip(&body.bytes));
            Some(layers.pop().map_or(vec![], |layer| {
                assert_eq!(layer.name, "Navmesh64mSrf");
                layer.features
            }))
        }
    }

    // Near Taichung, in package 34694
    pub(crate) const LON: f64 = 120.6775;
    pub(crate) const LAT: f64 = 24.132;

    pub(crate) fn triangle(lon: f64, lat: f64, terrain_type: u32) -> serde_json::Value {
        json!({
            "type": "Feature",
            "properties": { "F_CODE": "NAVMESH_64M", "TERRAIN_TYPE": terrain_type },
            "geometry": { "type": "MultiPolygon", "coordinates": [[[
                [lon, lat], [lon + 0.0006, lat], [lon, lat + 0.0006], [lon, lat]
            ]]] }
        })
    }

    #[tokio::test]
    async fn tiles_are_read_through_the_archive_as_a_client_reads_it() {
        // Two cells apart, and so two source tiles
        let features = [triangle(LON, LAT, 31), triangle(LON + 0.03, LAT, 17)];
        let fixture = fixture("vector-tiles-read", &features).await;
        let header = fixture.header().await;
        assert_eq!((header.min_zoom, header.max_zoom), (12, 14));
        assert_eq!(fixture.archive.layer_name, "Navmesh64mSrf");

        let terrain_types = |features: &[mvt::decode::Feature]| -> Vec<PropValue> {
            features
                .iter()
                .map(|f| {
                    assert_eq!(f.kind, 3);
                    assert_eq!(
                        f.properties[0],
                        (
                            "F_CODE".to_string(),
                            PropValue::String("NAVMESH_64M".into())
                        )
                    );
                    f.properties[1].1.clone()
                })
                .collect()
        };
        // At zoom 14, each triangle has a tile of its own
        let (x, y) = tile_at(14, LON, LAT);
        let tile = fixture.tile(14, x, y).await.unwrap();
        assert_eq!(terrain_types(&tile), [PropValue::UInt(31)]);
        let ring = &tile[0].parts[0];
        assert_eq!(ring.len(), 3);
        let (px, py) = (project(LON, LAT)[0], project(LON, LAT)[1]);
        let corner = [
            ((px * 16384.0 - x as f64) * 4096.0).round() as i32,
            ((py * 16384.0 - y as f64) * 4096.0).round() as i32,
        ];
        assert!(ring.contains(&corner), "{ring:?} has {corner:?}");
        let (x2, y2) = tile_at(14, LON + 0.03, LAT);
        assert_ne!((x, y), (x2, y2));
        let tile = fixture.tile(14, x2, y2).await.unwrap();
        assert_eq!(terrain_types(&tile), [PropValue::UInt(17)]);
        // Their block's other tiles have nothing, and aren't listed
        let (_, directory) = fixture.block_directory(14, x, y).await;
        let with_features = [(x, y), (x2, y2)].map(|(x, y)| pmtiles::zxy_to_tile_id(14, x, y));
        assert!(directory.iter().all(|e| with_features.contains(&e.tile_id)));
        assert!(fixture.tile(14, x, y ^ 1).await.is_none());
        // At zoom 12, one tile has both, in the order of their cells
        let (x, y) = tile_at(12, LON, LAT);
        assert_eq!((x, y), tile_at(12, LON + 0.03, LAT));
        let mut both = terrain_types(&fixture.tile(12, x, y).await.unwrap());
        both.sort_by_key(|v| format!("{v:?}"));
        assert_eq!(both, [PropValue::UInt(17), PropValue::UInt(31)]);

        // The package is there: what was read can be kept for good
        let (x, y) = tile_at(14, LON, LAT);
        let ((at, len), directory) = fixture.block_directory(14, x, y).await;
        let entry = find_tile(&directory, pmtiles::zxy_to_tile_id(14, x, y)).unwrap();
        let directory_body = fixture.read(at, len).await;
        assert!(directory_body.complete);
        let tile_at_offset = header.tile_offset + entry.offset;
        let tile_body = fixture.read(tile_at_offset, entry.length).await;
        assert!(tile_body.complete);

        // Any range of the file is the same bytes, however it's cut: past the
        // tile, its slot is zeros
        let longer = fixture.read(tile_at_offset, entry.length + 10).await;
        assert_eq!(longer.bytes[..entry.length as usize], tile_body.bytes[..]);
        assert_eq!(longer.bytes[entry.length as usize..], [0; 10]);
        let middle = fixture.read(tile_at_offset + 5, 7).await;
        assert_eq!(middle.bytes[..], tile_body.bytes[5..12]);
        let around = fixture.read(at - 3, len + 6).await;
        assert_eq!(around.bytes[..3], [0; 3]);
        assert_eq!(around.bytes[3..3 + len as usize], directory_body.bytes[..]);

        // Built again from nothing, a tile and its directory are the same
        // bytes: directories outlive the tiles they list
        let again = VectorTiles::new(1 << 20, 1 << 20);
        let read =
            |start, len| again.read(&fixture.app, &fixture.layer, &fixture.archive, start, len);
        assert_eq!(read(at, len).await.unwrap().bytes, directory_body.bytes);
        assert_eq!(
            read(tile_at_offset, entry.length).await.unwrap().bytes,
            tile_body.bytes
        );
    }

    #[tokio::test]
    async fn tiles_have_the_properties_their_layer_keeps() {
        // Two buildings apart only in their identifiers, as buildings are
        let building = |lon: f64, ufi: &str| {
            let mut feature = triangle(lon, LAT, 5);
            feature["properties"]["UFI"] = json!(ufi);
            feature
        };
        let features = [building(LON, "0011640b"), building(LON + 0.001, "003a5302")];
        let fixture = fixture("vector-tiles-properties", &features).await;
        let (x, y) = tile_at(14, LON, LAT);
        let keys = |features: &[mvt::decode::Feature]| -> Vec<Vec<String>> {
            let keys =
                |f: &mvt::decode::Feature| f.properties.iter().map(|p| p.0.clone()).collect();
            features.iter().map(keys).collect()
        };
        let all = fixture.tile(14, x, y).await.unwrap();
        assert_eq!(keys(&all), vec![vec!["F_CODE", "TERRAIN_TYPE", "UFI"]; 2]);

        // The same layer without them: one feature, of both
        let with = |properties: serde_json::Value| {
            let mut layer = (*fixture.layer).clone();
            layer.vector_tile_properties = Some(serde_json::from_value(properties).unwrap());
            let archive = Archive::of(&layer).unwrap().unwrap();
            assert_ne!(archive.hash, fixture.archive.hash);
            Fixture {
                dir: std::path::PathBuf::new(),
                app: fixture.app.clone(),
                layer: Arc::new(layer),
                archive,
            }
        };
        let without = with(json!({ "exclude": ["UFI"] }));
        let tile = without.tile(14, x, y).await.unwrap();
        assert_eq!(keys(&tile), [["F_CODE", "TERRAIN_TYPE"]]);
        assert_eq!(tile[0].parts.len(), 2);
        let only = with(json!({ "include": ["UFI", "TERRAIN_TYPE"] }));
        let tile = only.tile(14, x, y).await.unwrap();
        assert_eq!(keys(&tile), vec![vec!["TERRAIN_TYPE", "UFI"]; 2]);
        // What one layer parsed isn't what another gets
        assert_eq!(keys(&fixture.tile(14, x, y).await.unwrap()), keys(&all));

        // The archive's metadata lists the fields the tiles have
        assert_eq!(
            fixture.fields().await,
            json!({ "F_CODE": "String", "TERRAIN_TYPE": "Number" })
        );
        assert_eq!(only.fields().await, json!({ "TERRAIN_TYPE": "Number" }));
    }

    #[tokio::test]
    async fn areas_without_data_are_empty_tiles() {
        let fixture = fixture("vector-tiles-empty", &[triangle(LON, LAT, 31)]).await;
        let header = fixture.header().await;
        // (longitude, latitude, whether what's read there stays as it is)
        let places = [
            // In the package, where it has no source tile
            (LON + 0.1, LAT, true),
            // Where the layer's coverage has no package: one may come
            (100.0, 10.0, false),
            // Outside the layer's coverage
            (0.0, 10.0, true),
        ];
        for (lon, lat, complete) in places {
            for z in 12..=14 {
                let (x, y) = tile_at(z, lon, lat);
                let ((at, len), directory) = fixture.block_directory(z, x, y).await;
                assert_eq!(
                    fixture.read(at, len).await.complete,
                    complete,
                    "{lon} {lat}"
                );
                // The block's first tile, as the empty tile
                assert_eq!(directory.len(), 1);
                let entry = directory[0];
                let (_, block) = fixture.archive.layout.tile_block(entry.tile_id).unwrap();
                let ids = fixture.archive.layout.block_tile_ids(z, block).unwrap();
                assert_eq!(entry.tile_id, ids.start);
                assert!(ids.contains(&pmtiles::zxy_to_tile_id(z, x, y)));
                let tile = fixture
                    .read(header.tile_offset + entry.offset, entry.length)
                    .await;
                assert_eq!(gunzip(&tile.bytes), b"");
                // Asked for anyway, a tile that isn't listed is nothing
                let slot = header.tile_offset
                    + (pmtiles::zxy_to_tile_id(z, x, y) - pmtiles::first_tile_id(12) + 1)
                        * pmtiles::TILE_SLOT;
                let body = fixture.read(slot, 16).await;
                assert_eq!((&body.bytes[..], body.complete), (&[0; 16][..], complete));
            }
        }
    }

    #[tokio::test]
    async fn archives_are_described_by_their_layers() {
        let fixture = fixture("vector-tiles-archive", &[triangle(LON, LAT, 31)]).await;
        let header = fixture.header().await;
        let (at, len) = header.metadata;
        let metadata: serde_json::Value =
            serde_json::from_slice(&gunzip(&fixture.read(at, len).await.bytes)).unwrap();
        assert_eq!(
            metadata["vector_layers"],
            json!([{
                "id": "Navmesh64mSrf",
                "fields": { "F_CODE": "String", "TERRAIN_TYPE": "Number" },
                "minzoom": 12,
                "maxzoom": 14,
            }])
        );
        assert_eq!(metadata["name"], "navmesh");
        assert_eq!(
            fixture.archive.path("navmesh"),
            format!("pmtiles/navmesh/{}.pmtiles", fixture.archive.hash)
        );
        assert_eq!(
            Archive::path_of(&fixture.layer),
            Some(fixture.archive.path("navmesh"))
        );

        // Only GeoJSON layers have vector tiles
        let terrain = fixture.app.get_layer_definition("terrain").await.unwrap();
        assert!(Archive::of(&terrain).is_none());
        assert_eq!(Archive::path_of(&terrain), None);

        // The archive's hash changes with the layer, and with its zooms
        let mut other = (*fixture.layer).clone();
        other.version = 1;
        assert_ne!(
            Archive::of(&other).unwrap().unwrap().hash,
            fixture.archive.hash
        );
        let mut deeper = (*fixture.layer).clone();
        deeper.vector_tile_max_zoom = Some(15);
        let deeper = Archive::of(&deeper).unwrap().unwrap();
        assert_ne!(deeper.hash, fixture.archive.hash);
        assert_eq!((deeper.layout.min_zoom, deeper.layout.max_zoom), (13, 15));
    }

    #[tokio::test]
    async fn features_are_found_wherever_their_source_tile_says_they_reach() {
        // A boundary: kept whole in the source tile of one cell, across many
        let boundary = json!({
            "type": "Feature",
            "properties": { "F_CODE": "FA000", "TERRAIN_TYPE": 1 },
            "geometry": { "type": "Polygon", "coordinates": [[
                [LON, LAT], [LON + 0.2, LAT], [LON + 0.2, LAT + 0.1], [LON, LAT + 0.1], [LON, LAT]
            ]] }
        });
        let fixture = fixture(
            "vector-tiles-reach",
            &[boundary, triangle(LON + 0.05, LAT, 31)],
        )
        .await;
        let home = |lon: f64| {
            let (face, level, col, row) = face_level_col_row_from_cell_id(cell_at(lon, LAT));
            format!("{face}/{level}/{col}/{row}.geojson")
        };
        // Seven cells from the boundary's own, its source tile is still the one
        assert_eq!(
            fixture.source_tile_names(14, LON + 0.15, LAT + 0.05).await,
            [home(LON)]
        );
        // Where a triangle of another cell is too, both
        assert_eq!(
            fixture.source_tile_names(14, LON + 0.05, LAT).await,
            [home(LON), home(LON + 0.05)]
        );
        assert!(
            fixture
                .source_tile_names(14, LON + 0.1, LAT + 0.2)
                .await
                .is_empty()
        );
        // And the tile there has the boundary, all across it
        let (x, y) = tile_at(14, LON + 0.15, LAT + 0.05);
        let tile = fixture.tile(14, x, y).await.unwrap();
        assert_eq!(tile.len(), 1);
        assert_eq!(tile[0].properties[0].1, PropValue::String("FA000".into()));
        let edge = (mvt::EXTENT + mvt::BUFFER) as i32;
        let mut corners = tile[0].parts[0].clone();
        corners.sort();
        let buffer = -(mvt::BUFFER as i32);
        assert_eq!(
            corners,
            [
                [buffer, buffer],
                [buffer, edge],
                [edge, buffer],
                [edge, edge]
            ]
        );
        // From farther out, a tile has both features, each from its own
        let (x, y) = tile_at(12, LON, LAT);
        assert_eq!(fixture.tile(12, x, y).await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn packages_are_asked_for_where_features_may_be() {
        let fixture = fixture("vector-tiles-packages", &[triangle(LON, LAT, 31)]).await;
        let tokens = |z: u8, lon: f64, lat: f64| {
            let (x, y) = tile_at(z, lon, lat);
            let packages = packages_in(&fixture.layer, &mvt::tile_bounds(z, x, y));
            packages.iter().map(CellID::to_token).collect::<Vec<_>>()
        };
        assert_eq!(tokens(14, LON, LAT), ["34694"]);
        // A zoom 10 tile is over a few packages; nothing is outside the coverage
        let several = tokens(10, LON, LAT);
        assert!(
            several.len() > 1 && several.contains(&"34694".to_string()),
            "{several:?}"
        );
        assert!(tokens(14, 0.0, 10.0).is_empty());

        // Only what's read from S3 is read ahead: a local source is left alone
        assert!(!reads_ahead(&fixture.layer));
        let mut on_s3 = (*fixture.layer).clone();
        on_s3.source_uri_content_template =
            "s3://bucket/product_package_{CONTENT_ROOT_TOKEN}/vectors/Navmesh/Navmesh64mSrf.3tz"
                .into();
        assert!(reads_ahead(&on_s3));

        // A tile's bounds are its region's, or everything where it has none
        let region = |west: f64, south: f64, east: f64, north: f64| {
            tiles3d::BoundingVolume::from_lat_lng_elev_degrees(west, south, east, north, 0.0, 9.0)
        };
        let bounds = volume_bounds(&region(120.0, 24.0, 121.0, 25.0));
        assert_eq!(bounds.min, project(120.0, 25.0));
        assert_eq!(bounds.max, project(121.0, 24.0));
        let everywhere = mvt::tile_bounds(3, 1, 6);
        assert!(volume_bounds(&region(170.0, -10.0, -170.0, 10.0)).intersects(&everywhere));
        let sphere: tiles3d::BoundingVolume =
            serde_json::from_value(json!({ "sphere": [0.0, 0.0, 0.0, 10.0] })).unwrap();
        assert!(volume_bounds(&sphere).intersects(&everywhere));
    }

    #[test]
    fn slots_are_their_tile_then_zeros() {
        let tile = Bytes::from_static(b"tile");
        assert_eq!(slot_bytes(Some(&tile), 0, 4), tile);
        assert_eq!(slot_bytes(Some(&tile), 1, 2), &b"il"[..]);
        assert_eq!(slot_bytes(Some(&tile), 2, 5), &b"le\0\0\0"[..]);
        assert_eq!(slot_bytes(Some(&tile), 4, 2), &b"\0\0"[..]);
        assert_eq!(slot_bytes(None, 0, 3), &b"\0\0\0"[..]);
    }

    #[test]
    fn the_compressor_is_fingerprinted() {
        assert_eq!(*COMPRESSOR_FINGERPRINT, *COMPRESSOR_FINGERPRINT);
        assert_ne!(*COMPRESSOR_FINGERPRINT, [0; 8]);
    }
}
