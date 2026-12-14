//! Mapbox Vector Tiles, cut from parsed source tiles.
//!
//! A tile takes the features of the source tiles that reach into it, clipped
//! to the tile and a buffer around it, in the tile's integer coordinates. A
//! feature is whole in one source tile, so no tile gets it twice.
//!
//! The same source and tile always give the same bytes: PMTiles directories
//! say how long each tile is, and a tile built again must still be that long.

use crate::vector_source::{Bbox, FastMap, GeometryKind, PropValue, SourceCell, SourceFeature};

/// A tile is this many units wide and tall
pub const EXTENT: u32 = 4096;
/// Features are kept this many units past a tile's edges, so that outlines
/// and line ends drawn across an edge match the next tile's
pub const BUFFER: u32 = 64;

const MOVE_TO: u32 = 1;
const LINE_TO: u32 = 2;
const CLOSE_PATH: u32 = 7;

/// The part of the Web Mercator world tile `z`/`x`/`y` draws, with its buffer
pub fn tile_bounds(z: u8, x: u32, y: u32) -> Bbox {
    let size = 1.0 / (1u64 << z) as f64;
    let buffer = size * BUFFER as f64 / EXTENT as f64;
    Bbox {
        min: [x as f64 * size - buffer, y as f64 * size - buffer],
        max: [
            (x + 1) as f64 * size + buffer,
            (y + 1) as f64 * size + buffer,
        ],
    }
}

fn write_varint(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

/// A length-delimited protobuf field
fn write_bytes_field(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    write_varint(out, (field << 3 | 2) as u64);
    write_varint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

fn write_varint_field(out: &mut Vec<u8>, field: u32, value: u64) {
    write_varint(out, (field << 3) as u64);
    write_varint(out, value);
}

fn zigzag(value: i64) -> u64 {
    ((value << 1) ^ (value >> 63)) as u64
}

fn write_value(out: &mut Vec<u8>, value: &PropValue) {
    match value {
        PropValue::String(s) => write_bytes_field(out, 1, s.as_bytes()),
        // As a float where that's exact, half the bytes
        PropValue::Double(v) if (*v as f32) as f64 == *v => {
            out.push(2 << 3 | 5);
            out.extend_from_slice(&(*v as f32).to_le_bytes());
        }
        PropValue::Double(v) => {
            out.push(3 << 3 | 1);
            out.extend_from_slice(&v.to_le_bytes());
        }
        PropValue::UInt(v) => write_varint_field(out, 5, *v),
        PropValue::Int(v) => write_varint_field(out, 6, zigzag(*v)),
        PropValue::Bool(v) => write_varint_field(out, 7, *v as u64),
    }
}

/// A property value as a hashable key: doubles by their bits
#[derive(PartialEq, Eq, Hash)]
enum ValueKey<'a> {
    String(&'a str),
    Int(i64),
    UInt(u64),
    Double(u64),
    Bool(bool),
}

impl<'a> From<&'a PropValue> for ValueKey<'a> {
    fn from(value: &'a PropValue) -> Self {
        match value {
            PropValue::String(s) => ValueKey::String(s),
            PropValue::Int(v) => ValueKey::Int(*v),
            PropValue::UInt(v) => ValueKey::UInt(*v),
            PropValue::Double(v) => ValueKey::Double(v.to_bits()),
            PropValue::Bool(v) => ValueKey::Bool(*v),
        }
    }
}

/// A feature's geometry as it's written: commands and their coordinates,
/// each relative to the point before
#[derive(Default)]
struct Commands {
    out: Vec<u32>,
    cursor: [i32; 2],
}

impl Commands {
    fn clear(&mut self) {
        self.out.clear();
        self.cursor = [0, 0];
    }

    fn command(&mut self, id: u32, count: usize) {
        self.out.push(id | (count as u32) << 3);
    }

    fn point(&mut self, point: [i32; 2]) {
        for axis in 0..2 {
            let delta = point[axis] - self.cursor[axis];
            self.out.push(((delta << 1) ^ (delta >> 31)) as u32);
        }
        self.cursor = point;
    }

    fn points(&mut self, points: &[[i32; 2]]) {
        self.command(MOVE_TO, points.len());
        for &point in points {
            self.point(point);
        }
    }

    fn line(&mut self, points: &[[i32; 2]]) {
        self.command(MOVE_TO, 1);
        self.point(points[0]);
        self.command(LINE_TO, points.len() - 1);
        for &point in &points[1..] {
            self.point(point);
        }
    }

    fn ring(&mut self, points: &[[i32; 2]]) {
        self.line(points);
        self.command(CLOSE_PATH, 1);
    }
}

/// Twice a ring's area in tile coordinates, y down: positive for the way
/// outer rings go
fn ring_area2(ring: &[[i32; 2]]) -> i64 {
    let mut area = 0i64;
    for (i, a) in ring.iter().enumerate() {
        let b = ring[(i + 1) % ring.len()];
        area += a[0] as i64 * b[1] as i64 - b[0] as i64 * a[1] as i64;
    }
    area
}

/// The part of segment `a`-`b` inside `bounds` (Liang-Barsky)
pub(crate) fn clip_segment(
    a: [f64; 2],
    b: [f64; 2],
    bounds: &Bbox,
) -> Option<([f64; 2], [f64; 2])> {
    let (mut t0, mut t1) = (0.0f64, 1.0f64);
    let delta = [b[0] - a[0], b[1] - a[1]];
    for axis in 0..2 {
        // Entering past each lower bound, leaving past each upper
        for (p, q) in [
            (-delta[axis], a[axis] - bounds.min[axis]),
            (delta[axis], bounds.max[axis] - a[axis]),
        ] {
            if p == 0.0 {
                if q < 0.0 {
                    return None;
                }
            } else {
                let t = q / p;
                if p < 0.0 {
                    t0 = t0.max(t);
                } else {
                    t1 = t1.min(t);
                }
            }
        }
    }
    if t0 > t1 {
        return None;
    }
    let at = |t: f64| match t {
        0.0 => a,
        1.0 => b,
        t => [a[0] + t * delta[0], a[1] + t * delta[1]],
    };
    Some((at(t0), at(t1)))
}

/// The parts of a line inside `bounds`, each given to `emit`
pub(crate) fn clip_line(points: &[[f64; 2]], bounds: &Bbox, mut emit: impl FnMut(&[[f64; 2]])) {
    let mut part: Vec<[f64; 2]> = vec![];
    for pair in points.windows(2) {
        let Some((from, to)) = clip_segment(pair[0], pair[1], bounds) else {
            continue;
        };
        if part.last() != Some(&from) {
            if part.len() > 1 {
                emit(&part);
            }
            part.clear();
            part.push(from);
        }
        part.push(to);
    }
    if part.len() > 1 {
        emit(&part);
    }
}

/// The part of a ring inside `bounds` (Sutherland-Hodgman), into `out`,
/// using `scratch` between edges. The ring isn't closed: its last point
/// joins its first.
fn clip_ring(
    ring: &[[f64; 2]],
    bounds: &Bbox,
    out: &mut Vec<[f64; 2]>,
    scratch: &mut Vec<[f64; 2]>,
) {
    out.clear();
    out.extend_from_slice(ring);
    for axis in 0..2 {
        for (bound, keep_above) in [(bounds.min[axis], true), (bounds.max[axis], false)] {
            std::mem::swap(out, scratch);
            out.clear();
            let inside = |p: &[f64; 2]| {
                if keep_above {
                    p[axis] >= bound
                } else {
                    p[axis] <= bound
                }
            };
            for (i, point) in scratch.iter().enumerate() {
                let before = &scratch[(i + scratch.len() - 1) % scratch.len()];
                if inside(point) != inside(before) {
                    let t = (bound - before[axis]) / (point[axis] - before[axis]);
                    let mut crossing = [
                        before[0] + t * (point[0] - before[0]),
                        before[1] + t * (point[1] - before[1]),
                    ];
                    crossing[axis] = bound;
                    out.push(crossing);
                }
                if inside(point) {
                    out.push(*point);
                }
            }
        }
    }
}

/// A run of a tile's points: a feature's points, a line, or a ring
#[derive(Clone, Copy)]
struct OutPart {
    end: u32,
    /// An outer ring: the rings after it, up to the next, are its holes
    exterior: bool,
}

/// Features that are one feature in the tile: of one kind, with the same id
/// and the same properties
struct Group {
    kind: GeometryKind,
    id: Option<u64>,
    /// Its tags as written, a range of the tile's tag bytes
    tags: (u32, u32),
    fragments: u32,
}

/// What one source feature gave its group: a range of the tile's parts
#[derive(Clone, Copy)]
struct Fragment {
    group: u32,
    parts: (u32, u32),
}

/// Where a point is along a Z-order curve over the tile and its buffer:
/// points near each other are mostly near each other along it
fn z_order(point: [i32; 2]) -> u32 {
    let spread = |v: i32| {
        let mut v = (v + BUFFER as i32).clamp(0, 0xffff) as u32;
        v = (v | v << 8) & 0x00ff_00ff;
        v = (v | v << 4) & 0x0f0f_0f0f;
        v = (v | v << 2) & 0x3333_3333;
        (v | v << 1) & 0x5555_5555
    };
    spread(point[0]) | spread(point[1]) << 1
}

/// One tile of one layer, built from the source cells given to it.
///
/// Source features that can't be told apart (the same kind, id and
/// properties) become one feature with all their geometry: the triangles of
/// a navmesh with one terrain type, or the pieces of a polygon that its
/// source cells cut it into. A client draws and queries them the same, and
/// handles one feature where it would have handled thousands.
pub struct TileBuilder<'a> {
    layer_name: &'a str,
    /// From fractions of the world to tile units: `(p - origin) * scale`
    origin: [f64; 2],
    scale: f64,
    /// What the tile keeps, in fractions of the world and in tile units
    bounds: Bbox,
    clip: Bbox,
    // What has reached into the tile: every point, in parts, in fragments
    points: Vec<[i32; 2]>,
    parts: Vec<OutPart>,
    fragments: Vec<Fragment>,
    groups: Vec<Group>,
    /// Groups by kind, id and tags, as bytes
    group_index: FastMap<Vec<u8>, u32>,
    tag_bytes: Vec<u8>,
    keys: Vec<u8>,
    key_index: FastMap<&'a str, u32>,
    values: Vec<u8>,
    value_index: FastMap<ValueKey<'a>, u32>,
    // Reused from feature to feature
    scratch_bytes: Vec<u8>,
    local: Vec<[f64; 2]>,
    clipped: Vec<[f64; 2]>,
    scratch: Vec<[f64; 2]>,
    quantized: Vec<[i32; 2]>,
}

impl<'a> TileBuilder<'a> {
    pub fn new(layer_name: &'a str, z: u8, x: u32, y: u32) -> Self {
        let tiles = (1u64 << z) as f64;
        let edge = (EXTENT + BUFFER) as f64;
        TileBuilder {
            layer_name,
            origin: [x as f64 / tiles, y as f64 / tiles],
            scale: tiles * EXTENT as f64,
            bounds: tile_bounds(z, x, y),
            clip: Bbox {
                min: [-(BUFFER as f64); 2],
                max: [edge; 2],
            },
            points: vec![],
            parts: vec![],
            fragments: vec![],
            groups: vec![],
            group_index: FastMap::default(),
            tag_bytes: vec![],
            keys: vec![],
            key_index: FastMap::default(),
            values: vec![],
            value_index: FastMap::default(),
            scratch_bytes: vec![],
            local: vec![],
            clipped: vec![],
            scratch: vec![],
            quantized: vec![],
        }
    }

    /// Add the features of `cell` that reach into the tile. Cells must be
    /// added in the same order for the same tile, every time.
    pub fn add_cell(&mut self, cell: &'a SourceCell) {
        if !cell.bbox.intersects(&self.bounds) {
            return;
        }
        // Where the cell's keys and values are in the tile's, once used
        let mut key_map = vec![u32::MAX; cell.keys.len()];
        let mut value_map = vec![u32::MAX; cell.values.len()];
        // Features with the same properties mostly follow each other, with
        // the same tags in the cell: their group is the one before's
        let mut last: Option<(&SourceFeature, u32)> = None;
        for feature in &cell.features {
            if !feature.bbox.intersects(&self.bounds) {
                continue;
            }
            let first_part = self.parts.len() as u32;
            match feature.kind {
                GeometryKind::Point => self.add_points(cell, feature),
                GeometryKind::Line => self.add_lines(cell, feature),
                GeometryKind::Polygon => self.add_polygons(cell, feature),
            }
            let parts = (first_part, self.parts.len() as u32);
            if parts.0 == parts.1 {
                continue;
            }

            let tags = &cell.tags[feature.tags.0 as usize..feature.tags.1 as usize];
            let group = match last {
                Some((before, group))
                    if before.kind == feature.kind
                        && before.id == feature.id
                        && cell.tags[before.tags.0 as usize..before.tags.1 as usize] == *tags =>
                {
                    group
                }
                _ => {
                    // The group's key: what makes features one feature
                    let mut key = std::mem::take(&mut self.scratch_bytes);
                    key.clear();
                    key.push(feature.kind as u8);
                    match feature.id {
                        Some(id) => write_varint(&mut key, id + 1),
                        None => key.push(0),
                    }
                    let tags_at = key.len();
                    for &[k, v] in tags {
                        let (k, v) = (k as usize, v as usize);
                        if key_map[k] == u32::MAX {
                            key_map[k] = self.key(&cell.keys[k]);
                        }
                        if value_map[v] == u32::MAX {
                            value_map[v] = self.value(&cell.values[v]);
                        }
                        write_varint(&mut key, key_map[k] as u64);
                        write_varint(&mut key, value_map[v] as u64);
                    }
                    let group = match self.group_index.get(key.as_slice()) {
                        Some(&group) => group,
                        None => {
                            let group = self.groups.len() as u32;
                            let tags_start = self.tag_bytes.len() as u32;
                            self.tag_bytes.extend_from_slice(&key[tags_at..]);
                            self.groups.push(Group {
                                kind: feature.kind,
                                id: feature.id,
                                tags: (tags_start, self.tag_bytes.len() as u32),
                                fragments: 0,
                            });
                            self.group_index.insert(key.clone(), group);
                            group
                        }
                    };
                    self.scratch_bytes = key;
                    last = Some((feature, group));
                    group
                }
            };
            self.groups[group as usize].fragments += 1;
            self.fragments.push(Fragment { group, parts });
        }
    }

    fn key(&mut self, key: &'a str) -> u32 {
        let next = self.key_index.len() as u32;
        *self.key_index.entry(key).or_insert_with(|| {
            write_bytes_field(&mut self.keys, 3, key.as_bytes());
            next
        })
    }

    fn value(&mut self, value: &'a PropValue) -> u32 {
        let next = self.value_index.len() as u32;
        let values = &mut self.values;
        *self.value_index.entry(value.into()).or_insert_with(|| {
            let mut encoded = Vec::with_capacity(16);
            write_value(&mut encoded, value);
            write_bytes_field(values, 4, &encoded);
            next
        })
    }

    /// A part's points in tile units, into `self.local`
    fn localize(&mut self, points: &[[f64; 2]]) {
        self.local.clear();
        let (origin, scale) = (self.origin, self.scale);
        self.local.extend(
            points
                .iter()
                .map(|p| [(p[0] - origin[0]) * scale, (p[1] - origin[1]) * scale]),
        );
    }

    /// `points` rounded to the tile's grid, into `quantized`, without points
    /// that land on the one before
    fn quantize(quantized: &mut Vec<[i32; 2]>, points: &[[f64; 2]]) {
        quantized.clear();
        for point in points {
            let point = [point[0].round() as i32, point[1].round() as i32];
            if quantized.last() != Some(&point) {
                quantized.push(point);
            }
        }
    }

    /// Keep `points` as a part of the feature being added
    fn push_part(
        all: &mut Vec<[i32; 2]>,
        parts: &mut Vec<OutPart>,
        points: &[[i32; 2]],
        exterior: bool,
    ) {
        all.extend_from_slice(points);
        parts.push(OutPart {
            end: all.len() as u32,
            exterior,
        });
    }

    fn add_points(&mut self, cell: &SourceCell, feature: &SourceFeature) {
        let before = self.points.len();
        for part in feature.parts.0..feature.parts.1 {
            self.localize(cell.part_coords(part));
            for point in &self.local {
                let inside = (0..2).all(|axis| {
                    self.clip.min[axis] <= point[axis] && point[axis] <= self.clip.max[axis]
                });
                if inside {
                    self.points
                        .push([point[0].round() as i32, point[1].round() as i32]);
                }
            }
        }
        if self.points.len() > before {
            self.parts.push(OutPart {
                end: self.points.len() as u32,
                exterior: false,
            });
        }
    }

    fn add_lines(&mut self, cell: &SourceCell, feature: &SourceFeature) {
        let inside = self.bounds.contains(&feature.bbox);
        for part in feature.parts.0..feature.parts.1 {
            self.localize(cell.part_coords(part));
            let (all, parts, quantized) = (&mut self.points, &mut self.parts, &mut self.quantized);
            let mut emit = |points: &[[f64; 2]]| {
                Self::quantize(quantized, points);
                if quantized.len() > 1 {
                    Self::push_part(all, parts, quantized, false);
                }
            };
            if inside {
                emit(&self.local);
            } else {
                clip_line(&self.local, &self.clip, emit);
            }
        }
    }

    fn add_polygons(&mut self, cell: &SourceCell, feature: &SourceFeature) {
        let inside = self.bounds.contains(&feature.bbox);
        // A polygon whose outer ring is gone has no holes either
        let mut polygon_kept = false;
        for part in feature.parts.0..feature.parts.1 {
            let exterior = cell.parts[part as usize].exterior;
            if !exterior && !polygon_kept {
                continue;
            }
            self.localize(cell.part_coords(part));
            // GeoJSON rings end where they start
            if self.local.len() > 1 && self.local.first() == self.local.last() {
                self.local.pop();
            }
            let ring = if inside {
                &self.local
            } else {
                clip_ring(
                    &self.local,
                    &self.clip,
                    &mut self.clipped,
                    &mut self.scratch,
                );
                &self.clipped
            };
            Self::quantize(&mut self.quantized, ring);
            if self.quantized.len() > 1 && self.quantized.first() == self.quantized.last() {
                self.quantized.pop();
            }
            let area = match self.quantized.len() {
                0..3 => 0,
                _ => ring_area2(&self.quantized),
            };
            if area == 0 {
                polygon_kept &= !exterior;
                continue;
            }
            // Outer rings one way, holes the other, whichever way they came
            if (area > 0) != exterior {
                self.quantized.reverse();
            }
            Self::push_part(&mut self.points, &mut self.parts, &self.quantized, exterior);
            polygon_kept |= exterior;
        }
    }

    /// The points of part `index`
    fn part_points(&self, index: u32) -> &[[i32; 2]] {
        let start = match index {
            0 => 0,
            index => self.parts[index as usize - 1].end,
        };
        &self.points[start as usize..self.parts[index as usize].end as usize]
    }

    /// The tile, or `None` if nothing reached into it
    pub fn finish(self) -> Option<Vec<u8>> {
        if self.fragments.is_empty() {
            return None;
        }
        // Each group's fragments together, in the order they came
        let mut next = Vec::with_capacity(self.groups.len());
        let mut total = 0;
        for group in &self.groups {
            next.push(total);
            total += group.fragments;
        }
        let mut by_group = vec![self.fragments[0]; self.fragments.len()];
        for fragment in &self.fragments {
            let at = &mut next[fragment.group as usize];
            by_group[*at as usize] = *fragment;
            *at += 1;
        }

        let mut features = Vec::with_capacity(self.points.len() * 3 + self.groups.len() * 16);
        let mut commands = Commands::default();
        let mut feature = vec![];
        let mut geometry = vec![];
        // What is drawn as one: a point, a line, or a ring with its holes,
        // as where it starts along the Z-order curve and its parts
        let mut units: Vec<(u32, u32, u32)> = vec![];
        let mut all_points: Vec<[i32; 2]> = vec![];
        let mut first = 0;
        for group in &self.groups {
            let fragments = &by_group[first as usize..(first + group.fragments) as usize];
            first += group.fragments;
            commands.clear();
            if group.kind == GeometryKind::Point {
                all_points.clear();
                for fragment in fragments {
                    for part in fragment.parts.0..fragment.parts.1 {
                        all_points.extend_from_slice(self.part_points(part));
                    }
                }
                // Near each other in the tile, near each other in the
                // feature: short steps from one to the next take fewer bytes
                if fragments.len() > 1 {
                    all_points.sort_by_key(|point| z_order(*point));
                }
                commands.points(&all_points);
            } else {
                units.clear();
                for fragment in fragments {
                    for part in fragment.parts.0..fragment.parts.1 {
                        match units.last_mut() {
                            // A hole, after its ring
                            Some(unit)
                                if group.kind == GeometryKind::Polygon
                                    && !self.parts[part as usize].exterior
                                    && unit.2 == part =>
                            {
                                unit.2 = part + 1
                            }
                            _ => units.push((z_order(self.part_points(part)[0]), part, part + 1)),
                        }
                    }
                }
                if fragments.len() > 1 {
                    units.sort_by_key(|unit| unit.0);
                }
                for &(_, from, to) in &units {
                    for part in from..to {
                        match group.kind {
                            GeometryKind::Polygon => commands.ring(self.part_points(part)),
                            _ => commands.line(self.part_points(part)),
                        }
                    }
                }
            }

            feature.clear();
            if let Some(id) = group.id {
                write_varint_field(&mut feature, 1, id);
            }
            let tags = &self.tag_bytes[group.tags.0 as usize..group.tags.1 as usize];
            write_bytes_field(&mut feature, 2, tags);
            let geometry_type = match group.kind {
                GeometryKind::Point => 1,
                GeometryKind::Line => 2,
                GeometryKind::Polygon => 3,
            };
            write_varint_field(&mut feature, 3, geometry_type);
            geometry.clear();
            for &integer in &commands.out {
                write_varint(&mut geometry, integer as u64);
            }
            write_bytes_field(&mut feature, 4, &geometry);
            write_bytes_field(&mut features, 2, &feature);
        }

        let mut layer =
            Vec::with_capacity(features.len() + self.keys.len() + self.values.len() + 64);
        write_varint_field(&mut layer, 15, 2);
        write_bytes_field(&mut layer, 1, self.layer_name.as_bytes());
        layer.extend_from_slice(&features);
        layer.extend_from_slice(&self.keys);
        layer.extend_from_slice(&self.values);
        write_varint_field(&mut layer, 5, EXTENT as u64);
        let mut tile = Vec::with_capacity(layer.len() + 8);
        write_bytes_field(&mut tile, 3, &layer);
        Some(tile)
    }
}

/// Reading tiles back, to check what was written
#[cfg(test)]
pub(crate) mod decode {
    use super::*;

    #[derive(Debug, PartialEq)]
    pub(crate) struct Feature {
        pub id: Option<u64>,
        pub kind: u64,
        pub properties: Vec<(String, PropValue)>,
        /// Points, lines or rings
        pub parts: Vec<Vec<[i32; 2]>>,
    }

    #[derive(Debug, PartialEq)]
    pub(crate) struct Layer {
        pub name: String,
        pub extent: u64,
        pub features: Vec<Feature>,
    }

    fn varint(bytes: &mut &[u8]) -> u64 {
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

    enum Field<'a> {
        Varint(u64),
        Bytes(&'a [u8]),
    }

    /// A message's fields, in order
    fn fields(mut bytes: &[u8]) -> Vec<(u64, Field<'_>)> {
        let mut fields = vec![];
        while !bytes.is_empty() {
            let key = varint(&mut bytes);
            let field = match key & 7 {
                0 => Field::Varint(varint(&mut bytes)),
                wire @ (1 | 2 | 5) => {
                    let len = match wire {
                        1 => 8,
                        5 => 4,
                        _ => varint(&mut bytes) as usize,
                    };
                    let (value, rest) = bytes.split_at(len);
                    bytes = rest;
                    Field::Bytes(value)
                }
                wire => panic!("wire type {wire}"),
            };
            fields.push((key, field));
        }
        fields
    }

    fn value(bytes: &[u8]) -> PropValue {
        match &fields(bytes)[..] {
            [(0x0a, Field::Bytes(s))] => PropValue::String(String::from_utf8(s.to_vec()).unwrap()),
            [(0x15, Field::Bytes(f))] => {
                PropValue::Double(f32::from_le_bytes((*f).try_into().unwrap()) as f64)
            }
            [(0x19, Field::Bytes(f))] => {
                PropValue::Double(f64::from_le_bytes((*f).try_into().unwrap()))
            }
            [(0x28, Field::Varint(v))] => PropValue::UInt(*v),
            [(0x30, Field::Varint(v))] => PropValue::Int((*v >> 1) as i64 ^ -((*v & 1) as i64)),
            [(0x38, Field::Varint(v))] => PropValue::Bool(*v != 0),
            _ => panic!("not one value"),
        }
    }

    fn geometry(mut bytes: &[u8]) -> Vec<Vec<[i32; 2]>> {
        let mut parts: Vec<Vec<[i32; 2]>> = vec![];
        let mut cursor = [0i32; 2];
        while !bytes.is_empty() {
            let command = varint(&mut bytes) as u32;
            let (id, count) = (command & 7, command >> 3);
            assert!(count > 0, "a command for nothing");
            if id == CLOSE_PATH {
                assert_eq!(count, 1);
                continue;
            }
            for i in 0..count {
                for value in &mut cursor {
                    let delta = varint(&mut bytes) as u32;
                    *value += (delta >> 1) as i32 ^ -((delta & 1) as i32);
                }
                // Each MoveTo of a line or ring starts a part: points are
                // one part each
                if id == MOVE_TO && (i == 0 || count > 1) {
                    parts.push(vec![]);
                }
                assert!(id == MOVE_TO || id == LINE_TO);
                parts.last_mut().unwrap().push(cursor);
            }
        }
        parts
    }

    pub(crate) fn tile(bytes: &[u8]) -> Vec<Layer> {
        fields(bytes)
            .into_iter()
            .map(|(key, field)| {
                let (0x1a, Field::Bytes(layer)) = (key, field) else {
                    panic!("not a layer");
                };
                let mut name = String::new();
                let mut extent = 0;
                let mut keys = vec![];
                let mut values = vec![];
                let mut raw_features = vec![];
                for (key, field) in fields(layer) {
                    match (key, field) {
                        (0x78, Field::Varint(version)) => assert_eq!(version, 2),
                        (0x0a, Field::Bytes(s)) => name = String::from_utf8(s.to_vec()).unwrap(),
                        (0x12, Field::Bytes(feature)) => raw_features.push(feature),
                        (0x1a, Field::Bytes(s)) => {
                            keys.push(String::from_utf8(s.to_vec()).unwrap())
                        }
                        (0x22, Field::Bytes(v)) => values.push(value(v)),
                        (0x28, Field::Varint(v)) => extent = v,
                        (key, _) => panic!("layer field {key:#x}"),
                    }
                }
                let features = raw_features
                    .into_iter()
                    .map(|raw| {
                        let mut feature = Feature {
                            id: None,
                            kind: 0,
                            properties: vec![],
                            parts: vec![],
                        };
                        for (key, field) in fields(raw) {
                            match (key, field) {
                                (0x08, Field::Varint(id)) => feature.id = Some(id),
                                (0x12, Field::Bytes(mut tags)) => {
                                    while !tags.is_empty() {
                                        let key = keys[varint(&mut tags) as usize].clone();
                                        let value = values[varint(&mut tags) as usize].clone();
                                        feature.properties.push((key, value));
                                    }
                                }
                                (0x18, Field::Varint(kind)) => feature.kind = kind,
                                (0x22, Field::Bytes(g)) => feature.parts = geometry(g),
                                (key, _) => panic!("feature field {key:#x}"),
                            }
                        }
                        feature
                    })
                    .collect();
                Layer {
                    name,
                    extent,
                    features,
                }
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The longitude and latitude of a point of tile 14/13683/7125, in tile units
    fn at(x: f64, y: f64) -> serde_json::Value {
        let world_x = (13683.0 + x / EXTENT as f64) / 16384.0;
        let world_y = (7125.0 + y / EXTENT as f64) / 16384.0;
        let lat = (std::f64::consts::PI * (1.0 - 2.0 * world_y)).sinh().atan();
        json!([world_x * 360.0 - 180.0, lat.to_degrees()])
    }

    fn ring(points: &[[f64; 2]]) -> serde_json::Value {
        let mut ring: Vec<_> = points.iter().map(|p| at(p[0], p[1])).collect();
        ring.push(ring[0].clone());
        json!(ring)
    }

    fn cell(features: serde_json::Value) -> SourceCell {
        let collection = json!({ "type": "FeatureCollection", "features": features });
        SourceCell::parse(collection.to_string().as_bytes()).unwrap()
    }

    fn feature(properties: serde_json::Value, geometry: serde_json::Value) -> serde_json::Value {
        json!({ "type": "Feature", "properties": properties, "geometry": geometry })
    }

    fn build(cells: &[&SourceCell], x: u32, y: u32) -> Option<Vec<decode::Feature>> {
        let mut builder = TileBuilder::new("Layer", 14, x, y);
        for cell in cells {
            builder.add_cell(cell);
        }
        let mut layers = decode::tile(&builder.finish()?);
        assert_eq!(layers.len(), 1);
        let layer = layers.remove(0);
        assert_eq!((layer.name.as_str(), layer.extent), ("Layer", 4096));
        Some(layer.features)
    }

    fn area(ring: &[[i32; 2]]) -> i64 {
        ring_area2(ring)
    }

    #[test]
    fn features_keep_their_place_and_properties() {
        let cell = cell(json!([
            {
                "type": "Feature", "id": 42,
                "properties": { "F_CODE": "NAVMESH_64M", "TERRAIN_TYPE": 31, "DEV": -5, "W": 9.5,
                                "H": 0.1, "ok": false },
                "geometry": { "type": "MultiPolygon", "coordinates": [[
                    ring(&[[100.0, 100.0], [100.0, 300.0], [300.0, 100.0]])
                ]] }
            },
            feature(json!({ "TERRAIN_TYPE": 31 }), json!({ "type": "Point", "coordinates": at(7.4, 9.6) })),
            feature(json!({}), json!({
                "type": "MultiPoint", "coordinates": [at(1.0, 2.0), at(3.0, 4.0)]
            })),
            feature(json!({}), json!({
                "type": "MultiLineString",
                "coordinates": [[at(0.0, 0.0), at(10.0, 0.0), at(10.0, 10.0)], [at(50.0, 50.0), at(60.0, 60.0)]]
            })),
        ]));
        let features = build(&[&cell], 13683, 7125).unwrap();
        assert_eq!(features.len(), 4);

        let triangle = &features[0];
        assert_eq!((triangle.id, triangle.kind), (Some(42), 3));
        use PropValue::*;
        assert_eq!(
            triangle.properties,
            [
                ("DEV".to_string(), Int(-5)),
                ("F_CODE".to_string(), String("NAVMESH_64M".to_string())),
                ("H".to_string(), Double(0.1)),
                ("TERRAIN_TYPE".to_string(), UInt(31)),
                ("W".to_string(), Double(9.5)),
                ("ok".to_string(), Bool(false)),
            ]
        );
        // The ring isn't closed with its first point, and goes the outer way
        assert_eq!(triangle.parts.len(), 1);
        let mut points = triangle.parts[0].clone();
        assert!(area(&points) > 0);
        points.sort();
        assert_eq!(points, [[100, 100], [100, 300], [300, 100]]);

        assert_eq!((features[1].id, features[1].kind), (None, 1));
        assert_eq!(features[1].parts, [[[7, 10]]]);
        assert_eq!(
            features[1].properties,
            [("TERRAIN_TYPE".to_string(), UInt(31))]
        );
        assert_eq!(features[2].parts, [[[1, 2]], [[3, 4]]]);
        assert_eq!(features[3].kind, 2);
        assert_eq!(
            features[3].parts,
            [vec![[0, 0], [10, 0], [10, 10]], vec![[50, 50], [60, 60]]]
        );
    }

    #[test]
    fn rings_are_wound_for_what_they_are() {
        let outer = [[0.0, 0.0], [1000.0, 0.0], [1000.0, 1000.0], [0.0, 1000.0]];
        let hole = [
            [400.0, 400.0],
            [600.0, 400.0],
            [600.0, 600.0],
            [400.0, 600.0],
        ];
        let reversed = |ring: &[[f64; 2]]| ring.iter().rev().copied().collect::<Vec<_>>();
        // Either way round in the source, they come out the same
        for (outer, hole) in [
            (outer.to_vec(), hole.to_vec()),
            (reversed(&outer), reversed(&hole)),
            (outer.to_vec(), reversed(&hole)),
        ] {
            let cell = cell(json!([feature(
                json!({}),
                json!({ "type": "Polygon", "coordinates": [ring(&outer), ring(&hole)] })
            )]));
            let features = build(&[&cell], 13683, 7125).unwrap();
            let parts = &features[0].parts;
            assert_eq!(parts.len(), 2);
            assert_eq!(area(&parts[0]), 2 * 1000 * 1000);
            assert_eq!(area(&parts[1]), -2 * 200 * 200);
        }
    }

    #[test]
    fn features_are_clipped_to_the_tile_and_its_buffer() {
        let edge = (EXTENT + BUFFER) as i32;
        let cell = cell(json!([
            // Across the tile's east edge, with a hole in the next tile
            feature(
                json!({ "name": "east" }),
                json!({ "type": "Polygon", "coordinates": [
                ring(&[[4000.0, 1000.0], [5000.0, 1000.0], [5000.0, 2000.0], [4000.0, 2000.0]]),
                ring(&[[4500.0, 1200.0], [4800.0, 1200.0], [4800.0, 1800.0], [4500.0, 1800.0]])
            ] })
            ),
            // In the next tile alone
            feature(
                json!({ "name": "next" }),
                json!({ "type": "Polygon", "coordinates": [
                ring(&[[5000.0, 0.0], [6000.0, 0.0], [6000.0, 1000.0]])
            ] })
            ),
            // Leaves the tile and comes back
            feature(
                json!({ "name": "line" }),
                json!({ "type": "LineString", "coordinates": [
                at(3000.0, 3000.0), at(5000.0, 3000.0), at(5000.0, 3500.0), at(3000.0, 3500.0)
            ] })
            ),
            // In the buffer, and past it
            feature(
                json!({ "name": "points" }),
                json!({ "type": "MultiPoint", "coordinates": [
                at(4100.0, 10.0), at(4200.0, 10.0), at(-64.0, -64.0)
            ] })
            ),
            // Smaller than the grid: nothing to draw
            feature(
                json!({ "name": "speck" }),
                json!({ "type": "Polygon", "coordinates": [
                ring(&[[10.0, 10.0], [10.2, 10.0], [10.2, 10.2]])
            ] })
            ),
            feature(
                json!({ "name": "dot" }),
                json!({ "type": "LineString", "coordinates": [
                at(20.0, 20.0), at(20.1, 20.1)
            ] })
            ),
        ]));
        let features = build(&[&cell], 13683, 7125).unwrap();
        let named = |name: &str| {
            let wanted = ("name".to_string(), PropValue::String(name.to_string()));
            features.iter().find(|f| f.properties == [wanted.clone()])
        };

        let east = named("east").unwrap();
        // Cut at the buffer's edge: the hole, beyond it, is gone
        assert_eq!(east.parts.len(), 1);
        let mut points = east.parts[0].clone();
        assert_eq!(area(&points), 2 * (edge as i64 - 4000) * 1000);
        points.sort();
        assert_eq!(
            points,
            [[4000, 1000], [4000, 2000], [edge, 1000], [edge, 2000]]
        );
        assert!(named("next").is_none());
        assert_eq!(
            named("line").unwrap().parts,
            [
                vec![[3000, 3000], [edge, 3000]],
                vec![[edge, 3500], [3000, 3500]]
            ]
        );
        assert_eq!(named("points").unwrap().parts, [[[4100, 10]], [[-64, -64]]]);
        assert!(named("speck").is_none());
        assert!(named("dot").is_none());

        // The next tile east has the rest: the same edge, in its own units
        let features = build(&[&cell], 13684, 7125).unwrap();
        let names: Vec<_> = features.iter().map(|f| f.properties[0].1.clone()).collect();
        let string = |s: &str| PropValue::String(s.to_string());
        assert_eq!(
            names,
            [
                string("east"),
                string("next"),
                string("line"),
                string("points")
            ]
        );
        let east = &features[0];
        assert_eq!(east.parts.len(), 2);
        let west = east.parts[0].iter().map(|p| p[0]).min().unwrap();
        assert_eq!(west, -(BUFFER as i32));
        assert_eq!(area(&east.parts[1]), -2 * 300 * 600);
        // Nothing reaches the tile to the north
        assert_eq!(build(&[&cell], 13683, 7120), None);
    }

    #[test]
    fn tiles_are_the_same_bytes_every_time() {
        let a = cell(json!([feature(
            json!({ "a": 1, "b": "x" }),
            json!({ "type": "Point", "coordinates": at(1.0, 1.0) })
        )]));
        let b = cell(json!([feature(
            json!({ "b": "x", "c": 2.5 }),
            json!({ "type": "Point", "coordinates": at(2.0, 2.0) })
        )]));
        let build = || {
            let mut builder = TileBuilder::new("Layer", 14, 13683, 7125);
            builder.add_cell(&a);
            builder.add_cell(&b);
            builder.finish().unwrap()
        };
        let tile = build();
        for _ in 0..20 {
            assert_eq!(build(), tile);
        }
        // Keys and values two cells share are in the tile once
        let features = decode::tile(&tile).remove(0).features;
        assert_eq!(features[0].properties[1], features[1].properties[0]);
        let count = |needle: &[u8]| tile.windows(needle.len()).filter(|w| *w == needle).count();
        assert_eq!(count(b"\x1a\x01b"), 1);
        assert_eq!(count(b"\x0a\x01x"), 1);
    }

    #[test]
    fn features_that_cant_be_told_apart_are_one_feature() {
        let square = |x: f64, y: f64, size: f64| {
            ring(&[[x, y], [x + size, y], [x + size, y + size], [x, y + size]])
        };
        let navmesh = |terrain_type: u32, rings: Vec<serde_json::Value>| {
            feature(
                json!({ "F_CODE": "NAVMESH", "TERRAIN_TYPE": terrain_type }),
                json!({ "type": "Polygon", "coordinates": rings }),
            )
        };
        // In two cells, as a navmesh's triangles are, of two terrain types
        let a = cell(json!([
            navmesh(1, vec![square(3000.0, 3000.0, 100.0)]),
            navmesh(2, vec![square(100.0, 100.0, 100.0)]),
            navmesh(1, vec![square(200.0, 3000.0, 100.0)]),
        ]));
        let mut with_id = navmesh(1, vec![square(500.0, 500.0, 10.0)]);
        with_id["id"] = json!(7);
        let b = cell(json!([
            navmesh(
                1,
                vec![square(1000.0, 1000.0, 400.0), square(1100.0, 1100.0, 50.0)]
            ),
            navmesh(1, vec![square(50.0, 50.0, 10.0)]),
            with_id.clone(),
            with_id,
            feature(
                json!({ "name": "a" }),
                json!({ "type": "Point", "coordinates": at(900.0, 900.0) })
            ),
            feature(
                json!({ "name": "a" }),
                json!({ "type": "Point", "coordinates": at(10.0, 10.0) })
            ),
            feature(
                json!({ "name": "a" }),
                json!({
                    "type": "LineString", "coordinates": [at(700.0, 700.0), at(800.0, 800.0)]
                })
            ),
            feature(
                json!({ "name": "a" }),
                json!({
                    "type": "LineString", "coordinates": [at(20.0, 20.0), at(30.0, 30.0)]
                })
            ),
        ]));
        let features = build(&[&a, &b], 13683, 7125).unwrap();
        // One per terrain type, one for the id, and the points and lines:
        // in the order each was first seen
        let summary: Vec<_> = features
            .iter()
            .map(|f| (f.kind, f.id, f.properties.len(), f.parts.len()))
            .collect();
        assert_eq!(
            summary,
            [
                (3, None, 2, 5),
                (3, None, 2, 1),
                (3, Some(7), 2, 2),
                (1, None, 1, 2),
                (2, None, 1, 2)
            ]
        );
        assert_eq!(
            features[0].properties[1],
            ("TERRAIN_TYPE".to_string(), PropValue::UInt(1))
        );

        // Near each other in the tile, near each other in the feature, and a
        // hole stays behind its ring
        let starts: Vec<[i32; 2]> = features[0].parts.iter().map(|ring| ring[0]).collect();
        let areas: Vec<i64> = features[0].parts.iter().map(|ring| area(ring)).collect();
        let hole = areas.iter().position(|area| *area < 0).unwrap();
        assert_eq!(areas[hole], -2 * 50 * 50);
        assert_eq!(areas[hole - 1], 2 * 400 * 400);
        assert_eq!(areas.iter().filter(|area| **area < 0).count(), 1);
        let outer_starts: Vec<[i32; 2]> = starts
            .iter()
            .zip(&areas)
            .filter(|(_, area)| **area > 0)
            .map(|(start, _)| *start)
            .collect();
        let mut sorted = outer_starts.clone();
        sorted.sort_by_key(|point| z_order(*point));
        assert_eq!(outer_starts, sorted);
        assert_eq!(outer_starts[0], [50, 50]);
        assert_eq!(features[3].parts, [[[10, 10]], [[900, 900]]]);
        assert_eq!(features[4].parts[0][0], [20, 20]);

        // The same every time, whatever the hash map's order was
        let build_bytes = || {
            let mut builder = TileBuilder::new("Layer", 14, 13683, 7125);
            builder.add_cell(&a);
            builder.add_cell(&b);
            builder.finish().unwrap()
        };
        let tile = build_bytes();
        for _ in 0..20 {
            assert_eq!(build_bytes(), tile);
        }
    }

    #[test]
    fn z_order_keeps_neighbors_together() {
        assert_eq!(z_order([-64, -64]), 0);
        assert!(z_order([0, 0]) < z_order([4096, 4096]));
        // Each quadrant of the tile is one run of the curve
        let quadrant = |x: i32, y: i32| z_order([x, y]) >> 22;
        assert_eq!(quadrant(100, 100), quadrant(1900, 1900));
        assert_ne!(quadrant(100, 100), quadrant(2100, 100));
        assert_ne!(quadrant(100, 100), quadrant(100, 2100));
    }

    #[test]
    fn segments_and_rings_clip_to_boxes() {
        let bounds = Bbox {
            min: [0.0, 0.0],
            max: [10.0, 10.0],
        };
        assert_eq!(
            clip_segment([-5.0, 5.0], [15.0, 5.0], &bounds),
            Some(([0.0, 5.0], [10.0, 5.0]))
        );
        assert_eq!(
            clip_segment([2.0, 2.0], [3.0, 3.0], &bounds),
            Some(([2.0, 2.0], [3.0, 3.0]))
        );
        assert_eq!(clip_segment([-5.0, 5.0], [-1.0, 5.0], &bounds), None);
        assert_eq!(clip_segment([-5.0, -1.0], [15.0, -1.0], &bounds), None);
        // Along an edge is inside
        assert_eq!(
            clip_segment([0.0, 0.0], [0.0, 20.0], &bounds),
            Some(([0.0, 0.0], [0.0, 10.0]))
        );

        let (mut out, mut scratch) = (vec![], vec![]);
        let triangle = [[5.0, 5.0], [25.0, 5.0], [5.0, 25.0]];
        clip_ring(&triangle, &bounds, &mut out, &mut scratch);
        assert_eq!(out, [[5.0, 10.0], [5.0, 5.0], [10.0, 5.0], [10.0, 10.0]]);
        let outside = [[20.0, 20.0], [30.0, 20.0], [20.0, 30.0]];
        clip_ring(&outside, &bounds, &mut out, &mut scratch);
        assert!(out.is_empty());
        // Around the whole box: the box
        let around = [[-5.0, -5.0], [15.0, -5.0], [15.0, 15.0], [-5.0, 15.0]];
        clip_ring(&around, &bounds, &mut out, &mut scratch);
        out.sort_by(|a, b| a.partial_cmp(b).unwrap());
        assert_eq!(out, [[0.0, 0.0], [0.0, 10.0], [10.0, 0.0], [10.0, 10.0]]);
    }
}
