//! Source tiles of vector layers, parsed for cutting into Web Mercator tiles.
//!
//! A source tile is a GeoJSON feature collection, in longitude and latitude,
//! of the features of one S2 cell, each whole: they can reach past the cell,
//! a boundary across most of its package. It's parsed once
//! into flat arrays (no allocation per feature, ring or point), with its
//! points projected to Web Mercator, and kept: many tiles are cut from it.

mod fgb;
#[cfg(test)]
pub(crate) use fgb::tests::from_geojson as flatgeobuf_from_geojson;

use std::collections::HashMap;

/// A hash map for keys from Porter's own sources: quicker than the standard
/// one's hashing, which guards against keys chosen to collide
pub type FastMap<K, V> = HashMap<K, V, foldhash::fast::FixedState>;
use std::fmt;

/// Which of features' properties are kept
#[derive(Clone, Debug, Default, PartialEq)]
pub enum PropertyFilter {
    #[default]
    All,
    Only(std::collections::BTreeSet<String>),
    /// As `Only`, but whichever way a file writes them: `NAME`, `name`, `Name`
    OnlyInAnyCase(std::collections::BTreeSet<String>),
    Except(std::collections::BTreeSet<String>),
}

impl PropertyFilter {
    pub fn keeps(&self, name: &str) -> bool {
        match self {
            PropertyFilter::All => true,
            PropertyFilter::Only(names) => names.contains(name),
            // A handful of names: no lower-cased copy of every property read
            PropertyFilter::OnlyInAnyCase(names) => {
                names.iter().any(|kept| kept.eq_ignore_ascii_case(name))
            }
            PropertyFilter::Except(names) => !names.contains(name),
        }
    }

    /// Tells apart what's parsed with one filter from what's parsed with
    /// another: nothing for all properties
    pub fn cache_key(&self) -> String {
        let (kind, names) = match self {
            PropertyFilter::All => return String::new(),
            PropertyFilter::Only(names) => ("only", names),
            PropertyFilter::OnlyInAnyCase(names) => ("only-in-any-case", names),
            PropertyFilter::Except(names) => ("except", names),
        };
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        format!("#{kind}:{}", names.join(","))
    }
}

/// Web Mercator stops here
const MAX_LATITUDE: f64 = 85.051_128_779_806_59;

/// A box in Web Mercator, as fractions of the world: x east from the
/// antimeridian, y south from the north edge
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bbox {
    pub min: [f64; 2],
    pub max: [f64; 2],
}

impl Bbox {
    pub const EMPTY: Bbox = Bbox {
        min: [f64::INFINITY; 2],
        max: [f64::NEG_INFINITY; 2],
    };

    pub fn extend(&mut self, point: [f64; 2]) {
        for axis in 0..2 {
            self.min[axis] = self.min[axis].min(point[axis]);
            self.max[axis] = self.max[axis].max(point[axis]);
        }
    }

    pub fn union(&mut self, other: &Bbox) {
        self.extend(other.min);
        self.extend(other.max);
    }

    pub fn intersects(&self, other: &Bbox) -> bool {
        (0..2).all(|axis| self.min[axis] <= other.max[axis] && other.min[axis] <= self.max[axis])
    }

    pub fn contains(&self, other: &Bbox) -> bool {
        (0..2).all(|axis| self.min[axis] <= other.min[axis] && other.max[axis] <= self.max[axis])
    }
}

/// Longitude and latitude in degrees, as a fraction of the Web Mercator world
pub fn project(lon: f64, lat: f64) -> [f64; 2] {
    let lat = lat.clamp(-MAX_LATITUDE, MAX_LATITUDE).to_radians();
    let y = 0.5 - (std::f64::consts::FRAC_PI_4 + lat / 2.0).tan().ln() / std::f64::consts::TAU;
    [(lon + 180.0) / 360.0, y]
}

/// A feature property's value. Arrays and objects are kept as their JSON
/// text, as vector tiles have no values for them.
#[derive(Clone, Debug, PartialEq)]
pub enum PropValue {
    String(String),
    Int(i64),
    UInt(u64),
    Double(f64),
    Bool(bool),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GeometryKind {
    Point,
    Line,
    Polygon,
}

/// A run of a cell's points: a feature's points, one of its lines, or one
/// ring of one of its polygons. It starts where the part before it ends.
#[derive(Clone, Copy, Debug)]
pub struct Part {
    pub end: u32,
    /// A polygon's outer ring: the rings after it, up to the next, are its holes
    pub exterior: bool,
}

#[derive(Clone, Debug)]
pub struct SourceFeature {
    pub id: Option<u64>,
    pub kind: GeometryKind,
    /// Its parts, as a range of the cell's
    pub parts: (u32, u32),
    /// Its properties, as a range of the cell's tags
    pub tags: (u32, u32),
    pub bbox: Bbox,
}

/// A parsed source tile
#[derive(Debug)]
pub struct SourceCell {
    pub keys: Vec<String>,
    pub values: Vec<PropValue>,
    /// Every feature's properties, as indexes into `keys` and `values`
    pub tags: Vec<[u32; 2]>,
    /// Every feature's points, projected
    pub coords: Vec<[f64; 2]>,
    pub parts: Vec<Part>,
    pub features: Vec<SourceFeature>,
    pub bbox: Bbox,
}

impl Default for SourceCell {
    fn default() -> Self {
        SourceCell {
            keys: vec![],
            values: vec![],
            tags: vec![],
            coords: vec![],
            parts: vec![],
            features: vec![],
            bbox: Bbox::EMPTY,
        }
    }
}

impl SourceCell {
    /// Parse a GeoJSON feature collection, or a single feature, with all of
    /// its features' properties
    pub fn parse(geojson: &[u8]) -> Result<SourceCell, ParseError> {
        Self::parse_with(geojson, &PropertyFilter::All)
    }

    /// Parse a GeoJSON feature collection, or a single feature, keeping the
    /// properties `filter` keeps. The others aren't read at all: an
    /// identifier per feature is most of what parsing some layers costs.
    pub fn parse_with(geojson: &[u8], filter: &PropertyFilter) -> Result<SourceCell, ParseError> {
        let mut builder = Builder {
            filter: filter.clone(),
            ..Builder::default()
        };
        // Room for what a document this long mostly holds, so the arrays
        // aren't grown, and copied, a dozen times over
        builder.cell.coords.reserve(geojson.len() / 96);
        builder.cell.features.reserve(geojson.len() / 512);
        builder.cell.parts.reserve(geojson.len() / 512);
        let mut document = Document {
            scan: Scanner {
                bytes: geojson,
                at: 0,
                unescaped: vec![],
            },
            builder,
        };
        document.feature(true)?;
        if !document.scan.at_end() {
            return document.scan.error("something follows the document");
        }
        Ok(document.builder.cell)
    }

    /// Read a vector file of either kind Porter reads whole: FlatGeobuf, which
    /// says so in its first bytes, or else GeoJSON. Both in longitude and
    /// latitude.
    pub fn read(file: &[u8], filter: &PropertyFilter) -> Result<SourceCell, String> {
        match file.starts_with(fgb::MAGIC) {
            true => fgb::parse(file, filter),
            false => Self::parse_with(file, filter).map_err(|e| e.to_string()),
        }
    }

    /// The points of part `index`
    pub fn part_coords(&self, index: u32) -> &[[f64; 2]] {
        let start = match index {
            0 => 0,
            index => self.parts[index as usize - 1].end,
        };
        &self.coords[start as usize..self.parts[index as usize].end as usize]
    }

    /// About how much memory it holds
    pub fn weight(&self) -> usize {
        use std::mem::size_of;
        let strings: usize = self.keys.iter().map(|k| k.len() + 24).sum::<usize>()
            + self
                .values
                .iter()
                .map(|v| match v {
                    PropValue::String(s) => s.len() + size_of::<PropValue>(),
                    _ => size_of::<PropValue>(),
                })
                .sum::<usize>();
        size_of::<SourceCell>()
            + strings
            + self.tags.len() * size_of::<[u32; 2]>()
            + self.coords.len() * size_of::<[f64; 2]>()
            + self.parts.len() * size_of::<Part>()
            + self.features.len() * size_of::<SourceFeature>()
    }
}

/// Coordinates as they're read, before their geometry's type is known (it
/// can come after them): the positions, and where each array around them ends
#[derive(Default)]
struct RawCoords {
    positions: Vec<[f64; 2]>,
    /// Ends of arrays of positions, in positions
    ends1: Vec<u32>,
    /// Ends of arrays of those, in `ends1`
    ends2: Vec<u32>,
    shape: Shape,
}

/// What a JSON value in `coordinates` turned out to be
#[derive(Clone, Copy, Debug, Default, PartialEq)]
enum Shape {
    Number(f64),
    /// An empty array, or null: nothing, whatever it was meant to be
    #[default]
    Empty,
    /// A position (0), or arrays this deep around positions
    Depth(u8),
}

impl RawCoords {
    fn clear(&mut self) {
        self.positions.clear();
        self.ends1.clear();
        self.ends2.clear();
        self.shape = Shape::Empty;
    }
}

#[derive(Default)]
struct Builder {
    cell: SourceCell,
    filter: PropertyFilter,
    key_index: FastMap<String, u32>,
    /// Where the key after the last one read is likely to be: features
    /// mostly have the same properties in the same order
    next_key: usize,
    string_index: FastMap<String, u32>,
    // By kind and bits
    scalar_index: FastMap<(u8, u64), u32>,
    raw: RawCoords,
    /// The geometries of the feature being read: their kind, parts and bbox
    pending: Vec<(GeometryKind, (u32, u32), Bbox)>,
}

impl Builder {
    /// Where a property's name is among the cell's keys, if it's the one
    /// that followed the last one the last time
    fn expected_key(&mut self, name: &[u8]) -> Option<u32> {
        let expected = self.cell.keys.get(self.next_key)?;
        (expected.as_bytes() == name).then(|| {
            self.next_key += 1;
            self.next_key as u32 - 1
        })
    }

    /// Where a property's name is among the cell's keys, unless the property
    /// is left out
    fn key(&mut self, key: &str) -> Option<u32> {
        let index = match self.key_index.get(key) {
            Some(&index) => index,
            None if !self.filter.keeps(key) => return None,
            None => {
                let index = self.cell.keys.len() as u32;
                self.cell.keys.push(key.to_string());
                self.key_index.insert(key.to_string(), index);
                index
            }
        };
        self.next_key = index as usize + 1;
        Some(index)
    }

    fn string(&mut self, value: &str) -> u32 {
        if let Some(&index) = self.string_index.get(value) {
            return index;
        }
        let index = self.cell.values.len() as u32;
        self.cell.values.push(PropValue::String(value.to_string()));
        self.string_index.insert(value.to_string(), index);
        index
    }

    fn scalar(&mut self, value: PropValue) -> u32 {
        let key = match value {
            PropValue::Int(v) => (0, v as u64),
            PropValue::UInt(v) => (1, v),
            PropValue::Double(v) => (2, v.to_bits()),
            PropValue::Bool(v) => (3, v as u64),
            PropValue::String(_) => unreachable!("strings have their own index"),
        };
        *self.scalar_index.entry(key).or_insert_with(|| {
            self.cell.values.push(value);
            self.cell.values.len() as u32 - 1
        })
    }

    /// Add `positions` as a part
    fn push_part(&mut self, positions: &[[f64; 2]], exterior: bool, bbox: &mut Bbox) {
        let first = self.cell.coords.len();
        for (i, &[lon, lat]) in positions.iter().enumerate() {
            // A ring ends where it starts: that point again, as it was
            if i > 0 && i + 1 == positions.len() && [lon, lat] == positions[0] {
                self.cell.coords.push(self.cell.coords[first]);
                break;
            }
            let point = project(lon, lat);
            bbox.extend(point);
            self.cell.coords.push(point);
        }
        self.cell.parts.push(Part {
            end: self.cell.coords.len() as u32,
            exterior,
        });
    }

    /// Add the feature whose geometries were just read, with the properties
    /// read since tag `first_tag`: a feature of its own for each geometry
    fn finish_feature(&mut self, id: Option<u64>, first_tag: u32) {
        let tags = (first_tag, self.cell.tags.len() as u32);
        for (kind, parts, bbox) in self.pending.drain(..) {
            self.cell.bbox.union(&bbox);
            self.cell.features.push(SourceFeature {
                id,
                kind,
                parts,
                tags,
                bbox,
            });
        }
    }

    /// Add the geometry whose coordinates were just read, now that its type
    /// is known. Coordinates that aren't that type's are left out.
    fn finish_geometry(&mut self, geometry_type: GeometryType) {
        let raw = std::mem::take(&mut self.raw);
        let first_part = self.cell.parts.len() as u32;
        let mut bbox = Bbox::EMPTY;
        // The positions of the array of positions `index`
        let run = |index: usize| {
            let start = match index {
                0 => 0,
                index => raw.ends1[index - 1],
            };
            &raw.positions[start as usize..raw.ends1[index] as usize]
        };
        let kind = match (geometry_type, raw.shape) {
            (GeometryType::Point, Shape::Depth(0))
            | (GeometryType::MultiPoint, Shape::Depth(1)) => {
                self.push_part(&raw.positions, false, &mut bbox);
                Some(GeometryKind::Point)
            }
            (GeometryType::LineString, Shape::Depth(1))
            | (GeometryType::MultiLineString, Shape::Depth(2)) => {
                for line in 0..raw.ends1.len() {
                    self.push_part(run(line), false, &mut bbox);
                }
                Some(GeometryKind::Line)
            }
            (GeometryType::Polygon, Shape::Depth(2))
            | (GeometryType::MultiPolygon, Shape::Depth(3)) => {
                // A polygon's first ring is its outer one
                let mut first_ring = 0;
                for &polygon_end in &raw.ends2 {
                    let polygon_end = polygon_end as usize;
                    for ring in first_ring..polygon_end {
                        self.push_part(run(ring), ring == first_ring, &mut bbox);
                    }
                    first_ring = polygon_end;
                }
                Some(GeometryKind::Polygon)
            }
            _ => None,
        };
        let parts = (first_part, self.cell.parts.len() as u32);
        if let Some(kind) = kind
            && bbox != Bbox::EMPTY
        {
            self.pending.push((kind, parts, bbox));
        }
        // Keep the buffers
        self.raw = raw;
        self.raw.clear();
    }
}

/// Why a document couldn't be parsed, and at which byte
#[derive(Debug)]
pub struct ParseError {
    message: &'static str,
    at: usize,
}

impl fmt::Display for ParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        write!(formatter, "{} at byte {}", self.message, self.at)
    }
}

impl std::error::Error for ParseError {}

type Parsed<T> = Result<T, ParseError>;

/// The members of features and geometries that are read
#[derive(Clone, Copy)]
enum Key {
    Features,
    Id,
    Properties,
    Geometry,
    Type,
    Coordinates,
    Geometries,
    Other,
}

impl Key {
    fn from_name(name: &[u8]) -> Key {
        match name {
            b"features" => Key::Features,
            b"id" => Key::Id,
            b"properties" => Key::Properties,
            b"geometry" => Key::Geometry,
            b"type" => Key::Type,
            b"coordinates" => Key::Coordinates,
            b"geometries" => Key::Geometries,
            _ => Key::Other,
        }
    }
}

#[derive(Clone, Copy)]
enum GeometryType {
    Point,
    MultiPoint,
    LineString,
    MultiLineString,
    Polygon,
    MultiPolygon,
    /// A geometry collection, or a type that isn't GeoJSON's
    Other,
}

impl GeometryType {
    fn from_name(name: &[u8]) -> GeometryType {
        match name {
            b"Point" => GeometryType::Point,
            b"MultiPoint" => GeometryType::MultiPoint,
            b"LineString" => GeometryType::LineString,
            b"MultiLineString" => GeometryType::MultiLineString,
            b"Polygon" => GeometryType::Polygon,
            b"MultiPolygon" => GeometryType::MultiPolygon,
            _ => GeometryType::Other,
        }
    }
}

/// How deep geometry collections may hold geometry collections, and values
/// that are skipped may nest
const MAX_DEPTH: usize = 64;

/// JSON, a token at a time.
///
/// A source tile is read by hand rather than through a general JSON parser:
/// it is mostly numbers, tens of thousands of them, and nearly all of the
/// rest is the same few names. Reading it straight into a cell's arrays,
/// with nothing built in between, takes under half the time, and parsing
/// source tiles is most of what a block of tiles costs to build.
struct Scanner<'a> {
    bytes: &'a [u8],
    at: usize,
    /// The string last read, where it had escapes
    unescaped: Vec<u8>,
}

impl<'a> Scanner<'a> {
    fn error<T>(&self, message: &'static str) -> Parsed<T> {
        Err(ParseError {
            message,
            at: self.at,
        })
    }

    /// Whether only whitespace is left
    fn at_end(&mut self) -> bool {
        while let Some(b' ' | b'\n' | b'\r' | b'\t') = self.bytes.get(self.at) {
            self.at += 1;
        }
        self.at >= self.bytes.len()
    }

    /// The next byte that isn't whitespace, left where it is
    fn peek(&mut self) -> Parsed<u8> {
        loop {
            match self.bytes.get(self.at) {
                Some(b' ' | b'\n' | b'\r' | b'\t') => self.at += 1,
                Some(&byte) => return Ok(byte),
                None => return self.error("the document ends early"),
            }
        }
    }

    fn expect(&mut self, byte: u8, otherwise: &'static str) -> Parsed<()> {
        if self.peek()? != byte {
            return self.error(otherwise);
        }
        self.at += 1;
        Ok(())
    }

    /// After a `[` or `{`: whether it has anything in it. Takes its end if not.
    fn opens(&mut self, close: u8) -> Parsed<bool> {
        if self.peek()? == close {
            self.at += 1;
            return Ok(false);
        }
        Ok(true)
    }

    /// After a value in an array or object: whether another follows. Takes
    /// the comma, or the end.
    fn more(&mut self, close: u8) -> Parsed<bool> {
        match self.peek()? {
            b',' => {
                self.at += 1;
                Ok(true)
            }
            byte if byte == close => {
                self.at += 1;
                Ok(false)
            }
            _ => self.error("expected a comma or the end of an array or object"),
        }
    }

    fn literal(&mut self, text: &'static str) -> Parsed<()> {
        if !self.bytes[self.at..].starts_with(text.as_bytes()) {
            return self.error("expected true, false or null");
        }
        self.at += text.len();
        Ok(())
    }

    fn starts_number(byte: u8) -> bool {
        byte == b'-' || byte.is_ascii_digit()
    }

    /// A number, as written
    fn number(&mut self) -> Parsed<&'a str> {
        let start = self.at;
        while let Some(b'0'..=b'9' | b'-' | b'+' | b'.' | b'e' | b'E') = self.bytes.get(self.at) {
            self.at += 1;
        }
        match std::str::from_utf8(&self.bytes[start..self.at]) {
            Ok(number) if !number.is_empty() => Ok(number),
            _ => self.error("expected a number"),
        }
    }

    fn float(&mut self) -> Parsed<f64> {
        let at = self.at;
        self.number()?.parse().map_err(|_| ParseError {
            message: "not a number",
            at,
        })
    }

    /// Four hex digits of a `\u` escape
    fn hex4(&mut self) -> Parsed<u32> {
        let digits = self
            .bytes
            .get(self.at..self.at + 4)
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u32::from_str_radix(digits, 16).ok());
        match digits {
            Some(code) => {
                self.at += 4;
                Ok(code)
            }
            None => self.error("a \\u escape needs four hex digits"),
        }
    }

    /// A string's bytes, without its escapes. With `keep` false it is only
    /// stepped over.
    fn string_bytes(&mut self, keep: bool) -> Parsed<&[u8]> {
        self.expect(b'"', "expected a string")?;
        let start = self.at;
        // Most strings are plain: a run of the document
        loop {
            match self.bytes.get(self.at) {
                Some(b'"') => {
                    let text = &self.bytes[start..self.at];
                    self.at += 1;
                    return Ok(text);
                }
                Some(b'\\') => break,
                Some(byte) if *byte < 0x20 => {
                    return self.error("a control character in a string");
                }
                Some(_) => self.at += 1,
                None => return self.error("a string isn't closed"),
            }
        }
        self.unescaped.clear();
        self.unescaped
            .extend_from_slice(&self.bytes[start..self.at]);
        loop {
            match self.bytes.get(self.at) {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(&self.unescaped);
                }
                Some(b'\\') => {
                    self.at += 1;
                    let escape = self.bytes.get(self.at).copied();
                    self.at += 1;
                    let character = match escape {
                        Some(b'"') => '"',
                        Some(b'\\') => '\\',
                        Some(b'/') => '/',
                        Some(b'b') => '\u{8}',
                        Some(b'f') => '\u{c}',
                        Some(b'n') => '\n',
                        Some(b'r') => '\r',
                        Some(b't') => '\t',
                        Some(b'u') => {
                            let mut code = self.hex4()?;
                            // Two escapes for one character beyond 16 bits
                            if (0xd800..0xdc00).contains(&code) {
                                if !self.bytes[self.at..].starts_with(b"\\u") {
                                    return self.error("half a surrogate pair in a string");
                                }
                                self.at += 2;
                                let low = self.hex4()?;
                                if !(0xdc00..0xe000).contains(&low) {
                                    return self.error("half a surrogate pair in a string");
                                }
                                code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                            }
                            match char::from_u32(code) {
                                Some(character) => character,
                                None => return self.error("half a surrogate pair in a string"),
                            }
                        }
                        _ => return self.error("an escape that isn't JSON's in a string"),
                    };
                    let mut utf8 = [0; 4];
                    self.unescaped
                        .extend_from_slice(character.encode_utf8(&mut utf8).as_bytes());
                }
                Some(byte) if *byte < 0x20 => {
                    return self.error("a control character in a string");
                }
                Some(byte) => {
                    if keep {
                        self.unescaped.push(*byte);
                    }
                    self.at += 1;
                }
                None => return self.error("a string isn't closed"),
            }
        }
    }

    /// A name, to tell from the few that matter
    fn name(&mut self) -> Parsed<&[u8]> {
        self.string_bytes(true)
    }

    fn string(&mut self) -> Parsed<&str> {
        let at = self.at;
        std::str::from_utf8(self.string_bytes(true)?).map_err(|_| ParseError {
            message: "a string isn't UTF-8",
            at,
        })
    }

    /// Step over any value. What's in it is checked only as far as finding
    /// its end takes: its brackets match, its strings close.
    fn skip_value(&mut self) -> Parsed<()> {
        // The arrays (0) and objects (1) the scan is inside of
        let mut open = 0u64;
        let mut depth = 0;
        loop {
            match self.peek()? {
                b'"' => {
                    self.string_bytes(false)?;
                }
                byte @ (b'[' | b'{') => {
                    if depth == MAX_DEPTH {
                        return self.error("nested too deep");
                    }
                    open = open << 1 | (byte == b'{') as u64;
                    depth += 1;
                    self.at += 1;
                    continue;
                }
                byte @ (b']' | b'}') => {
                    if depth == 0 || (open & 1 == 1) != (byte == b'}') {
                        return self.error("an array or object closes that wasn't opened");
                    }
                    open >>= 1;
                    depth -= 1;
                    self.at += 1;
                }
                b',' | b':' if depth > 0 => {
                    self.at += 1;
                    continue;
                }
                b't' => self.literal("true")?,
                b'f' => self.literal("false")?,
                b'n' => self.literal("null")?,
                byte if Self::starts_number(byte) => {
                    self.number()?;
                }
                _ => return self.error("expected a value"),
            }
            if depth == 0 {
                return Ok(());
            }
        }
    }
}

/// A GeoJSON document being read into a cell
struct Document<'a> {
    scan: Scanner<'a>,
    builder: Builder,
}

impl Document<'_> {
    /// A feature, or at the top of the document, a feature collection too
    fn feature(&mut self, collection: bool) -> Parsed<()> {
        self.scan
            .expect(b'{', "expected a feature or feature collection")?;
        let first_tag = self.builder.cell.tags.len() as u32;
        let mut id = None;
        let mut more = self.scan.opens(b'}')?;
        while more {
            let key = Key::from_name(self.scan.name()?);
            self.scan.expect(b':', "expected a colon after a name")?;
            match key {
                Key::Features if collection => self.features()?,
                Key::Id => id = self.id()?,
                Key::Properties => self.properties()?,
                Key::Geometry => self.geometry(0)?,
                _ => self.scan.skip_value()?,
            }
            more = self.scan.more(b'}')?;
        }
        self.builder.finish_feature(id, first_tag);
        Ok(())
    }

    fn features(&mut self) -> Parsed<()> {
        self.scan.expect(b'[', "expected an array of features")?;
        let mut more = self.scan.opens(b']')?;
        while more {
            self.feature(false)?;
            more = self.scan.more(b']')?;
        }
        Ok(())
    }

    /// A feature's id, kept when it's a whole number, as vector tiles' are
    fn id(&mut self) -> Parsed<Option<u64>> {
        if !self.scan.peek()?.is_ascii_digit() {
            self.scan.skip_value()?;
            return Ok(None);
        }
        // With a fraction or an exponent it isn't one: nor past 64 bits
        Ok(self.scan.number()?.parse().ok())
    }

    fn properties(&mut self) -> Parsed<()> {
        if self.scan.peek()? == b'n' {
            return self.scan.literal("null");
        }
        self.scan.expect(b'{', "expected a feature's properties")?;
        self.builder.next_key = 0;
        let mut more = self.scan.opens(b'}')?;
        while more {
            let at = self.scan.at;
            let name = self.scan.name()?;
            let key = match self.builder.expected_key(name) {
                Some(key) => Some(key),
                None => match std::str::from_utf8(name) {
                    Ok(name) => self.builder.key(name),
                    Err(_) => {
                        return Err(ParseError {
                            message: "a string isn't UTF-8",
                            at,
                        });
                    }
                },
            };
            self.scan.expect(b':', "expected a colon after a name")?;
            match key {
                // Null is no value
                Some(key) => {
                    if let Some(value) = self.value()? {
                        self.builder.cell.tags.push([key, value]);
                    }
                }
                None => self.scan.skip_value()?,
            }
            more = self.scan.more(b'}')?;
        }
        Ok(())
    }

    /// A property's value, among the cell's values: `None` for null
    fn value(&mut self) -> Parsed<Option<u32>> {
        let start = self.scan.at;
        let value = match self.scan.peek()? {
            b'"' => return Ok(Some(self.builder.string(self.scan.string()?))),
            b't' => {
                self.scan.literal("true")?;
                PropValue::Bool(true)
            }
            b'f' => {
                self.scan.literal("false")?;
                PropValue::Bool(false)
            }
            b'n' => {
                self.scan.literal("null")?;
                return Ok(None);
            }
            // Arrays and objects are kept as JSON, as a JSON parser writes it
            b'[' | b'{' => {
                self.scan.skip_value()?;
                let json = &self.scan.bytes[start..self.scan.at];
                let Ok(value) = serde_json::from_slice::<serde_json::Value>(json) else {
                    return self.scan.error("a property's value isn't JSON");
                };
                return Ok(Some(self.builder.string(&value.to_string())));
            }
            byte if Scanner::starts_number(byte) => {
                let at = self.scan.at;
                let number = self.scan.number()?;
                // Whole numbers as whole numbers, while they fit. Minus zero
                // is only a float.
                let whole = !number.contains(['.', 'e', 'E']) && number != "-0";
                let integer = match whole {
                    true if number.starts_with('-') => number.parse().ok().map(PropValue::Int),
                    true => number.parse().ok().map(PropValue::UInt),
                    false => None,
                };
                match integer.or_else(|| number.parse().ok().map(PropValue::Double)) {
                    Some(value) => value,
                    None => {
                        return Err(ParseError {
                            message: "not a number",
                            at,
                        });
                    }
                }
            }
            _ => return self.scan.error("expected a property's value"),
        };
        Ok(Some(self.builder.scalar(value)))
    }

    /// A geometry, `depth` geometry collections down
    fn geometry(&mut self, depth: usize) -> Parsed<()> {
        // A feature without one
        if self.scan.peek()? == b'n' {
            return self.scan.literal("null");
        }
        self.scan.expect(b'{', "expected a geometry")?;
        self.builder.raw.clear();
        let mut geometry_type = None;
        let mut more = self.scan.opens(b'}')?;
        while more {
            let key = Key::from_name(self.scan.name()?);
            self.scan.expect(b':', "expected a colon after a name")?;
            match key {
                Key::Type => geometry_type = Some(GeometryType::from_name(self.scan.name()?)),
                Key::Coordinates => {
                    self.builder.raw.clear();
                    self.builder.raw.shape = self.coordinates(0)?;
                }
                // A geometry collection's, each added as it ends
                Key::Geometries => {
                    if depth == MAX_DEPTH {
                        return self.scan.error("nested too deep");
                    }
                    self.scan.expect(b'[', "expected an array of geometries")?;
                    let mut more = self.scan.opens(b']')?;
                    while more {
                        self.geometry(depth + 1)?;
                        more = self.scan.more(b']')?;
                    }
                    // The collection itself has no coordinates
                    self.builder.raw.clear();
                }
                _ => self.scan.skip_value()?,
            }
            more = self.scan.more(b'}')?;
        }
        if let Some(geometry_type) = geometry_type {
            self.builder.finish_geometry(geometry_type);
        }
        Ok(())
    }

    /// Any value in `coordinates`, `depth` arrays down: a number, a position,
    /// or arrays of them
    fn coordinates(&mut self, depth: u8) -> Parsed<Shape> {
        const MIXED: &str = "coordinates mix numbers and arrays, or depths";
        match self.scan.peek()? {
            b'[' => self.scan.at += 1,
            b'n' => {
                self.scan.literal("null")?;
                return Ok(Shape::Empty);
            }
            byte if Scanner::starts_number(byte) => {
                return Ok(Shape::Number(self.scan.float()?));
            }
            _ => return self.scan.error("expected coordinates"),
        }
        if !self.scan.opens(b']')? {
            return Ok(Shape::Empty);
        }
        // A position: longitude, latitude, and whatever follows
        if Scanner::starts_number(self.scan.peek()?) {
            let lon = self.scan.float()?;
            if !self.scan.more(b']')? || !Scanner::starts_number(self.scan.peek()?) {
                return self.scan.error("a position needs two numbers");
            }
            let lat = self.scan.float()?;
            while self.scan.more(b']')? {
                self.scan.skip_value()?;
            }
            self.builder.raw.positions.push([lon, lat]);
            return Ok(Shape::Depth(0));
        }
        // Arrays: of positions, of those, or of those again in a multipolygon
        if depth == 3 {
            return self.scan.error("coordinates are nested too deep");
        }
        let mut inside = None;
        loop {
            match self.coordinates(depth + 1)? {
                Shape::Number(_) => return self.scan.error(MIXED),
                Shape::Empty => {}
                Shape::Depth(d) if inside.is_none_or(|inside| inside == d) => inside = Some(d),
                Shape::Depth(_) => return self.scan.error(MIXED),
            }
            if !self.scan.more(b']')? {
                break;
            }
        }
        let raw = &mut self.builder.raw;
        match inside {
            None => Ok(Shape::Empty),
            Some(0) => {
                raw.ends1.push(raw.positions.len() as u32);
                Ok(Shape::Depth(1))
            }
            Some(1) => {
                raw.ends2.push(raw.ends1.len() as u32);
                Ok(Shape::Depth(2))
            }
            // A multipolygon: its polygons' ends are already there
            Some(2) => Ok(Shape::Depth(3)),
            Some(_) => self.scan.error("coordinates are nested too deep"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(geojson: serde_json::Value) -> SourceCell {
        SourceCell::parse(geojson.to_string().as_bytes()).unwrap()
    }

    fn feature(geometry: serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "type": "Feature", "properties": {}, "geometry": geometry })
    }

    /// A feature's parts, as longitude and latitude rounded to whole degrees
    fn parts(cell: &SourceCell, feature: usize) -> Vec<(bool, Vec<[i32; 2]>)> {
        let (first, end) = cell.features[feature].parts;
        (first..end)
            .map(|part| {
                let points = cell
                    .part_coords(part)
                    .iter()
                    .map(|&[x, y]| {
                        let lat = (std::f64::consts::PI * (1.0 - 2.0 * y)).sinh().atan();
                        [
                            (x * 360.0 - 180.0).round() as i32,
                            lat.to_degrees().round() as i32,
                        ]
                    })
                    .collect();
                (cell.parts[part as usize].exterior, points)
            })
            .collect()
    }

    #[test]
    fn projects_to_fractions_of_the_mercator_world() {
        assert_eq!(project(-180.0, 0.0), [0.0, 0.5]);
        let [x, y] = project(180.0, MAX_LATITUDE);
        assert!((x - 1.0).abs() < 1e-12 && y.abs() < 1e-12);
        // The poles are off the map: clamped to its edge
        assert!((project(0.0, -90.0)[1] - 1.0).abs() < 1e-12);
        // Tile 14/13683/7125's corner, in southern Taiwan
        let lat = (std::f64::consts::PI * (1.0 - 2.0 * 7125.0 / 16384.0))
            .sinh()
            .atan()
            .to_degrees();
        assert!((lat - 22.82).abs() < 0.01, "{lat}");
        let [x, y] = project(13683.0 / 16384.0 * 360.0 - 180.0, lat);
        assert!((x * 16384.0 - 13683.0).abs() < 1e-6, "{x}");
        assert!((y * 16384.0 - 7125.0).abs() < 1e-6, "{y}");
    }

    #[test]
    fn every_geometry_type_becomes_parts() {
        let cell = parse(serde_json::json!({
            "type": "FeatureCollection",
            "name": "1_12_3414_3278",
            "crs": { "type": "name", "properties": { "name": "urn:ogc:def:crs:OGC::CRS84" } },
            "features": [
                feature(serde_json::json!({ "type": "Point", "coordinates": [1, 2, 300.5] })),
                feature(serde_json::json!({ "type": "MultiPoint", "coordinates": [[1, 2], [3, 4]] })),
                feature(serde_json::json!({ "type": "LineString", "coordinates": [[1, 2], [3, 4], [5, 6]] })),
                feature(serde_json::json!({
                    "type": "MultiLineString", "coordinates": [[[1, 2], [3, 4]], [[5, 6], [7, 8]]]
                })),
                feature(serde_json::json!({
                    "type": "Polygon",
                    "coordinates": [[[0, 0], [9, 0], [9, 9], [0, 0]], [[2, 1], [3, 1], [3, 2], [2, 1]]]
                })),
                feature(serde_json::json!({
                    "type": "MultiPolygon",
                    "coordinates": [
                        [[[0, 0], [9, 0], [9, 9], [0, 0]], [[2, 1], [3, 1], [3, 2], [2, 1]]],
                        [[[20, 0], [29, 0], [29, 9], [20, 0]]]
                    ]
                })),
            ]
        }));
        let kinds: Vec<_> = cell.features.iter().map(|f| f.kind).collect();
        use GeometryKind::*;
        assert_eq!(kinds, [Point, Point, Line, Line, Polygon, Polygon]);
        assert_eq!(parts(&cell, 0), [(false, vec![[1, 2]])]);
        assert_eq!(parts(&cell, 1), [(false, vec![[1, 2], [3, 4]])]);
        assert_eq!(parts(&cell, 2), [(false, vec![[1, 2], [3, 4], [5, 6]])]);
        assert_eq!(
            parts(&cell, 3),
            [(false, vec![[1, 2], [3, 4]]), (false, vec![[5, 6], [7, 8]])]
        );
        let outer = vec![[0, 0], [9, 0], [9, 9], [0, 0]];
        let hole = vec![[2, 1], [3, 1], [3, 2], [2, 1]];
        assert_eq!(
            parts(&cell, 4),
            [(true, outer.clone()), (false, hole.clone())]
        );
        assert_eq!(
            parts(&cell, 5),
            [
                (true, outer),
                (false, hole),
                (true, vec![[20, 0], [29, 0], [29, 9], [20, 0]])
            ]
        );

        // Boxes hold their features, and the cell's holds them all
        let bbox = cell.features[5].bbox;
        assert_eq!(bbox.min[0], project(0.0, 0.0)[0]);
        assert_eq!(bbox.max[0], project(29.0, 0.0)[0]);
        assert_eq!(bbox.min[1], project(0.0, 9.0)[1]);
        assert!(cell.features.iter().all(|f| cell.bbox.contains(&f.bbox)));
        assert!(cell.weight() > cell.coords.len() * 16);
    }

    #[test]
    fn properties_are_shared_between_features() {
        // As text: the order things are written in matters here
        let cell = SourceCell::parse(
            br#"{
            "type": "FeatureCollection",
            "features": [
                {
                    "type": "Feature", "id": 7,
                    "properties": {
                        "F_CODE": "NAVMESH_64M", "TERRAIN_TYPE": 31, "DEV": -999999,
                        "WD2": 9.5, "ok": true, "none": null,
                        "list": [1, "a"], "nested": { "a": 1 }
                    },
                    "geometry": { "type": "Point", "coordinates": [1, 2] }
                },
                {
                    "geometry": { "coordinates": [3, 4], "type": "Point" },
                    "id": "not a number",
                    "properties": { "TERRAIN_TYPE": 31, "F_CODE": "NAVMESH_64M", "WD2": 9 },
                    "type": "Feature"
                },
                { "type": "Feature", "properties": null,
                  "geometry": { "type": "Point", "coordinates": [5, 6] } }
            ]
        }"#,
        )
        .unwrap();
        let props = |feature: usize| -> Vec<(std::string::String, PropValue)> {
            let (first, end) = cell.features[feature].tags;
            cell.tags[first as usize..end as usize]
                .iter()
                .map(|&[k, v]| {
                    (
                        cell.keys[k as usize].clone(),
                        cell.values[v as usize].clone(),
                    )
                })
                .collect()
        };
        use PropValue::*;
        let string = |s: &str| String(s.to_string());
        assert_eq!(
            props(0),
            [
                ("F_CODE".to_string(), string("NAVMESH_64M")),
                ("TERRAIN_TYPE".to_string(), UInt(31)),
                ("DEV".to_string(), Int(-999999)),
                ("WD2".to_string(), Double(9.5)),
                ("ok".to_string(), Bool(true)),
                ("list".to_string(), string(r#"[1,"a"]"#)),
                ("nested".to_string(), string(r#"{"a":1}"#)),
            ]
        );
        assert_eq!(
            props(1),
            [
                ("TERRAIN_TYPE".to_string(), UInt(31)),
                ("F_CODE".to_string(), string("NAVMESH_64M")),
                ("WD2".to_string(), UInt(9)),
            ]
        );
        assert_eq!(props(2), []);
        // Each key and value is stored once ("none" too, though nothing has it)
        assert_eq!(cell.keys.len(), 8);
        assert_eq!(cell.values.len(), 8);
        let ids: Vec<_> = cell.features.iter().map(|f| f.id).collect();
        assert_eq!(ids, [Some(7), None, None]);
    }

    #[test]
    fn properties_can_be_left_out_as_they_are_read() {
        let geojson = br#"{ "type": "FeatureCollection", "features": [
            { "type": "Feature", "geometry": { "type": "Point", "coordinates": [1, 2] },
              "properties": { "UFI": "0011640b", "F_CODE": "AP030", "FUFI": "717c8f55", "RTY": 7,
                              "nested": { "UFI": 1 } } },
            { "type": "Feature", "geometry": { "type": "Point", "coordinates": [3, 4] },
              "properties": { "UFI": "003a5302", "F_CODE": "AP030", "FUFI": "7e123898", "RTY": 7 } }
        ] }"#;
        let names = |names: &[&str]| names.iter().map(|name| name.to_string()).collect();
        let keys = |filter: PropertyFilter| {
            let cell = SourceCell::parse_with(geojson, &filter).unwrap();
            assert_eq!(cell.features.len(), 2);
            let tags = |feature: usize| {
                let (first, end) = cell.features[feature].tags;
                cell.tags[first as usize..end as usize].to_vec()
            };
            (cell.keys.clone(), cell.values.len(), tags(0), tags(1))
        };

        let (kept, values, ..) = keys(PropertyFilter::All);
        assert_eq!(kept, ["UFI", "F_CODE", "FUFI", "RTY", "nested"]);
        assert_eq!(values, 7);

        // Without their identifiers the two can't be told apart: the same
        // tags, of two values where there were six
        let (kept, values, first, second) =
            keys(PropertyFilter::Except(names(&["UFI", "FUFI", "nested"])));
        assert_eq!(kept, ["F_CODE", "RTY"]);
        assert_eq!(values, 2);
        assert_eq!(first, second);
        assert_eq!(first.len(), 2);

        let (kept, values, first, second) = keys(PropertyFilter::Only(names(&["RTY", "none"])));
        assert_eq!(kept, ["RTY"]);
        assert_eq!((values, first.len(), first == second), (1, 1, true));

        let (kept, values, first, _) = keys(PropertyFilter::Only(names(&[])));
        assert!(kept.is_empty() && values == 0 && first.is_empty());

        // What's parsed one way is kept apart from what's parsed another
        // In any case, where the filter says so
        let any_case = PropertyFilter::OnlyInAnyCase(names(&["rty", "NONE"]));
        assert!(any_case.keeps("RTY") && any_case.keeps("Rty") && any_case.keeps("none"));
        assert!(!any_case.keeps("UFI") && !PropertyFilter::Only(names(&["rty"])).keeps("RTY"));
        assert_ne!(
            any_case.cache_key(),
            PropertyFilter::Only(names(&["rty", "NONE"])).cache_key()
        );
        assert_eq!(PropertyFilter::All.cache_key(), "");
        let except = PropertyFilter::Except(names(&["UFI", "FUFI"]));
        assert_eq!(except.cache_key(), "#except:FUFI,UFI");
        assert_ne!(
            except.cache_key(),
            PropertyFilter::Only(names(&["UFI", "FUFI"])).cache_key()
        );
    }

    /// The properties of a document's one feature
    fn properties_of(geojson: &str) -> Vec<(std::string::String, PropValue)> {
        let cell = SourceCell::parse(geojson.as_bytes()).unwrap();
        assert_eq!(cell.features.len(), 1, "{geojson}");
        let pairs = |&[k, v]: &[u32; 2]| {
            (
                cell.keys[k as usize].clone(),
                cell.values[v as usize].clone(),
            )
        };
        cell.tags.iter().map(pairs).collect()
    }

    #[test]
    fn json_is_read_as_json() {
        let point = r#""geometry": { "type": "Point", "coordinates": [1, 2] }"#;
        // Strings with every escape, and text beyond ASCII as it is
        let properties = properties_of(&format!(
            r#"{{ {point}, "properties": {{
                "quote\"d": "a\\b\/c\b\f\n\r\t", "\u00e9": "\u6c38\u6771\u8857 \ud83d\ude00", "name": "永東街 é"
            }} }}"#
        ));
        use PropValue::*;
        let string = |s: &str| String(s.to_string());
        assert_eq!(
            properties,
            [
                ("quote\"d".to_string(), string("a\\b/c\u{8}\u{c}\n\r\t")),
                ("é".to_string(), string("永東街 😀")),
                ("name".to_string(), string("永東街 é")),
            ]
        );

        // Numbers: whole ones as whole numbers while they fit, the rest as
        // the nearest double
        let properties = properties_of(&format!(
            r#"{{ {point}, "properties": {{
                "a": 0, "b": -7, "c": 18446744073709551615, "d": 18446744073709551616,
                "e": -9223372036854775808, "f": -9223372036854775809, "g": 1.5, "h": -0,
                "i": 1e3, "j": 2.5E-3, "k": 14.666698455810547, "l": 120.680380550641871
            }} }}"#
        ));
        let values: Vec<_> = properties.into_iter().map(|(_, value)| value).collect();
        assert_eq!(
            values,
            [
                UInt(0),
                Int(-7),
                UInt(u64::MAX),
                Double(18446744073709551616.0),
                Int(i64::MIN),
                Double(-9223372036854775809.0),
                Double(1.5),
                Double(-0.0),
                Double(1000.0),
                Double(0.0025),
                Double(14.666698455810547),
                Double(120.68038055064187),
            ]
        );
        assert!(matches!(values[7], Double(zero) if zero.is_sign_negative()));

        // Whitespace anywhere, or none at all
        let tight = r#"{"type":"Feature","properties":{"a":[1,{"b":null}],"c":true},"geometry":{"type":"LineString","coordinates":[[1,2],[3,4,5,"m"]]}}"#;
        let loose = tight
            .replace(',', " ,\n\t")
            .replace(':', " :\r\n ")
            .replace('[', "[ ")
            .replace('{', "\n{ ");
        for geojson in [tight.to_string(), format!("  {loose}\n\n")] {
            assert_eq!(
                properties_of(&geojson),
                [
                    ("a".to_string(), string(r#"[1,{"b":null}]"#)),
                    ("c".to_string(), Bool(true)),
                ]
            );
            let cell = SourceCell::parse(geojson.as_bytes()).unwrap();
            assert_eq!(cell.coords.len(), 2);
        }

        // What isn't read is stepped over, whatever it holds
        let cell = SourceCell::parse(
            br#"{ "bbox": [1, 2, 3, 4], "crs": { "a": [{ "b": "]}\"" }, null, false, -1e9] },
                 "type": "FeatureCollection", "features": [
                   { "id": 12, "extra": "}", "geometry": { "bbox": [[]], "type": "Point", "coordinates": [1, 2] } },
                   { "id": -3, "geometry": { "type": "Point", "coordinates": [1, 2] } },
                   { "id": 1.5, "geometry": { "type": "Point", "coordinates": [1, 2] } },
                   { "id": [1], "features": [{}], "geometry": { "type": "Point", "coordinates": [1, 2] } }
                 ] }"#,
        )
        .unwrap();
        let ids: Vec<_> = cell.features.iter().map(|f| f.id).collect();
        assert_eq!(ids, [Some(12), None, None, None]);
    }

    #[test]
    fn broken_json_is_an_error_not_a_guess() {
        let feature = |properties: &str, coordinates: &str| {
            format!(
                r#"{{ "properties": {properties}, "geometry": {{ "type": "Point", "coordinates": {coordinates} }} }}"#
            )
        };
        let mut deep = "[".repeat(100_000);
        deep.push_str(&"]".repeat(100_000));
        let deep_collection = format!(
            r#"{{ "geometry": {}{} }}"#,
            r#"{ "type": "GeometryCollection", "geometries": ["#.repeat(1000),
            "]}".repeat(1000)
        );
        for broken in [
            feature("{}", "[1, 2]") + " x",
            feature("{}", "[1, 2]") + "{}",
            feature("{}", "[1, 2"),
            feature("{}", "[1 2]"),
            feature("{}", "[1, 2,]"),
            feature("{}", "[1, x]"),
            feature("{}", "[1, 2e]"),
            feature("{}", "[--1, 2]"),
            feature("{}", "true"),
            feature(r#"{ "a" 1 }"#, "[1, 2]"),
            feature(r#"{ "a": }"#, "[1, 2]"),
            feature(r#"{ "a": 1, }"#, "[1, 2]"),
            feature(r#"{ "a": tru }"#, "[1, 2]"),
            feature(r#"{ "a": 1.2.3 }"#, "[1, 2]"),
            feature(r#"{ "a": [1, 2} }"#, "[1, 2]"),
            feature(r#"{ "a": "unclosed }"#, "[1, 2]"),
            feature(r#"{ "a": "bad \x escape" }"#, "[1, 2]"),
            feature(r#"{ "a": "\u12" }"#, "[1, 2]"),
            feature(r#"{ "a": "\ud83d alone" }"#, "[1, 2]"),
            feature(r#"{ "a": "\ude00" }"#, "[1, 2]"),
            feature("{ \"a\": \"line\nbreak\" }", "[1, 2]"),
            feature("[]", "[1, 2]"),
            feature("7", "[1, 2]"),
            feature(&format!(r#"{{ "a": {deep} }}"#), "[1, 2]"),
            feature("{}", &deep),
            deep_collection,
            r#"{ "features": [1] }"#.to_string(),
            r#"{ "features": {} }"#.to_string(),
            r#"{ "geometry": 5 }"#.to_string(),
            r#"{ "geometry": { "type": 5 } }"#.to_string(),
            r#"{ type: "Feature" }"#.to_string(),
            "null".to_string(),
        ] {
            let short: std::string::String = broken.chars().take(80).collect();
            assert!(SourceCell::parse(broken.as_bytes()).is_err(), "{short}");
        }
        // Bytes that aren't text, in a name and in a value
        for broken in [
            &b"{ \"geometry\": { \"type\": \"Point\", \"coordinates\": [1, 2] }, \"properties\": { \"a\xff\": 1 } }"[..],
            &b"{ \"geometry\": { \"type\": \"Point\", \"coordinates\": [1, 2] }, \"properties\": { \"a\": \"\xc3\" } }"[..],
        ] {
            assert!(SourceCell::parse(broken).is_err());
        }
        let error =
            SourceCell::parse(b"{ \"geometry\": { \"coordinates\": [1, x] } }").unwrap_err();
        assert_eq!(error.to_string(), "a position needs two numbers at byte 35");
    }

    #[test]
    fn odd_documents_parse_to_what_they_hold() {
        // A lone feature
        let cell = parse(feature(
            serde_json::json!({ "type": "Point", "coordinates": [1, 2] }),
        ));
        assert_eq!(cell.features.len(), 1);

        // A collection's geometries are features with the same properties
        let cell = parse(serde_json::json!({
            "type": "Feature", "properties": { "a": 1 },
            "geometry": { "type": "GeometryCollection", "geometries": [
                { "type": "Point", "coordinates": [1, 2] },
                { "type": "LineString", "coordinates": [[1, 2], [3, 4]] }
            ] }
        }));
        assert_eq!(cell.features.len(), 2);
        assert_eq!(cell.features[0].tags, cell.features[1].tags);
        assert_eq!(parts(&cell, 1), [(false, vec![[1, 2], [3, 4]])]);

        // Nothing to draw: no geometry, empty coordinates, a type that isn't
        // its coordinates', or one Porter doesn't know
        let cell = parse(serde_json::json!({
            "type": "FeatureCollection",
            "features": [
                { "type": "Feature", "properties": { "a": 1 }, "geometry": null },
                feature(serde_json::json!({ "type": "MultiPolygon", "coordinates": [] })),
                feature(serde_json::json!({ "type": "Polygon", "coordinates": [[]] })),
                feature(serde_json::json!({ "type": "Polygon", "coordinates": [1, 2] })),
                feature(serde_json::json!({ "type": "Circle", "coordinates": [1, 2] })),
            ]
        }));
        assert!(cell.features.is_empty());
        assert_eq!(cell.bbox, Bbox::EMPTY);
        assert!(
            parse(serde_json::json!({ "type": "FeatureCollection", "features": [] }))
                .features
                .is_empty()
        );

        // An empty ring among a polygon's rings is left out
        let cell = parse(feature(serde_json::json!({
            "type": "Polygon", "coordinates": [[[0, 0], [9, 0], [9, 9], [0, 0]], []]
        })));
        assert_eq!(parts(&cell, 0).len(), 1);

        for broken in [
            "",
            "[]",
            r#"{"type": "FeatureCollection", "features": [{"geometry": "#,
            r#"{"geometry": {"type": "Point", "coordinates": [1]}}"#,
            r#"{"geometry": {"type": "LineString", "coordinates": [[1, 2], 3]}}"#,
            r#"{"geometry": {"type": "Polygon", "coordinates": [[[1, 2]], [1, 2]]}}"#,
            r#"{"geometry": {"type": "Point", "coordinates": [[[[[1, 2]]]]]}}"#,
            r#"{"geometry": {"type": "Point", "coordinates": ["1", "2"]}}"#,
        ] {
            assert!(SourceCell::parse(broken.as_bytes()).is_err(), "{broken}");
        }
    }
}
