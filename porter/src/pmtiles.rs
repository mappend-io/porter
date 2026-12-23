//! PMTiles v3 archives that are never written: Porter answers byte ranges of
//! one as if the file existed, building each part when it's asked for.
//!
//! A PMTiles client reads a header, then directories that give each tile's
//! offset and length, then the tile. To serve that without knowing which
//! tiles exist or how long they are until they're built, the archive is laid
//! out so that everything but the last step is arithmetic:
//!
//! - Every tile has its own slot in the tile data section, `TILE_SLOT` bytes
//!   apart, so a tile's offset follows from its ID and an offset names its
//!   tile.
//! - Tiles are listed in *block directories*: one per block of up to 16
//!   neighboring tiles of a zoom level. Only these depend on the data: asking
//!   for one builds the block's tiles, to give their lengths.
//! - The directories above them (the root, and up to two levels under it)
//!   only point further down, at fixed offsets, so they're computed.
//!
//! A directory's length is in the directory above it, so every directory of a
//! level has the same length: directories are gzip members (PMTiles' internal
//! compression), padded to that length in the gzip header's extra field.
//!
//! The file is sparse and very large (petabytes for a zoom 14 archive).
//! Bytes between its parts are zeros.

use bytes::Bytes;
use std::io::Write;

pub const HEADER_LEN: usize = 127;
/// What clients read first, expecting the header and the root directory in it
pub const FIRST_READ_LEN: usize = 16_384;
/// The deepest zoom an archive can have: beyond it the file's size passes
/// 2^53, the largest offset JavaScript clients can address
pub const MAX_ZOOM: u8 = 15;
/// Each tile's share of the tile data section, and so the largest tile
pub const TILE_SLOT: u64 = 1 << 22;
/// Block directories are this far apart, and aligned to it, so what reads in
/// fixed chunks reads one directory per chunk rather than having Porter build
/// every block whose directory shares it. GDAL's chunks are 16KiB. CloudFront,
/// when it caches, asks for 1MiB around a client's range, and hangs if it's
/// answered with less, as it is past `MAX_BUILT_PER_REQUEST` blocks.
const BLOCK_DIRECTORY_SPACING: u64 = 1 << 20;
/// Directories each directory above the block directories points to
const FANOUT: u64 = 256;
/// Zoom levels in a block at the deepest zoom: 4^2 = 16 tiles
const MAX_BLOCK_SHIFT: u8 = 2;

/// An empty tile, gzipped: what the first tile of a block without tiles is.
/// A directory must have an entry.
pub const EMPTY_TILE: [u8; 20] = [
    0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff, // gzip header
    0x03, 0x00, // an empty deflate block
    0, 0, 0, 0, 0, 0, 0, 0, // CRC and length of nothing
];

/// The ID of the first tile of zoom `z`: tiles are numbered by zoom, then
/// along a Hilbert curve
pub fn first_tile_id(z: u8) -> u64 {
    ((1u64 << (2 * z as u32)) - 1) / 3
}

pub fn zxy_to_tile_id(z: u8, x: u32, y: u32) -> u64 {
    let (mut x, mut y) = (x as u64, y as u64);
    let mut d = 0u64;
    for a in (0..z as u32).rev() {
        let s = 1u64 << a;
        let (rx, ry) = (x & s != 0, y & s != 0);
        d += s * s * ((3 * rx as u64) ^ ry as u64);
        // The rest of the curve is in this quadrant, turned
        x &= s - 1;
        y &= s - 1;
        if !ry {
            if rx {
                x = s - 1 - x;
                y = s - 1 - y;
            }
            std::mem::swap(&mut x, &mut y);
        }
    }
    first_tile_id(z) + d
}

/// The zoom whose tiles include `tile_id`
pub fn tile_id_zoom(tile_id: u64) -> u8 {
    // first_tile_id(z) <= id means 4^z <= 3 id + 1
    ((63 - (3 * tile_id + 1).leading_zeros()) / 2) as u8
}

pub fn tile_id_to_zxy(tile_id: u64) -> (u8, u32, u32) {
    let z = tile_id_zoom(tile_id);
    let (x, y) = hilbert_to_xy(z, tile_id - first_tile_id(z));
    (z, x, y)
}

/// The tile at position `d` along zoom `z`'s Hilbert curve
pub fn hilbert_to_xy(z: u8, d: u64) -> (u32, u32) {
    let (mut x, mut y) = (0u64, 0u64);
    for a in 0..z as u32 {
        let s = 1u64 << a;
        let rx = (d >> (2 * a + 1)) & 1;
        let ry = ((d >> (2 * a)) & 1) ^ rx;
        if ry == 0 {
            if rx == 1 {
                x = s - 1 - x;
                y = s - 1 - y;
            }
            std::mem::swap(&mut x, &mut y);
        }
        x += s * rx;
        y += s * ry;
    }
    (x as u32, y as u32)
}

/// A directory entry: a tile (or `run_length` tiles with the same content),
/// or with a run length of 0, a directory further down
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Entry {
    pub tile_id: u64,
    pub offset: u64,
    pub length: u64,
    pub run_length: u64,
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn varint_len(value: u64) -> usize {
    (64 - (value | 1).leading_zeros() as usize).div_ceil(7)
}

/// A directory as PMTiles stores it, before compression
pub fn serialize_directory(entries: &[Entry]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + entries.len() * 8);
    write_varint(&mut out, entries.len() as u64);
    let mut last_id = 0;
    for entry in entries {
        write_varint(&mut out, entry.tile_id - last_id);
        last_id = entry.tile_id;
    }
    for entry in entries {
        write_varint(&mut out, entry.run_length);
    }
    for entry in entries {
        write_varint(&mut out, entry.length);
    }
    for (i, entry) in entries.iter().enumerate() {
        // 0 says "right after the entry before"
        let follows = i > 0 && entry.offset == entries[i - 1].offset + entries[i - 1].length;
        write_varint(&mut out, if follows { 0 } else { entry.offset + 1 });
    }
    out
}

/// The most bytes a directory of `entries` entries serializes to, given the
/// largest values its entries can have
fn directory_len_bound(
    entries: u64,
    max_tile_id: u64,
    max_id_step: u64,
    run_length: u64,
    max_length: u64,
    max_offset: u64,
) -> usize {
    let n = entries as usize;
    varint_len(entries)
        + varint_len(max_tile_id)
        + (n - 1) * varint_len(max_id_step)
        + n * varint_len(run_length)
        + n * varint_len(max_length)
        + n * varint_len(max_offset + 1)
}

fn gzip(raw: &[u8]) -> Vec<u8> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(raw).expect("writing to a Vec");
    encoder.finish().expect("writing to a Vec")
}

// A gzip member's header with an extra field of one subfield, and its trailer
const GZIP_PADDED_OVERHEAD: usize = 10 + 2 + 4 + 8;

/// `raw` as deflate's stored blocks: 5 bytes more than the data per 64KiB
fn deflate_stored(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(deflate_stored_len(raw.len()));
    let mut chunks = raw.chunks(0xffff).peekable();
    if chunks.peek().is_none() {
        out.extend_from_slice(&[1, 0, 0, 0xff, 0xff]);
    }
    while let Some(chunk) = chunks.next() {
        out.push(chunks.peek().is_none() as u8);
        out.extend_from_slice(&(chunk.len() as u16).to_le_bytes());
        out.extend_from_slice(&(!(chunk.len() as u16)).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    out
}

fn deflate_stored_len(raw_len: usize) -> usize {
    raw_len + 5 * raw_len.div_ceil(0xffff).max(1)
}

/// The length `gzip_padded` can always pad a `raw_len` byte input to
fn gzip_padded_bound(raw_len: usize) -> usize {
    GZIP_PADDED_OVERHEAD + deflate_stored_len(raw_len)
}

/// `raw` as a gzip member of exactly `len` bytes, at least
/// `gzip_padded_bound` of its length. The padding is a subfield of the
/// header's extra field (RFC 1952), which decompressors skip.
fn gzip_padded(raw: &[u8], len: usize) -> Vec<u8> {
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(raw).expect("writing to a Vec");
    let mut deflated = encoder.finish().expect("writing to a Vec");
    // Stored when that's shorter, or when what's saved would be more padding
    // than an extra field holds
    let stored_len = deflate_stored_len(raw.len());
    if deflated.len() > stored_len
        || len.saturating_sub(GZIP_PADDED_OVERHEAD + deflated.len()) > 0xffff - 4
    {
        deflated = deflate_stored(raw);
    }
    let padding = len
        .checked_sub(GZIP_PADDED_OVERHEAD + deflated.len())
        .expect("directory lengths are bounds");
    let subfield_len = u16::try_from(padding).expect("directories are small");

    let mut out = Vec::with_capacity(len);
    // Deflate, with an extra field, no modification time, unknown OS
    out.extend_from_slice(&[0x1f, 0x8b, 8, 4, 0, 0, 0, 0, 0, 0xff]);
    out.extend_from_slice(&(subfield_len + 4).to_le_bytes());
    out.extend_from_slice(b"pd");
    out.extend_from_slice(&subfield_len.to_le_bytes());
    out.resize(out.len() + padding, 0);
    out.extend_from_slice(&deflated);
    let mut crc = flate2::Crc::new();
    crc.update(raw);
    out.extend_from_slice(&crc.sum().to_le_bytes());
    out.extend_from_slice(&(raw.len() as u32).to_le_bytes());
    debug_assert_eq!(out.len(), len);
    out
}

/// The directories of one level of one zoom: `count` of them, each `length`
/// bytes, `spacing` bytes apart from `offset` (in the file), each covering
/// `span` tile IDs
#[derive(Clone, Debug)]
struct Level {
    offset: u64,
    spacing: u64,
    length: u64,
    count: u64,
    span: u64,
}

#[derive(Clone, Debug)]
struct ZoomLayout {
    z: u8,
    first_id: u64,
    /// A block is 4^`block_shift` tiles: those of a tile `block_shift` zooms up
    block_shift: u8,
    /// From the level the root points to, down to the block directories
    levels: Vec<Level>,
}

/// What the header says of the tiles
#[derive(Clone, Debug)]
pub struct Description {
    pub min_zoom: u8,
    pub max_zoom: u8,
    /// West, south, east, north, in degrees
    pub bounds: [f64; 4],
    /// The archive's JSON metadata, with its `vector_layers`
    pub metadata: serde_json::Value,
}

/// Part of the file a byte range covers
#[derive(Debug, PartialEq)]
pub enum Segment {
    /// Bytes known without reading any data: the header, the root, the
    /// metadata, a directory that points to directories, the empty tile
    Bytes(Bytes),
    /// Nothing is here
    Zeros(usize),
    /// `len` bytes from `skip` of the directory of block `block` of zoom `z`
    BlockDirectory {
        z: u8,
        block: u64,
        skip: usize,
        len: usize,
    },
    /// `len` bytes from `skip` of a tile's slot: the tile, then zeros
    Tile {
        tile_id: u64,
        skip: usize,
        len: usize,
    },
}

impl Segment {
    pub fn len(&self) -> usize {
        match self {
            Segment::Bytes(bytes) => bytes.len(),
            Segment::Zeros(len)
            | Segment::BlockDirectory { len, .. }
            | Segment::Tile { len, .. } => *len,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether answering it reads source data
    pub fn is_built(&self) -> bool {
        matches!(self, Segment::BlockDirectory { .. } | Segment::Tile { .. })
    }
}

/// Where everything is in an archive of some zoom levels
#[derive(Clone, Debug)]
pub struct Layout {
    pub min_zoom: u8,
    pub max_zoom: u8,
    zooms: Vec<ZoomLayout>,
    /// The header, the root directory and the metadata: the start of the file
    prefix: Bytes,
    leaf_offset: u64,
    tile_offset: u64,
    total: u64,
}

impl Layout {
    pub fn new(description: &Description) -> Result<Layout, String> {
        let (min_zoom, max_zoom) = (description.min_zoom, description.max_zoom);
        if !(min_zoom <= max_zoom && max_zoom <= MAX_ZOOM) {
            return Err(format!(
                "Zooms must satisfy min {min_zoom} <= max {max_zoom} <= {MAX_ZOOM}"
            ));
        }
        let first_id = first_tile_id(min_zoom);
        let tile_count = first_tile_id(max_zoom + 1) - first_id;
        // Slot 0 is the empty tile's
        let tile_data_len = (tile_count + 1) * TILE_SLOT;

        // Directories go bottom up, since each level's length depends on
        // where the level under it is. Offsets are in the leaf section.
        let mut cursor = 0u64;
        let mut zooms = vec![];
        for z in min_zoom..=max_zoom {
            let block_shift = z.saturating_sub(max_zoom.saturating_sub(MAX_BLOCK_SHIFT));
            let block_span = 1u64 << (2 * block_shift as u32);
            // Blocks are the tiles of this zoom's tiles
            let block_zoom = (z - block_shift) as u32;
            let zoom_first_id = first_tile_id(z);
            let last_id = first_tile_id(z + 1) - 1;

            cursor = cursor.next_multiple_of(BLOCK_DIRECTORY_SPACING);
            let mut levels = vec![Level {
                offset: cursor,
                spacing: BLOCK_DIRECTORY_SPACING,
                length: gzip_padded_bound(directory_len_bound(
                    block_span,
                    last_id,
                    block_span - 1,
                    1,
                    TILE_SLOT,
                    tile_data_len,
                )) as u64,
                count: 1 << (2 * block_zoom),
                span: block_span,
            }];
            cursor += levels[0].count * BLOCK_DIRECTORY_SPACING;

            // Up to two levels above them, each directory pointing to FANOUT
            // of the level below: clients follow at most three directories
            // under the root
            let levels_above = block_zoom.saturating_sub(4).div_ceil(4).min(2);
            for _ in 0..levels_above {
                let below = levels.last().expect("the block level");
                let length = gzip_padded_bound(directory_len_bound(
                    FANOUT,
                    last_id,
                    below.span,
                    0,
                    below.length,
                    below.offset + (below.count - 1) * below.spacing,
                )) as u64;
                let level = Level {
                    offset: cursor,
                    spacing: length,
                    length,
                    count: below.count / FANOUT,
                    span: below.span * FANOUT,
                };
                cursor += level.count * level.spacing;
                levels.push(level);
            }
            levels.reverse();
            zooms.push(ZoomLayout {
                z,
                first_id: zoom_first_id,
                block_shift,
                levels,
            });
        }
        let leaf_len = cursor;

        let root: Vec<Entry> = zooms
            .iter()
            .flat_map(|zoom| {
                let top = &zoom.levels[0];
                (0..top.count).map(|i| Entry {
                    tile_id: zoom.first_id + i * top.span,
                    offset: top.offset + i * top.spacing,
                    length: top.length,
                    run_length: 0,
                })
            })
            .collect();
        let root = gzip(&serialize_directory(&root));
        if HEADER_LEN + root.len() > FIRST_READ_LEN {
            return Err(format!(
                "The root directory for zooms {min_zoom} to {max_zoom} is {} bytes, more than \
                 fits at the start of a PMTiles archive",
                root.len()
            ));
        }
        let metadata = gzip(description.metadata.to_string().as_bytes());

        let prefix_len = (HEADER_LEN + root.len() + metadata.len()) as u64;
        let leaf_offset = prefix_len.next_multiple_of(BLOCK_DIRECTORY_SPACING);
        let tile_offset = (leaf_offset + leaf_len).next_multiple_of(TILE_SLOT);
        let total = tile_offset + tile_data_len;
        if total >= 1 << 53 {
            return Err(format!(
                "An archive of zooms {min_zoom} to {max_zoom} is too large to address"
            ));
        }
        for zoom in &mut zooms {
            for level in &mut zoom.levels {
                level.offset += leaf_offset;
            }
        }

        let mut prefix = Vec::with_capacity(prefix_len as usize);
        prefix.extend_from_slice(b"PMTiles\x03");
        for value in [
            HEADER_LEN as u64,                // root directory
            root.len() as u64,                //
            (HEADER_LEN + root.len()) as u64, // metadata
            metadata.len() as u64,            //
            leaf_offset,                      // leaf directories
            leaf_len,                         //
            tile_offset,                      // tile data
            tile_data_len,                    //
            0,                                // addressed tiles: unknown
            0,                                // tile entries: unknown
            0,                                // tile contents: unknown
        ] {
            prefix.extend_from_slice(&value.to_le_bytes());
        }
        prefix.extend_from_slice(&[
            0, // not clustered: tiles have gaps between them
            2, // directories and metadata are gzipped
            2, // tiles are gzipped
            1, // tiles are MVT
            min_zoom, max_zoom,
        ]);
        let [west, south, east, north] = description.bounds;
        let e7 = |degrees: f64| ((degrees * 1e7).round() as i32).to_le_bytes();
        for degrees in [west, south, east, north] {
            prefix.extend_from_slice(&e7(degrees));
        }
        prefix.push(min_zoom);
        prefix.extend_from_slice(&e7((west + east) / 2.0));
        prefix.extend_from_slice(&e7((south + north) / 2.0));
        debug_assert_eq!(prefix.len(), HEADER_LEN);
        prefix.extend_from_slice(&root);
        prefix.extend_from_slice(&metadata);

        Ok(Layout {
            min_zoom,
            max_zoom,
            zooms,
            prefix: prefix.into(),
            leaf_offset,
            tile_offset,
            total,
        })
    }

    /// The file's length
    pub fn total_len(&self) -> u64 {
        self.total
    }

    fn zoom(&self, z: u8) -> Option<&ZoomLayout> {
        self.zooms.get(z.checked_sub(self.min_zoom)? as usize)
    }

    /// A tile's block: its zoom, and the block's number in it
    pub fn tile_block(&self, tile_id: u64) -> Option<(u8, u64)> {
        let zoom = self.zoom(tile_id_zoom(tile_id))?;
        Some((
            zoom.z,
            (tile_id - zoom.first_id) >> (2 * zoom.block_shift as u32),
        ))
    }

    /// The IDs of a block's tiles
    pub fn block_tile_ids(&self, z: u8, block: u64) -> Option<std::ops::Range<u64>> {
        let zoom = self.zoom(z)?;
        let shift = 2 * zoom.block_shift as u32;
        (block < zoom.levels.last()?.count).then(|| {
            let first = zoom.first_id + (block << shift);
            first..first + (1 << shift)
        })
    }

    /// Where a tile's slot starts in the tile data section
    fn tile_slot_offset(&self, tile_id: u64) -> u64 {
        (tile_id - first_tile_id(self.min_zoom) + 1) * TILE_SLOT
    }

    /// A block's directory, given its tiles that aren't empty, by ID, with
    /// their lengths
    pub fn block_directory(&self, z: u8, block: u64, tiles: &[(u64, usize)]) -> Option<Vec<u8>> {
        let ids = self.block_tile_ids(z, block)?;
        let level = self.zoom(z)?.levels.last()?;
        let mut entries: Vec<Entry> = tiles
            .iter()
            .map(|&(tile_id, length)| Entry {
                tile_id,
                offset: self.tile_slot_offset(tile_id),
                length: length as u64,
                run_length: 1,
            })
            .collect();
        if entries.is_empty() {
            entries.push(Entry {
                tile_id: ids.start,
                offset: 0,
                length: EMPTY_TILE.len() as u64,
                run_length: 1,
            });
        }
        debug_assert!(entries.iter().all(|e| ids.contains(&e.tile_id)));
        debug_assert!(entries.iter().all(|e| e.length <= TILE_SLOT));
        Some(gzip_padded(
            &serialize_directory(&entries),
            level.length as usize,
        ))
    }

    /// Directory `index` of a level above the block directories
    fn directory(&self, zoom: &ZoomLayout, level: usize, index: u64) -> Vec<u8> {
        let below = &zoom.levels[level + 1];
        let entries: Vec<Entry> = (index * FANOUT..(index + 1) * FANOUT)
            .map(|i| Entry {
                tile_id: zoom.first_id + i * below.span,
                offset: below.offset - self.leaf_offset + i * below.spacing,
                length: below.length,
                run_length: 0,
            })
            .collect();
        gzip_padded(
            &serialize_directory(&entries),
            zoom.levels[level].length as usize,
        )
    }

    /// The level whose directories' slots hold `position`, or else where the
    /// next one starts
    fn level_at(&self, position: u64) -> Result<(&ZoomLayout, usize), u64> {
        let mut next = self.tile_offset;
        for zoom in &self.zooms {
            for (i, level) in zoom.levels.iter().enumerate() {
                let end = level.offset + level.count * level.spacing;
                if (level.offset..end).contains(&position) {
                    return Ok((zoom, i));
                }
                if level.offset > position {
                    next = next.min(level.offset);
                }
            }
        }
        Err(next)
    }

    /// What `len` bytes from `start` are made of, in order. Stops early,
    /// short of `len`, before the range would have more than `max_built`
    /// parts that read source data, so one request can't ask for many
    /// blocks' worth of work.
    pub fn segments(&self, start: u64, len: u64, max_built: usize) -> Vec<Segment> {
        let end = start.saturating_add(len).min(self.total);
        let mut segments = vec![];
        let mut built = 0;
        let mut position = start;
        while position < end {
            let left = end - position;
            let prefix_len = self.prefix.len() as u64;
            let segment = if position < prefix_len {
                let to = (position + left).min(prefix_len);
                Segment::Bytes(self.prefix.slice(position as usize..to as usize))
            } else if position < self.leaf_offset {
                Segment::Zeros(left.min(self.leaf_offset - position) as usize)
            } else if position < self.tile_offset {
                match self.level_at(position) {
                    Err(next) => Segment::Zeros(left.min(next - position) as usize),
                    Ok((zoom, level_index)) => {
                        let level = &zoom.levels[level_index];
                        let index = (position - level.offset) / level.spacing;
                        let skip = (position - level.offset) % level.spacing;
                        if skip >= level.length {
                            Segment::Zeros(left.min(level.spacing - skip) as usize)
                        } else {
                            let len = left.min(level.length - skip) as usize;
                            let skip = skip as usize;
                            if level_index + 1 == zoom.levels.len() {
                                Segment::BlockDirectory {
                                    z: zoom.z,
                                    block: index,
                                    skip,
                                    len,
                                }
                            } else {
                                let directory = self.directory(zoom, level_index, index);
                                Segment::Bytes(Bytes::from(directory).slice(skip..skip + len))
                            }
                        }
                    }
                }
            } else {
                let slot = (position - self.tile_offset) / TILE_SLOT;
                let skip = (position - self.tile_offset) % TILE_SLOT;
                let len = left.min(TILE_SLOT - skip) as usize;
                let skip = skip as usize;
                if slot > 0 {
                    Segment::Tile {
                        tile_id: first_tile_id(self.min_zoom) + slot - 1,
                        skip,
                        len,
                    }
                } else if skip < EMPTY_TILE.len() {
                    let to = (skip + len).min(EMPTY_TILE.len());
                    Segment::Bytes(Bytes::from_static(&EMPTY_TILE[skip..to]))
                } else {
                    Segment::Zeros(len)
                }
            };
            if segment.is_built() {
                if built == max_built {
                    break;
                }
                built += 1;
            }
            position += segment.len() as u64;
            segments.push(segment);
        }
        segments
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::io::Read;

    pub(crate) fn gunzip(bytes: &[u8]) -> Vec<u8> {
        let mut out = vec![];
        flate2::read::GzDecoder::new(bytes)
            .read_to_end(&mut out)
            .expect("valid gzip");
        out
    }

    fn read_varint(bytes: &mut &[u8]) -> u64 {
        let mut value = 0;
        for shift in (0..).step_by(7) {
            let byte = bytes[0];
            *bytes = &bytes[1..];
            value |= ((byte & 0x7f) as u64) << shift;
            if byte < 0x80 {
                break;
            }
        }
        value
    }

    /// As clients read directories
    pub(crate) fn deserialize_directory(mut bytes: &[u8]) -> Vec<Entry> {
        let bytes = &mut bytes;
        let count = read_varint(bytes) as usize;
        let mut entries = vec![];
        let mut last_id = 0;
        for _ in 0..count {
            last_id += read_varint(bytes);
            entries.push(Entry {
                tile_id: last_id,
                offset: 0,
                length: 0,
                run_length: 0,
            });
        }
        for entry in &mut entries {
            entry.run_length = read_varint(bytes);
        }
        for entry in &mut entries {
            entry.length = read_varint(bytes);
        }
        for i in 0..count {
            let value = read_varint(bytes);
            entries[i].offset = match value {
                0 if i > 0 => entries[i - 1].offset + entries[i - 1].length,
                value => value - 1,
            };
        }
        assert!(bytes.is_empty(), "bytes after the directory");
        entries
    }

    /// The header's fields a client needs to find things
    pub(crate) struct Header {
        pub root: (u64, u64),
        pub metadata: (u64, u64),
        pub leaf_offset: u64,
        pub tile_offset: u64,
        pub min_zoom: u8,
        pub max_zoom: u8,
    }

    pub(crate) fn parse_header(bytes: &[u8]) -> Header {
        assert_eq!(&bytes[..8], b"PMTiles\x03");
        let u64_at = |at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        // Gzip inside and out, MVT
        assert_eq!(&bytes[97..100], &[2, 2, 1]);
        Header {
            root: (u64_at(8), u64_at(16)),
            metadata: (u64_at(24), u64_at(32)),
            leaf_offset: u64_at(40),
            tile_offset: u64_at(56),
            min_zoom: bytes[100],
            max_zoom: bytes[101],
        }
    }

    /// The entry a client follows for `tile_id`, as pmtiles' `findTile`
    pub(crate) fn find_tile(entries: &[Entry], tile_id: u64) -> Option<Entry> {
        let after = entries.partition_point(|e| e.tile_id <= tile_id);
        let entry = entries[..after].last()?;
        (entry.run_length == 0 || tile_id - entry.tile_id < entry.run_length).then_some(*entry)
    }

    pub(crate) fn layout(min_zoom: u8, max_zoom: u8) -> Layout {
        Layout::new(&Description {
            min_zoom,
            max_zoom,
            bounds: [-180.0, -85.0, 180.0, 85.0],
            metadata: serde_json::json!({ "vector_layers": [] }),
        })
        .unwrap()
    }

    /// The bytes of a range, with nothing built: no block has tiles
    fn read(layout: &Layout, start: u64, len: u64) -> Vec<u8> {
        let mut out = vec![];
        for segment in layout.segments(start, len, usize::MAX) {
            match segment {
                Segment::Bytes(bytes) => out.extend_from_slice(&bytes),
                Segment::Zeros(len) => out.resize(out.len() + len, 0),
                Segment::BlockDirectory {
                    z,
                    block,
                    skip,
                    len,
                } => {
                    let directory = layout.block_directory(z, block, &[]).unwrap();
                    out.extend_from_slice(&directory[skip..skip + len]);
                }
                Segment::Tile { len, .. } => out.resize(out.len() + len, 0),
            }
        }
        out
    }

    #[test]
    fn tile_ids_follow_the_hilbert_curve() {
        // From the pmtiles JavaScript library
        let known = [
            (0, 0, 0, 0),
            (1, 0, 0, 1),
            (1, 0, 1, 2),
            (1, 1, 1, 3),
            (1, 1, 0, 4),
            (2, 0, 0, 5),
            (12, 3423, 1763, 19078479),
            (14, 13683, 7125, 305240563),
            (14, 16383, 16383, 268435455),
            (15, 27367, 14251, 1220962255),
            (13, 0, 8191, 44739242),
        ];
        for (z, x, y, id) in known {
            assert_eq!(zxy_to_tile_id(z, x, y), id, "{z}/{x}/{y}");
            assert_eq!(tile_id_to_zxy(id), (z, x, y), "{id}");
        }
        // A tile's children are consecutive, right where its ID says: what
        // blocks rely on
        for (z, x, y) in [(3, 5, 2), (10, 853, 440), (12, 3423, 1763)] {
            let d = zxy_to_tile_id(z, x, y) - first_tile_id(z);
            let mut children: Vec<u64> = (0..16)
                .map(|i| zxy_to_tile_id(z + 2, x * 4 + i % 4, y * 4 + i / 4) - first_tile_id(z + 2))
                .collect();
            children.sort();
            assert_eq!(children, (d * 16..d * 16 + 16).collect::<Vec<_>>());
            assert_eq!(hilbert_to_xy(z, d), (x, y));
        }
    }

    #[test]
    fn directories_round_trip() {
        let entries = [
            Entry {
                tile_id: 5,
                offset: 0,
                length: 20,
                run_length: 1,
            },
            Entry {
                tile_id: 6,
                offset: 20,
                length: 300,
                run_length: 3,
            },
            Entry {
                tile_id: 1 << 31,
                offset: (1 << 52) + 7,
                length: TILE_SLOT,
                run_length: 0,
            },
        ];
        let bytes = serialize_directory(&entries);
        assert_eq!(deserialize_directory(&bytes), entries);
        assert!(
            bytes.len() <= directory_len_bound(3, 1 << 31, 1 << 31, 3, TILE_SLOT, (1 << 52) + 7)
        );
        for value in [0, 1, 127, 128, 16383, 16384, u64::MAX] {
            let mut out = vec![];
            write_varint(&mut out, value);
            assert_eq!(out.len(), varint_len(value), "{value}");
        }
    }

    #[test]
    fn padded_gzip_is_gzip_of_the_asked_length() {
        // Compressible, incompressible, empty, and past one stored block
        let noise: Vec<u8> = (0..70_000u32)
            .map(|i| (i.wrapping_mul(2654435761) >> 24) as u8)
            .collect();
        for raw in [&[7u8; 5000][..], &noise[..300], &[], &noise] {
            let bound = gzip_padded_bound(raw.len());
            for len in [bound, bound + 1, bound + 1000] {
                let padded = gzip_padded(raw, len);
                assert_eq!(padded.len(), len);
                assert_eq!(gunzip(&padded), raw);
            }
        }
        assert_eq!(gunzip(&EMPTY_TILE), b"");
    }

    #[test]
    fn every_tile_is_found_through_the_directories() {
        for (min_zoom, max_zoom) in [(12, 14), (0, 3), (10, 15), (14, 14), (5, 9), (0, 15)] {
            let layout = layout(min_zoom, max_zoom);
            let first = read(&layout, 0, FIRST_READ_LEN as u64);
            let header = parse_header(&first);
            assert_eq!((header.min_zoom, header.max_zoom), (min_zoom, max_zoom));
            assert!(header.root.0 + header.root.1 <= FIRST_READ_LEN as u64);
            let (at, len) = (header.metadata.0 as usize, header.metadata.1 as usize);
            let metadata: serde_json::Value =
                serde_json::from_slice(&gunzip(&first[at..at + len])).unwrap();
            assert!(metadata["vector_layers"].is_array());

            for z in min_zoom..=max_zoom {
                let last = (1u32 << z) - 1;
                for (x, y) in [(0, 0), (last, last), (last / 3, last / 2), (last, 0)] {
                    let tile_id = zxy_to_tile_id(z, x, y);
                    // As a client does: at most three directories under the root
                    let (mut at, mut len) = header.root;
                    let mut depth = 0;
                    let entry = loop {
                        let directory = deserialize_directory(&gunzip(&read(&layout, at, len)));
                        assert!(!directory.is_empty());
                        // A block's directory: no block has tiles here, so
                        // it lists its first, as the empty tile
                        if directory[0].run_length > 0 {
                            assert_eq!(directory.len(), 1);
                            break directory[0];
                        }
                        let entry = find_tile(&directory, tile_id)
                            .unwrap_or_else(|| panic!("{z}/{x}/{y} at depth {depth}"));
                        (at, len) = (header.leaf_offset + entry.offset, entry.length);
                        depth += 1;
                        assert!(depth <= 3, "{z}/{x}/{y} is too deep");
                    };
                    let (zoom, block) = layout.tile_block(tile_id).unwrap();
                    assert_eq!(zoom, z);
                    let ids = layout.block_tile_ids(z, block).unwrap();
                    assert!(ids.contains(&tile_id));
                    assert_eq!(entry.tile_id, ids.start);
                    let tile = read(&layout, header.tile_offset + entry.offset, entry.length);
                    assert_eq!(tile, EMPTY_TILE);
                }
            }
        }
    }

    #[test]
    fn blocks_are_the_tiles_of_a_tile_two_zooms_above_the_deepest() {
        let layout = layout(11, 14);
        let blocks = |z: u8| {
            let (x, y) = (13683 >> (14 - z), 7125 >> (14 - z));
            let (_, block) = layout.tile_block(zxy_to_tile_id(z, x, y)).unwrap();
            layout.block_tile_ids(z, block).unwrap()
        };
        assert_eq!(blocks(14).count(), 16);
        assert_eq!(blocks(13).count(), 4);
        assert_eq!(blocks(12).count(), 1);
        assert_eq!(blocks(11).count(), 1);
        // The 16 are the tiles of one zoom 12 tile
        let parents: std::collections::BTreeSet<_> = blocks(14)
            .map(|id| {
                let (_, x, y) = tile_id_to_zxy(id);
                (x >> 2, y >> 2)
            })
            .collect();
        assert_eq!(parents.into_iter().collect::<Vec<_>>(), [(3420, 1781)]);

        assert_eq!(layout.tile_block(zxy_to_tile_id(10, 0, 0)), None);
        assert_eq!(layout.tile_block(zxy_to_tile_id(15, 0, 0)), None);
        assert_eq!(layout.block_tile_ids(14, 1 << 24), None);
    }

    #[test]
    fn block_directories_list_their_tiles_at_their_slots() {
        let layout = layout(12, 14);
        let tile_id = zxy_to_tile_id(14, 13683, 7125);
        let (z, block) = layout.tile_block(tile_id).unwrap();
        let ids = layout.block_tile_ids(z, block).unwrap();
        // The largest tiles there can be, in every slot of the last block
        let last_block = (1u64 << 24) - 1;
        let last_ids = layout.block_tile_ids(14, last_block).unwrap();
        let full: Vec<_> = last_ids.map(|id| (id, TILE_SLOT as usize)).collect();
        let full_directory = layout.block_directory(14, last_block, &full).unwrap();
        let some = [(ids.start + 3, 1234), (tile_id, 99_999)];
        let directory = layout.block_directory(z, block, &some).unwrap();
        // Every directory of a level is the same length, whatever is in it
        assert_eq!(directory.len(), full_directory.len());
        assert_eq!(
            deserialize_directory(&gunzip(&full_directory)).len(),
            full.len()
        );

        let entries = deserialize_directory(&gunzip(&directory));
        assert_eq!(entries.len(), 2);
        assert_eq!(find_tile(&entries, ids.start), None);
        let entry = find_tile(&entries, tile_id).unwrap();
        assert_eq!((entry.length, entry.run_length), (99_999, 1));

        // The entry's range is the tile's slot, and no other's
        let header = parse_header(&read(&layout, 0, HEADER_LEN as u64));
        let segments = layout.segments(header.tile_offset + entry.offset, entry.length, 1);
        assert_eq!(
            segments,
            [Segment::Tile {
                tile_id,
                skip: 0,
                len: 99_999
            }]
        );
    }

    #[test]
    fn ranges_are_cut_at_what_they_cross() {
        let layout = layout(12, 14);
        let total = layout.total_len();
        assert!(total < 1 << 53);
        let lens = |segments: &[Segment]| segments.iter().map(Segment::len).sum::<usize>() as u64;

        // Past the end, there's nothing; up to it, the last tile's slot
        assert!(layout.segments(total, 10, 8).is_empty());
        let last = layout.segments(total - 10, 100, 8);
        assert_eq!(lens(&last), 10);
        assert!(matches!(last[0], Segment::Tile { tile_id, .. }
            if tile_id == first_tile_id(15) - 1));

        // A range over many tiles' slots stops at as many as it may build
        let header = parse_header(&read(&layout, 0, HEADER_LEN as u64));
        let across = layout.segments(header.tile_offset + TILE_SLOT - 5, 10 * TILE_SLOT, 2);
        assert_eq!(across.len(), 3);
        assert_eq!(across[0], Segment::Zeros(5));
        assert_eq!(lens(&across), 5 + 2 * TILE_SLOT);

        // A chunk a fixed-size reader would read around a block directory
        // holds that directory alone
        let tile_id = zxy_to_tile_id(14, 13683, 7125);
        let (z, block) = layout.tile_block(tile_id).unwrap();
        let level = layout.zoom(z).unwrap().levels.last().unwrap();
        let at = level.offset + block * level.spacing;
        assert_eq!(at % 16_384, 0);
        let chunk = layout.segments(at, 16_384, usize::MAX);
        let built: Vec<_> = chunk.iter().filter(|s| s.is_built()).collect();
        assert_eq!(
            built,
            [&Segment::BlockDirectory {
                z,
                block,
                skip: 0,
                len: level.length as usize
            }]
        );
        assert_eq!(lens(&chunk), 16_384);

        // Reading in pieces gives the same bytes as reading at once
        let whole = read(&layout, 0, 200_000);
        let mut pieces = vec![];
        for start in (0..200_000).step_by(7_001) {
            pieces.extend(read(&layout, start, 7_001.min(200_000 - start)));
        }
        assert_eq!(whole, pieces);
    }

    /// CloudFront, when it caches, asks for the aligned 1MiB chunk around the
    /// range it was asked for, and never answers if it gets less
    #[test]
    fn a_cdns_chunks_are_answered_in_full() {
        const CHUNK: u64 = 1 << 20;
        let max_built = crate::vector_tiles::MAX_BUILT_PER_REQUEST;
        for (min_zoom, max_zoom) in [(12, 14), (0, 3), (10, 15), (14, 14), (5, 9), (0, 15)] {
            let layout = layout(min_zoom, max_zoom);
            // The start of the file, one chunk of the directories above the
            // blocks', and the ends and middle of each zoom's block
            // directories and of the tiles
            let mut positions = vec![0, layout.zooms[0].levels[0].offset];
            positions.extend([layout.tile_offset, layout.total - 1]);
            positions.push(layout.tile_offset + (layout.total - layout.tile_offset) / 2);
            for zoom in &layout.zooms {
                let blocks = zoom.levels.last().unwrap();
                for index in [0, blocks.count / 2, blocks.count - 1] {
                    positions.push(blocks.offset + index * blocks.spacing);
                }
            }
            for position in positions {
                let start = position / CHUNK * CHUNK;
                let segments = layout.segments(start, CHUNK, max_built);
                let len: usize = segments.iter().map(Segment::len).sum();
                assert_eq!(len as u64, CHUNK, "{min_zoom}-{max_zoom} at {start}");
                // One block's work, for one directory or tile
                let built = segments.iter().filter(|s| s.is_built()).count();
                assert!(built <= 1, "{min_zoom}-{max_zoom} at {start}: {built}");
            }
        }
    }

    #[test]
    fn zooms_are_checked() {
        let description = |min_zoom, max_zoom| Description {
            min_zoom,
            max_zoom,
            bounds: [0.0; 4],
            metadata: serde_json::json!({}),
        };
        assert!(Layout::new(&description(3, 2)).is_err());
        assert!(Layout::new(&description(0, 16)).is_err());
        // Every range of zooms has a root that fits, and tiles within reach
        for max_zoom in 0..=MAX_ZOOM {
            for min_zoom in 0..=max_zoom {
                let layout = Layout::new(&description(min_zoom, max_zoom)).unwrap();
                for zoom in &layout.zooms {
                    assert!(zoom.levels.len() <= 3);
                }
            }
        }
    }
}
