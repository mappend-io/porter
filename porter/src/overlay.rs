//! Overlays: lines and names from vector files, drawn as transparent PNG
//! tiles to lay over imagery.
//!
//! An overlay's sources are whole files, like Natural Earth's country
//! boundaries: small enough to read once and keep, unlike a layer's packages.
//! That's what lets names be placed well. Tiles are drawn one at a time, but
//! which names show, and where, is decided once for the whole world at each
//! zoom: a name is drawn where it is in every tile it reaches into, and two
//! tiles never disagree about which of two crowded names stays.
//!
//! Names can be asked for in a language, where a source has them in it, and
//! are drawn with the first of the overlay's fonts that has their letters.

use crate::app_state::AppState;
use crate::layer_definition::ClassColor;
use crate::mvt::{clip_line, clip_segment};
use crate::utils::read_error_status;
use crate::vector_source::{
    Bbox, FastMap, GeometryKind, Part, PropValue, PropertyFilter, SourceCell, SourceFeature,
    project,
};
use axum::http::StatusCode;
use bytes::Bytes;
use iri_string::types::UriAbsoluteStr;
use moka::future::Cache;
use rustybuzz::ttf_parser;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, OnceLock};

/// Part of every overlay's hash: bump it when tiles would be drawn differently
const VERSION: u32 = 1;
/// Tiles are this many pixels across, or twice that as `@2x`
pub const TILE_SIZE: u32 = 256;
pub const MAX_ZOOM: u8 = 22;
/// The font names are drawn with, unless an overlay names its own
static BUNDLED_FONT: &[u8] = include_bytes!("../assets/fonts/NotoSans-Medium.ttf");
/// The weight a font that comes in every weight is used at: the bundled
/// font's
const FONT_WEIGHT: f32 = 500.0;
/// Points of a line closer together than this many pixels are drawn as one
const MIN_STEP: f64 = 0.4;
/// Names are kept this many pixels apart
const LABEL_PADDING: f32 = 4.0;
/// A name is this many pixels from the edge of its marker
const MARKER_GAP: f32 = 2.0;
/// Parsed sources are kept up to this many bytes of them
const SOURCES_KEPT: u64 = 512 << 20;

/// The properties Natural Earth's files say these things with, which are
/// read unless an overlay names others: the first of them a file has
mod natural_earth {
    pub const RANK: &[&str] = &["LABELRANK"];
    pub const NAMED_FROM: &[&str] = &["MIN_LABEL", "MIN_ZOOM"];
    pub const NAMED_TO: &[&str] = &["MAX_LABEL"];
    pub const LON: &[&str] = &["LABEL_X", "LONGITUDE"];
    pub const LAT: &[&str] = &["LABEL_Y", "LATITUDE"];
    pub const DRAWN_FROM: &[&str] = &["MIN_ZOOM"];
}

/// The properties to look for: the one an overlay names, or Natural Earth's
fn named<'a>(given: &'a Option<String>, otherwise: &[&'a str]) -> Vec<&'a str> {
    match given {
        Some(name) => vec![name.as_str()],
        None => otherwise.to_vec(),
    }
}

fn white() -> ClassColor {
    ClassColor([255, 255, 255, 255])
}

fn shade(alpha: u8) -> ClassColor {
    ClassColor([0, 0, 0, alpha])
}

/// How a source's lines, and its polygons' outlines, are drawn: white, with
/// a faint dark edge so they show over snow and sand as well as over sea
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct LineStyle {
    pub color: ClassColor,
    /// Pixels
    pub width: f32,
    pub casing_color: ClassColor,
    /// Pixels of casing on each side of the line: 0 for none
    pub casing_width: f32,
    /// Pixels drawn, then left out, and so on, for a dashed line
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub dash: Vec<f32>,
    /// The property with the zoom a feature is drawn from. Without it, from
    /// the source's first.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub min_zoom: Option<String>,
}

impl Default for LineStyle {
    fn default() -> Self {
        LineStyle {
            color: white(),
            width: 1.25,
            casing_color: shade(0x59),
            casing_width: 0.75,
            dash: vec![],
            min_zoom: None,
        }
    }
}

/// The dot a name is put beside, where the feature it names is
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields, default)]
pub struct MarkerStyle {
    /// Pixels
    pub radius: f32,
    pub color: ClassColor,
    pub casing_color: ClassColor,
    /// Pixels of casing around the dot: 0 for none
    pub casing_width: f32,
}

impl Default for MarkerStyle {
    fn default() -> Self {
        MarkerStyle {
            radius: 2.5,
            color: white(),
            casing_color: shade(0xb3),
            casing_width: 1.0,
        }
    }
}

fn default_size() -> f32 {
    12.5
}

fn default_halo_color() -> ClassColor {
    shade(0xb3)
}

fn default_halo_width() -> f32 {
    1.4
}

fn default_wrap() -> f32 {
    9.0
}

/// How a source's features are named: white, with a dark halo. Which
/// properties say where and when are Natural Earth's, where a source has
/// them and the overlay names no others.
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct LabelStyle {
    /// The property with the name. In a language, the property named this
    /// and `_` and the language, as Natural Earth's are: `NAME_ZH`.
    pub text: String,
    /// Pixels
    #[serde(default = "default_size")]
    pub size: f32,
    #[serde(default = "white")]
    pub color: ClassColor,
    #[serde(default = "default_halo_color")]
    pub halo_color: ClassColor,
    /// Pixels of halo around the letters: 0 for none
    #[serde(default = "default_halo_width")]
    pub halo_width: f32,
    #[serde(default)]
    pub uppercase: bool,
    /// Space added between letters, as a fraction of the size
    #[serde(default)]
    pub letter_spacing: f32,
    /// Names longer than this many times the size go on more lines
    #[serde(default = "default_wrap")]
    pub wrap: f32,
    /// A dot where the feature is, with its name beside it rather than on it
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub marker: Option<MarkerStyle>,
    /// The property that ranks names, lowest first, for which of two that
    /// would overlap stays. Without it, names are ranked alike.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rank: Option<String>,
    /// The properties with the zooms a name shows from and to. Without
    /// them, at all the source's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_zoom: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_zoom: Option<String>,
    /// The properties with where the name goes, in degrees. Without them,
    /// the middle of the feature's largest part.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lon: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lat: Option<String>,
}

impl LabelStyle {
    /// The property with names in a language
    fn text_in(&self, language: &str) -> String {
        format!("{}_{}", self.text, language.replace('-', "_"))
    }
}

/// A vector file, and what is drawn of it
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OverlaySource {
    /// A GeoJSON or FlatGeobuf file, in longitude and latitude, as a `file:`
    /// or `s3:` URI
    pub source: String,
    /// Only the features with one of these values for each of these
    /// properties: `{ "FEATURECLA": ["International boundary (verify)"] }`
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub filter: BTreeMap<String, Vec<serde_json::Value>>,
    /// The zooms it's drawn at: all of them, if not given
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_zoom: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_zoom: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub line: Option<LineStyle>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<LabelStyle>,
}

impl OverlaySource {
    fn drawn_at(&self, z: u8) -> bool {
        self.min_zoom.is_none_or(|min| min <= z) && self.max_zoom.is_none_or(|max| z <= max)
    }

    /// The properties drawing it reads, in any of an overlay's languages:
    /// the rest aren't kept. In capitals or small letters, as files have
    /// them.
    fn properties<'a>(&self, languages: impl Iterator<Item = &'a String>) -> PropertyFilter {
        use natural_earth::*;
        let mut names: Vec<String> = self.filter.keys().cloned().collect();
        let mut read = |given: &Option<String>, otherwise: &[&str]| {
            names.extend(named(given, otherwise).into_iter().map(str::to_string));
        };
        if let Some(line) = &self.line {
            read(&line.min_zoom, DRAWN_FROM);
        }
        if let Some(label) = &self.label {
            read(&label.rank, RANK);
            read(&label.min_zoom, NAMED_FROM);
            read(&label.max_zoom, NAMED_TO);
            read(&label.lon, LON);
            read(&label.lat, LAT);
            names.push(label.text.clone());
            names.extend(languages.map(|language| label.text_in(language)));
        }
        PropertyFilter::OnlyInAnyCase(names.into_iter().collect())
    }
}

/// A language an overlay's names can be asked for in
#[derive(Clone, Debug, Default, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct Language {
    /// A font with the letters of its names that the overlay's font lacks,
    /// as a `file:` or `s3:` URI
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
}

/// An overlay: a config file with `overlay`, its sources, drawn in order
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct OverlayDefinition {
    #[serde(skip)]
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub overlay: Vec<OverlaySource>,
    /// A TrueType or OpenType font to draw names with instead of the bundled
    /// one (Noto Sans: Latin, Greek and Cyrillic), as a `file:` or `s3:` URI
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub font: Option<String>,
    /// The languages its names can be asked for in, as its sources'
    /// properties are named for them: `zh` for `NAME_ZH`
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub languages: BTreeMap<String, Language>,
    /// Any number. Changing it changes the overlay's hash, so clients fetch
    /// new tiles when a source file changes.
    #[serde(default)]
    pub version: i32,
}

impl OverlayDefinition {
    pub fn validate(&self) -> Result<(), String> {
        if self.overlay.is_empty() {
            return Err("An overlay needs a source to draw".to_string());
        }
        let readable = |field: &str, uri: &str| {
            let scheme = UriAbsoluteStr::new(uri)
                .map_err(|e| format!("{field} {uri:?} is not an absolute URI: {e}"))?
                .scheme_str()
                .to_string();
            match scheme.as_str() {
                "file" | "s3" => Ok(()),
                _ => Err(format!("{field} {uri:?} must be a file: or s3: URI")),
            }
        };
        if let Some(font) = &self.font {
            readable("font", font)?;
        }
        for (language, of) in &self.languages {
            // Part of a tile's path, and of a property's name
            let letters = language
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-');
            let starts = language.starts_with(|c: char| c.is_ascii_alphabetic());
            if !letters || !starts || language.len() > 16 {
                return Err(format!(
                    "Language {language:?} must be a letter, then up to 15 letters, digits or -"
                ));
            }
            if let Some(font) = &of.font {
                readable(&format!("The font of language {language}"), font)?;
            }
        }
        let sized = |what: &str, value: f32, least: f32| match value.is_finite() && value >= least {
            true => Ok(()),
            false => Err(format!("{what} {value} must be {least} or more")),
        };
        for source in &self.overlay {
            readable("source", &source.source)?;
            if source.line.is_none() && source.label.is_none() {
                return Err(format!(
                    "Source {} needs a line or a label to be drawn with",
                    source.source
                ));
            }
            if let (Some(min), Some(max)) = (source.min_zoom, source.max_zoom)
                && min > max
            {
                return Err(format!(
                    "Source {}'s minZoom is above its maxZoom",
                    source.source
                ));
            }
            if let Some(line) = &source.line {
                sized("A line's width", line.width, 0.1)?;
                sized("A line's casingWidth", line.casing_width, 0.0)?;
                for dash in &line.dash {
                    sized("A line's dash", *dash, 0.1)?;
                }
                if line.dash.len() % 2 == 1 {
                    return Err("A line's dash needs an even number of lengths".to_string());
                }
            }
            if let Some(label) = &source.label {
                if label.text.is_empty() {
                    return Err("A label's text must name a property".to_string());
                }
                sized("A label's size", label.size, 4.0)?;
                sized("A label's haloWidth", label.halo_width, 0.0)?;
                sized("A label's wrap", label.wrap, 1.0)?;
                sized("A label's letterSpacing", label.letter_spacing, 0.0)?;
                if let Some(marker) = &label.marker {
                    sized("A marker's radius", marker.radius, 0.5)?;
                    sized("A marker's casingWidth", marker.casing_width, 0.0)?;
                }
            }
        }
        Ok(())
    }

    /// What is kept of a source file: the properties that any of the sources
    /// drawn from it reads, and whether only where its names go, since none
    /// of them draws its lines. A file listed twice, to draw some of its
    /// features one way and some another, is read once.
    fn kept_of(&self, uri: &str) -> (PropertyFilter, bool) {
        let from_it = || self.overlay.iter().filter(|source| source.source == uri);
        let mut names = BTreeSet::new();
        for source in from_it() {
            if let PropertyFilter::OnlyInAnyCase(read) = source.properties(self.languages.keys()) {
                names.extend(read);
            }
        }
        let only_named = from_it().all(|source| source.line.is_none());
        (PropertyFilter::OnlyInAnyCase(names), only_named)
    }

    /// The fonts its names are drawn with in a language, first to last, with
    /// `None` for the bundled one: its own or the bundled one, then the
    /// language's, for the letters that one lacks, then the bundled one in
    /// any case
    fn fonts_in(&self, language: Option<&str>) -> Vec<Option<&String>> {
        let of_language = language
            .and_then(|language| self.languages.get(language))
            .and_then(|language| language.font.as_ref());
        let mut fonts = vec![self.font.as_ref()];
        fonts.extend(of_language.map(Some));
        if self.font.is_some() {
            fonts.push(None);
        }
        fonts
    }

    /// Changes whenever a tile would
    pub fn hash(&self) -> String {
        let json = serde_json::to_vec(self).expect("Serialization for hash failed");
        let mut hasher = blake3::Hasher::new();
        hasher.update(&VERSION.to_le_bytes());
        hasher.update(&json);
        hasher.finalize().to_hex()[..16].to_string()
    }

    /// Where its tiles are served, under the base URL: `{z}/{x}/{y}.png`
    /// under this, or under this and a language
    pub fn path(&self) -> String {
        format!("overlay/{}/{}", self.id, self.hash())
    }
}

/// Where a property is among a cell's keys: the first of `names` it has, as
/// written or in other case
fn key(cell: &SourceCell, names: &[&str]) -> Option<u32> {
    let exact = |name: &&str| cell.keys.iter().position(|key| key == name);
    let cased = |name: &&str| {
        cell.keys
            .iter()
            .position(|key| key.eq_ignore_ascii_case(name))
    };
    let index = names
        .iter()
        .find_map(|name| exact(name).or_else(|| cased(name)))?;
    Some(index as u32)
}

fn property<'c>(
    cell: &'c SourceCell,
    feature: &SourceFeature,
    key: Option<u32>,
) -> Option<&'c PropValue> {
    let key = key?;
    let tags = &cell.tags[feature.tags.0 as usize..feature.tags.1 as usize];
    let tag = tags.iter().find(|tag| tag[0] == key)?;
    Some(&cell.values[tag[1] as usize])
}

fn number(value: &PropValue) -> Option<f64> {
    match value {
        PropValue::Int(v) => Some(*v as f64),
        PropValue::UInt(v) => Some(*v as f64),
        PropValue::Double(v) => Some(*v),
        _ => None,
    }
}

/// Whether a feature has one of a filter's values for each of its properties
struct Filter<'a>(Vec<(Option<u32>, &'a Vec<serde_json::Value>)>);

impl<'a> Filter<'a> {
    fn new(cell: &SourceCell, source: &'a OverlaySource) -> Self {
        let keyed = |(name, values): (&String, &'a Vec<serde_json::Value>)| {
            (key(cell, &[name.as_str()]), values)
        };
        Filter(source.filter.iter().map(keyed).collect())
    }

    fn passes(&self, cell: &SourceCell, feature: &SourceFeature) -> bool {
        self.0.iter().all(|&(key, values)| {
            let Some(value) = property(cell, feature, key) else {
                return false;
            };
            values.iter().any(|wanted| match (value, wanted) {
                (PropValue::String(s), serde_json::Value::String(wanted)) => s == wanted,
                (PropValue::Bool(b), serde_json::Value::Bool(wanted)) => b == wanted,
                (value, wanted) => number(value).is_some() && number(value) == wanted.as_f64(),
            })
        })
    }
}

/// Where a feature's name goes without being told: its point, the middle of
/// its longest line, or the middle of its largest ring
fn anchor(cell: &SourceCell, feature: &SourceFeature) -> Option<[f64; 2]> {
    let parts = (feature.parts.0..feature.parts.1).map(|part| cell.part_coords(part));
    match feature.kind {
        GeometryKind::Point => parts.flatten().next().copied(),
        GeometryKind::Line => {
            // Halfway along the longest of its lines
            let step = |pair: &[[f64; 2]]| (pair[1][0] - pair[0][0]).hypot(pair[1][1] - pair[0][1]);
            let length = |part: &&[[f64; 2]]| part.windows(2).map(step).sum::<f64>();
            let longest = parts.max_by(|a, b| length(a).total_cmp(&length(b)))?;
            let mut left = length(&longest) / 2.0;
            for pair in longest.windows(2) {
                let step = step(pair);
                if step >= left && step > 0.0 {
                    let along = left / step;
                    let between = |i: usize| pair[0][i] + (pair[1][i] - pair[0][i]) * along;
                    return Some([between(0), between(1)]);
                }
                left -= step;
            }
            longest.first().copied()
        }
        GeometryKind::Polygon => {
            // The area-weighted middle of the ring with the most area
            let mut best: Option<(f64, [f64; 2])> = None;
            for ring in parts {
                // From its first point, not the corner of the world: the
                // sums of a small ring would be lost in those of where it is
                let Some(&[x0, y0]) = ring.first() else {
                    continue;
                };
                let (mut area, mut x, mut y) = (0.0, 0.0, 0.0);
                for (i, a) in ring.iter().enumerate() {
                    let b = ring[(i + 1) % ring.len()];
                    let (a, b) = ([a[0] - x0, a[1] - y0], [b[0] - x0, b[1] - y0]);
                    let cross = a[0] * b[1] - b[0] * a[1];
                    area += cross;
                    x += (a[0] + b[0]) * cross;
                    y += (a[1] + b[1]) * cross;
                }
                if area != 0.0 && best.is_none_or(|(most, _)| area.abs() > most) {
                    let middle = [x0 + x / (3.0 * area), y0 + y / (3.0 * area)];
                    best = Some((area.abs(), middle));
                }
            }
            best.map(|(_, middle)| middle)
        }
    }
}

/// A source that is only named, as its names need it: each feature as the
/// point its name goes at, with its properties. A country's outline is
/// thousands of points nothing would be drawn from.
fn anchors(cell: SourceCell) -> SourceCell {
    let mut reduced = SourceCell::default();
    for feature in &cell.features {
        let Some(point) = anchor(&cell, feature) else {
            continue;
        };
        let part = reduced.parts.len() as u32;
        reduced.coords.push(point);
        reduced.parts.push(Part {
            end: reduced.coords.len() as u32,
            exterior: false,
        });
        let bbox = Bbox {
            min: point,
            max: point,
        };
        reduced.bbox.union(&bbox);
        reduced.features.push(SourceFeature {
            id: feature.id,
            kind: GeometryKind::Point,
            parts: (part, part + 1),
            tags: feature.tags,
            bbox,
        });
    }
    SourceCell {
        keys: cell.keys,
        values: cell.values,
        tags: cell.tags,
        ..reduced
    }
}

/// The fonts names are drawn with: each letter with the first that has it
struct Fonts<'a>(Vec<rustybuzz::Face<'a>>);

impl<'a> Fonts<'a> {
    fn new(files: &'a [Bytes]) -> Result<Self, String> {
        let weight = rustybuzz::Variation {
            tag: ttf_parser::Tag::from_bytes(b"wght"),
            value: FONT_WEIGHT,
        };
        let face = |file: &'a Bytes| {
            let mut face = rustybuzz::Face::from_slice(file, 0).ok_or("A font isn't a font")?;
            face.set_variations(&[weight]);
            Ok(face)
        };
        files
            .iter()
            .map(face)
            .collect::<Result<_, String>>()
            .map(Fonts)
    }

    /// The font a letter is drawn with: the one the letters before it are
    /// in, if it has this one too, so that a name changes font as little as
    /// it can
    fn of(&self, letter: char, before: Option<usize>) -> Option<usize> {
        let has = |font: &usize| self.0[*font].glyph_index(letter).is_some();
        before.filter(has).or_else(|| (0..self.0.len()).find(has))
    }
}

/// A glyph of a name: which font it's of, and where its origin is from the
/// name's middle, in pixels
#[derive(Clone, Copy, Debug, PartialEq)]
struct Glyph {
    font: u8,
    id: u16,
    x: f32,
    y: f32,
}

/// Letters that take no room and that no font need have
fn unseen(letter: char) -> bool {
    letter.is_whitespace()
        || matches!(letter, '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}')
}

/// Whether a line reads from the right: its first letter is Hebrew, Arabic or
/// of another script that does
fn right_to_left(line: &str) -> bool {
    let from_right = |letter: char| matches!(letter as u32, 0x0590..=0x08ff | 0xfb1d..=0xfdff | 0xfe70..=0xfeff | 0x10800..=0x10fff | 0x1e800..=0x1efff);
    line.chars()
        .find(|letter| letter.is_alphabetic())
        .is_some_and(from_right)
}

/// A line of a name's glyphs, from its left end, and its width. `None` if
/// no font has one of its letters.
fn shape(fonts: &Fonts, line: &str, size: f32, tracking: f32) -> Option<(Vec<Glyph>, f32)> {
    // Runs of letters in one font
    let mut runs: Vec<(usize, String)> = vec![];
    for letter in line.chars() {
        let before = runs.last().map(|run| run.0);
        match (fonts.of(letter, before), runs.last_mut()) {
            (Some(font), Some(run)) if run.0 == font => run.1.push(letter),
            (Some(font), _) => runs.push((font, letter.to_string())),
            (None, _) if unseen(letter) => {}
            (None, _) => return None,
        }
    }
    // Each run comes out of shaping in the order it's read on the page. In a
    // line read from the right, so do the runs: the first is rightmost.
    if right_to_left(line) {
        runs.reverse();
    }
    let mut glyphs = vec![];
    let mut pen = 0.0;
    for (font, text) in runs {
        let face = &fonts.0[font];
        let scale = size / face.units_per_em() as f32;
        let mut buffer = rustybuzz::UnicodeBuffer::new();
        buffer.push_str(&text);
        let shaped = rustybuzz::shape(face, &[], buffer);
        for (info, position) in shaped.glyph_infos().iter().zip(shaped.glyph_positions()) {
            glyphs.push(Glyph {
                font: font as u8,
                id: info.glyph_id as u16,
                x: pen + position.x_offset as f32 * scale,
                y: -position.y_offset as f32 * scale,
            });
            pen += position.x_advance as f32 * scale + tracking;
        }
    }
    Some((glyphs, (pen - tracking).max(0.0)))
}

/// Whether lines can be broken before and after a letter: Chinese, Japanese
/// and Korean are written without spaces
fn breaks_anywhere(letter: char) -> bool {
    matches!(letter as u32, 0x2e80..=0x9fff | 0xac00..=0xd7af | 0xf900..=0xfaff | 0xff00..=0xffef | 0x20000..=0x3ffff)
}

/// The pieces of a name that lines aren't broken within, and whether a
/// space comes before each
fn pieces(text: &str) -> Vec<(String, bool)> {
    let mut pieces: Vec<(String, bool)> = vec![];
    for word in text.split_whitespace() {
        let mut spaced = !pieces.is_empty();
        let mut open = false;
        for letter in word.chars() {
            let alone = breaks_anywhere(letter);
            match pieces.last_mut() {
                Some(piece) if open && !alone => piece.0.push(letter),
                _ => pieces.push((letter.to_string(), spaced)),
            }
            open = !alone;
            spaced = false;
        }
    }
    pieces
}

/// A name's glyphs, laid out in lines around its middle, and half its width
/// and height. `None` if no font has one of its letters.
fn layout(
    fonts: &Fonts,
    text: &str,
    style: &LabelStyle,
    ratio: f32,
) -> Option<(Vec<Glyph>, [f32; 2])> {
    let size = style.size * ratio;
    let tracking = style.letter_spacing * size;
    let text = match style.uppercase {
        true => text.to_uppercase(),
        false => text.to_string(),
    };

    // As much to a line as fits
    let longest = style.wrap * size;
    let mut lines: Vec<String> = vec![];
    for (piece, spaced) in pieces(&text) {
        let Some(line) = lines.last_mut() else {
            lines.push(piece);
            continue;
        };
        let longer = match spaced {
            true => format!("{line} {piece}"),
            false => format!("{line}{piece}"),
        };
        match shape(fonts, &longer, size, tracking)?.1 <= longest {
            true => *line = longer,
            false => lines.push(piece),
        }
    }

    // Lines are set as the first font's are, whichever fonts their letters
    // are in
    let first = fonts.0.first()?;
    let scale = size / first.units_per_em() as f32;
    let (ascent, descent) = (
        first.ascender() as f32 * scale,
        -first.descender() as f32 * scale,
    );
    let line_height = size * 1.2;
    let height = lines.len() as f32 * line_height;
    let mut glyphs = vec![];
    let mut widest = 0.0f32;
    for (i, line) in lines.iter().enumerate() {
        let (shaped, width) = shape(fonts, line, size, tracking)?;
        widest = widest.max(width);
        let baseline = -height / 2.0
            + (line_height - ascent - descent) / 2.0
            + ascent
            + i as f32 * line_height;
        glyphs.extend(shaped.into_iter().map(|glyph| Glyph {
            x: glyph.x - width / 2.0,
            y: glyph.y + baseline,
            ..glyph
        }));
    }
    Some((glyphs, [widest / 2.0, height / 2.0]))
}

/// A name of a source, as it's drawn wherever it is
#[derive(Clone, Debug)]
struct Name {
    /// Where it is, as fractions of the world
    place: [f64; 2],
    /// The zooms it shows at
    zooms: [f64; 2],
    glyphs: Vec<Glyph>,
    /// Half its width and height, halo and all
    half: [f32; 2],
}

/// A source's names in a language, in the order they're placed in
#[derive(Debug, Default)]
struct SourceNames {
    names: Vec<Name>,
    /// How many are in the source's own language because no font has the
    /// letters of the one asked for
    unwritten: usize,
    /// How many aren't shown at all, because no font has their letters in
    /// the source's own language either
    unshown: usize,
}

impl SourceNames {
    fn weight(&self) -> usize {
        let glyphs: usize = self.names.iter().map(|name| name.glyphs.len()).sum();
        self.names.len() * size_of::<Name>() + glyphs * size_of::<Glyph>()
    }
}

/// The names of a source's features, in a language where they have one,
/// laid out, and in order: those that rank first, then by name
fn names(
    source: &OverlaySource,
    cell: &SourceCell,
    fonts: &[Bytes],
    language: Option<&str>,
    ratio: u8,
) -> Result<SourceNames, String> {
    use natural_earth::*;
    let Some(style) = &source.label else {
        return Ok(SourceNames::default());
    };
    let fonts = Fonts::new(fonts)?;
    let filter = Filter::new(cell, source);
    let own = key(cell, &[style.text.as_str()]);
    let local = language.and_then(|language| key(cell, &[style.text_in(language).as_str()]));
    let rank = key(cell, &named(&style.rank, RANK));
    let zooms = [
        key(cell, &named(&style.min_zoom, NAMED_FROM)),
        key(cell, &named(&style.max_zoom, NAMED_TO)),
    ];
    let place = [
        key(cell, &named(&style.lon, LON)),
        key(cell, &named(&style.lat, LAT)),
    ];

    // (rank, name in the source's own language, name)
    let mut ranked: Vec<(f64, &str, Name)> = vec![];
    let (mut unwritten, mut unshown) = (0, 0);
    let halo = style.halo_width * ratio as f32;
    for feature in &cell.features {
        if !filter.passes(cell, feature) {
            continue;
        }
        let text = |key: Option<u32>| match property(cell, feature, key) {
            Some(PropValue::String(name)) if !name.trim().is_empty() => Some(name.as_str()),
            _ => None,
        };
        let (own, local) = (text(own), text(local));
        let Some(sorted_as) = own.or(local) else {
            continue;
        };
        let read = |key: Option<u32>| property(cell, feature, key).and_then(number);
        let given = read(place[0]).zip(read(place[1]));
        let Some(place) = given
            .map(|(lon, lat)| project(lon, lat))
            .or_else(|| anchor(cell, feature))
        else {
            continue;
        };
        let written = |name: &str| layout(&fonts, name, style, ratio as f32);
        let in_language = local.and_then(written);
        unwritten += (local.is_some() && in_language.is_none()) as usize;
        let Some((glyphs, half)) = in_language.or_else(|| own.and_then(written)) else {
            unshown += 1;
            continue;
        };
        if glyphs.is_empty() {
            continue;
        }
        let name = Name {
            place,
            zooms: [
                read(zooms[0]).unwrap_or(f64::NEG_INFINITY),
                read(zooms[1]).unwrap_or(f64::INFINITY),
            ],
            glyphs,
            half: [half[0] + halo, half[1] + halo],
        };
        ranked.push((read(rank).unwrap_or(f64::MAX), sorted_as, name));
    }
    // The same order every time, whatever order the source has them in, and
    // in every language
    ranked.sort_by(|a, b| {
        a.0.total_cmp(&b.0)
            .then_with(|| a.1.cmp(b.1))
            .then_with(|| a.2.place[0].total_cmp(&b.2.place[0]))
            .then_with(|| a.2.place[1].total_cmp(&b.2.place[1]))
    });
    Ok(SourceNames {
        names: ranked.into_iter().map(|(_, _, name)| name).collect(),
        unwritten,
        unshown,
    })
}

/// A name that is shown at a zoom, and where: its middle, in pixels of the
/// world at that zoom
#[derive(Clone, Copy, Debug)]
struct PlacedLabel {
    /// Which of the overlay's sources it's of, and which of its names
    source: u16,
    name: u32,
    center: [f64; 2],
    /// Where its marker is, if it has one
    marker: Option<[f64; 2]>,
}

/// What's around a point of the world, in pixels
fn about(center: [f64; 2], half: [f32; 2], padding: f32) -> Bbox {
    let half = [(half[0] + padding) as f64, (half[1] + padding) as f64];
    Bbox {
        min: [center[0] - half[0], center[1] - half[1]],
        max: [center[0] + half[0], center[1] + half[1]],
    }
}

impl MarkerStyle {
    /// How far a marker reaches from its middle, in pixels
    fn reach(&self, ratio: u8) -> f32 {
        (self.radius + self.casing_width) * ratio as f32
    }
}

/// How far along x something is seen from where it is: there, and once
/// around the world either way
fn around(world: f64) -> impl Iterator<Item = f64> {
    [0.0, -world, world].into_iter()
}

fn shifted(bounds: &Bbox, x: f64) -> Bbox {
    Bbox {
        min: [bounds.min[0] + x, bounds.min[1]],
        max: [bounds.max[0] + x, bounds.max[1]],
    }
}

/// The room names and markers have taken at a zoom, to look up what a new
/// one would run into without going through them all
struct Taken {
    world: f64,
    boxes: Vec<Bbox>,
    /// The boxes in each square of the world, `SQUARE` pixels across
    squares: FastMap<(i64, i64), Vec<u32>>,
}

impl Taken {
    const SQUARE: f64 = 128.0;

    fn squares(bounds: &Bbox) -> impl Iterator<Item = (i64, i64)> {
        let square = |v: f64| (v / Self::SQUARE).floor() as i64;
        let (xs, ys) = (
            square(bounds.min[0])..=square(bounds.max[0]),
            square(bounds.min[1])..=square(bounds.max[1]),
        );
        xs.flat_map(move |x| ys.clone().map(move |y| (x, y)))
    }

    /// Whether nothing is where `bounds` is: around the world too, since a
    /// name by the antimeridian is beside those on its other side
    fn clear(&self, bounds: &Bbox) -> bool {
        around(self.world).all(|shift| {
            let bounds = shifted(bounds, shift);
            Self::squares(&bounds).all(|square| {
                let here = self.squares.get(&square).map(Vec::as_slice).unwrap_or(&[]);
                here.iter()
                    .all(|taken| !self.boxes[*taken as usize].intersects(&bounds))
            })
        })
    }

    fn take(&mut self, bounds: Bbox) {
        let index = self.boxes.len() as u32;
        for square in Self::squares(&bounds) {
            self.squares.entry(square).or_default().push(index);
        }
        self.boxes.push(bounds);
    }
}

/// The names shown at a zoom, and the sources' names they are among: kept
/// together, since one says which of the other
#[derive(Debug)]
struct Placed {
    names: Vec<Arc<SourceNames>>,
    labels: Vec<PlacedLabel>,
}

/// The names shown at zoom `z`, of all the overlay's sources together.
/// Wherever two would overlap, the one that stays is of the source listed
/// first, or the one that ranks first in their source.
fn place_labels(
    definition: &OverlayDefinition,
    names: &[Arc<SourceNames>],
    z: u8,
    ratio: u8,
) -> Vec<PlacedLabel> {
    let world = (1u64 << z) as f64 * (TILE_SIZE * ratio as u32) as f64;
    let padding = LABEL_PADDING * ratio as f32;
    let mut taken = Taken {
        world,
        boxes: vec![],
        squares: FastMap::default(),
    };
    let mut placed = vec![];
    for (index, (source, names)) in definition.overlay.iter().zip(names).enumerate() {
        let Some(style) = source.label.as_ref().filter(|_| source.drawn_at(z)) else {
            continue;
        };
        for (name_index, name) in names.names.iter().enumerate() {
            if name.zooms[0] > z as f64 || name.zooms[1] < z as f64 {
                continue;
            }
            let at = [name.place[0] * world, name.place[1] * world];
            // On its place, or beside its marker: whichever side has room
            let (centers, marker) = match &style.marker {
                None => (vec![at], None),
                Some(marker) => {
                    let reach = marker.reach(ratio);
                    let gap = reach + MARKER_GAP * ratio as f32;
                    let (dx, dy) = ((gap + name.half[0]) as f64, (gap + name.half[1]) as f64);
                    let beside = vec![
                        [at[0] + dx, at[1]],
                        [at[0] - dx, at[1]],
                        [at[0], at[1] - dy],
                        [at[0], at[1] + dy],
                    ];
                    (beside, Some(about(at, [reach; 2], 0.0)))
                }
            };
            if marker.is_some_and(|marker| !taken.clear(&marker)) {
                continue;
            }
            let room = |center: &[f64; 2]| taken.clear(&about(*center, name.half, padding));
            let Some(center) = centers.into_iter().find(room) else {
                continue;
            };
            taken.take(about(center, name.half, 0.0));
            if let Some(marker) = marker {
                taken.take(marker);
            }
            placed.push(PlacedLabel {
                source: index as u16,
                name: name_index as u32,
                center,
                marker: marker.map(|_| at),
            });
        }
    }
    placed
}

/// Adds the dashes of a line that are inside `clip` to `path`. `pattern` is
/// the lengths drawn and left out in turn, measured from the line's start:
/// so a line's dashes are where they are whichever tile they're drawn in,
/// and carry on across the tiles' edges.
fn dash_line(points: &[[f64; 2]], clip: &Bbox, pattern: &[f64], path: &mut tiny_skia::PathBuilder) {
    let period: f64 = pattern.iter().sum();
    if period <= 0.0 {
        return;
    }
    // How far along the line the segment at hand starts, and where the last
    // dash drawn ended, to carry it on around a corner
    let mut along = 0.0;
    let mut drawn_to: Option<f64> = None;
    for pair in points.windows(2) {
        let (start, delta) = (pair[0], [pair[1][0] - pair[0][0], pair[1][1] - pair[0][1]]);
        let length = delta[0].hypot(delta[1]);
        if length == 0.0 {
            continue;
        }
        if let Some((from, to)) = clip_segment(pair[0], pair[1], clip) {
            let reached =
                |point: [f64; 2]| along + (point[0] - start[0]).hypot(point[1] - start[1]);
            let at = |distance: f64| {
                let t = (distance - along) / length;
                [start[0] + t * delta[0], start[1] + t * delta[1]]
            };
            let (mut distance, end) = (reached(from), reached(to));
            while distance < end {
                // Which stretch of the pattern this is in, and where it ends
                let mut phase = distance.rem_euclid(period);
                let mut stretch = 0;
                while stretch + 1 < pattern.len() && phase >= pattern[stretch] {
                    phase -= pattern[stretch];
                    stretch += 1;
                }
                // Always onward, however rounding falls
                let next = (distance + (pattern[stretch] - phase).max(1e-6)).min(end);
                if stretch % 2 == 0 {
                    if drawn_to != Some(distance) {
                        let [x, y] = at(distance);
                        path.move_to(x as f32, y as f32);
                    }
                    let [x, y] = at(next);
                    path.line_to(x as f32, y as f32);
                    drawn_to = Some(next);
                }
                distance = next;
            }
        }
        along += length;
    }
}

fn paint(color: ClassColor) -> tiny_skia::Paint<'static> {
    let [r, g, b, a] = color.0;
    let mut paint = tiny_skia::Paint::default();
    paint.set_color_rgba8(r, g, b, a);
    paint.anti_alias = true;
    paint
}

/// A glyph's outline, into a path: scaled, moved, and turned y down
struct Outline<'a> {
    path: &'a mut tiny_skia::PathBuilder,
    origin: [f32; 2],
    scale: f32,
}

impl Outline<'_> {
    fn at(&self, x: f32, y: f32) -> (f32, f32) {
        (
            self.origin[0] + x * self.scale,
            self.origin[1] - y * self.scale,
        )
    }
}

impl ttf_parser::OutlineBuilder for Outline<'_> {
    fn move_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.at(x, y);
        self.path.move_to(x, y);
    }

    fn line_to(&mut self, x: f32, y: f32) {
        let (x, y) = self.at(x, y);
        self.path.line_to(x, y);
    }

    fn quad_to(&mut self, x1: f32, y1: f32, x: f32, y: f32) {
        let ((x1, y1), (x, y)) = (self.at(x1, y1), self.at(x, y));
        self.path.quad_to(x1, y1, x, y);
    }

    fn curve_to(&mut self, x1: f32, y1: f32, x2: f32, y2: f32, x: f32, y: f32) {
        let ((x1, y1), (x2, y2), (x, y)) = (self.at(x1, y1), self.at(x2, y2), self.at(x, y));
        self.path.cubic_to(x1, y1, x2, y2, x, y);
    }

    fn close(&mut self) {
        self.path.close();
    }
}

/// Tile `z`/`x`/`y` as a PNG, or `None` if nothing is in it
fn render(
    definition: &OverlayDefinition,
    sources: &[Arc<SourceCell>],
    names: &[Arc<SourceNames>],
    labels: &[PlacedLabel],
    fonts: &[Bytes],
    (z, x, y): (u8, u32, u32),
    ratio: u8,
) -> Result<Option<Vec<u8>>, String> {
    use natural_earth::DRAWN_FROM;
    let pixels = TILE_SIZE * ratio as u32;
    let size = pixels as f64;
    let tiles = (1u64 << z) as f64;
    let scale = tiles * size;
    let origin = [x as f64 / tiles, y as f64 / tiles];
    let mut pixmap = tiny_skia::Pixmap::new(pixels, pixels).ok_or("No tile to draw on")?;
    let identity = tiny_skia::Transform::identity();
    let mut drawn = false;

    let mut local: Vec<[f64; 2]> = vec![];
    for (source, cell) in definition.overlay.iter().zip(sources) {
        let Some(style) = source.line.as_ref().filter(|_| source.drawn_at(z)) else {
            continue;
        };
        // What's drawn reaches past the line itself, into tiles beside it
        let reach = ((style.width / 2.0 + style.casing_width) * ratio as f32 + 1.0) as f64;
        let clip = Bbox {
            min: [-reach; 2],
            max: [size + reach; 2],
        };
        let bounds = Bbox {
            min: [origin[0] - reach / scale, origin[1] - reach / scale],
            max: [
                origin[0] + (size + reach) / scale,
                origin[1] + (size + reach) / scale,
            ],
        };
        if !cell.bbox.intersects(&bounds) {
            continue;
        }
        let filter = Filter::new(cell, source);
        let from = key(cell, &named(&style.min_zoom, DRAWN_FROM));
        let dashes: Vec<f64> = style
            .dash
            .iter()
            .map(|dash| (dash * ratio as f32) as f64)
            .collect();
        let mut path = tiny_skia::PathBuilder::new();
        for feature in &cell.features {
            let drawn_as_lines = feature.kind != GeometryKind::Point;
            if !drawn_as_lines || !feature.bbox.intersects(&bounds) || !filter.passes(cell, feature)
            {
                continue;
            }
            let from = property(cell, feature, from).and_then(number);
            if from.is_some_and(|from| from > z as f64) {
                continue;
            }
            for part in feature.parts.0..feature.parts.1 {
                // Detail finer than a pixel isn't seen, only paid for. It's
                // left out from the line's start, not from where a tile
                // cuts it, so that every tile draws the same line.
                local.clear();
                let points = cell.part_coords(part);
                for (i, p) in points.iter().enumerate() {
                    let point = [(p[0] - origin[0]) * scale, (p[1] - origin[1]) * scale];
                    let far = local.last().is_none_or(|last| {
                        (point[0] - last[0]).abs().max((point[1] - last[1]).abs()) >= MIN_STEP
                    });
                    if far || i + 1 == points.len() {
                        local.push(point);
                    }
                }
                if !dashes.is_empty() {
                    dash_line(&local, &clip, &dashes, &mut path);
                    continue;
                }
                clip_line(&local, &clip, |points| {
                    path.move_to(points[0][0] as f32, points[0][1] as f32);
                    for point in &points[1..] {
                        path.line_to(point[0] as f32, point[1] as f32);
                    }
                });
            }
        }
        let Some(path) = path.finish() else {
            continue;
        };
        let stroke = |width: f32| tiny_skia::Stroke {
            width: width * ratio as f32,
            line_cap: tiny_skia::LineCap::Round,
            line_join: tiny_skia::LineJoin::Round,
            ..Default::default()
        };
        if style.casing_width > 0.0 && style.casing_color.0[3] > 0 {
            let casing = stroke(style.width + 2.0 * style.casing_width);
            pixmap.stroke_path(&path, &paint(style.casing_color), &casing, identity, None);
        }
        pixmap.stroke_path(
            &path,
            &paint(style.color),
            &stroke(style.width),
            identity,
            None,
        );
        drawn = true;
    }

    let tile = Bbox {
        min: [x as f64 * size, y as f64 * size],
        max: [(x + 1) as f64 * size, (y + 1) as f64 * size],
    };
    // Only outlines are read of the fonts here: no need to ready them for
    // setting text, as `Fonts` does
    let mut faces: Vec<Option<ttf_parser::Face>> = vec![None; fonts.len()];
    let fill = tiny_skia::FillRule::Winding;
    for label in labels {
        let source = &definition.overlay[label.source as usize];
        let Some(style) = &source.label else {
            continue;
        };
        let name = &names[label.source as usize].names[label.name as usize];
        // What reaches across the antimeridian is drawn on both sides of it
        if let (Some(at), Some(marker)) = (label.marker, &style.marker) {
            let bounds = about(at, [marker.reach(ratio) + 1.0; 2], 0.0);
            for shift in around(scale).filter(|shift| shifted(&bounds, *shift).intersects(&tile)) {
                let (cx, cy) = (
                    (at[0] + shift - tile.min[0]) as f32,
                    (at[1] - tile.min[1]) as f32,
                );
                let circle = |radius: f32| tiny_skia::PathBuilder::from_circle(cx, cy, radius);
                if let Some(casing) = circle(marker.reach(ratio))
                    .filter(|_| marker.casing_width > 0.0 && marker.casing_color.0[3] > 0)
                {
                    pixmap.fill_path(&casing, &paint(marker.casing_color), fill, identity, None);
                }
                if let Some(dot) = circle(marker.radius * ratio as f32) {
                    pixmap.fill_path(&dot, &paint(marker.color), fill, identity, None);
                }
                drawn = true;
            }
        }

        let mut path = tiny_skia::PathBuilder::new();
        let bounds = about(label.center, name.half, 1.0);
        for shift in around(scale).filter(|shift| shifted(&bounds, *shift).intersects(&tile)) {
            for glyph in &name.glyphs {
                let font = glyph.font as usize;
                if faces[font].is_none() {
                    let mut face = ttf_parser::Face::parse(&fonts[font], 0)
                        .map_err(|e| format!("A font isn't a font: {e}"))?;
                    face.set_variation(ttf_parser::Tag::from_bytes(b"wght"), FONT_WEIGHT);
                    faces[font] = Some(face);
                }
                let Some(face) = &faces[font] else {
                    continue;
                };
                let mut outline = Outline {
                    path: &mut path,
                    origin: [
                        (label.center[0] + shift - tile.min[0]) as f32 + glyph.x,
                        (label.center[1] - tile.min[1]) as f32 + glyph.y,
                    ],
                    scale: style.size * ratio as f32 / face.units_per_em() as f32,
                };
                face.outline_glyph(ttf_parser::GlyphId(glyph.id), &mut outline);
            }
        }
        let Some(path) = path.finish() else {
            continue;
        };
        let halo_width = style.halo_width * ratio as f32;
        if halo_width > 0.0 && style.halo_color.0[3] > 0 {
            let halo = tiny_skia::Stroke {
                width: 2.0 * halo_width,
                line_join: tiny_skia::LineJoin::Round,
                ..Default::default()
            };
            pixmap.stroke_path(&path, &paint(style.halo_color), &halo, identity, None);
        }
        pixmap.fill_path(&path, &paint(style.color), fill, identity, None);
        drawn = true;
    }

    if !drawn {
        return Ok(None);
    }
    pixmap.encode_png().map(Some).map_err(|e| e.to_string())
}

/// A tile with nothing in it: most of the world's, at close zooms
fn empty_tile(ratio: u8) -> Bytes {
    static EMPTY: [OnceLock<Bytes>; 2] = [OnceLock::new(), OnceLock::new()];
    EMPTY[(ratio as usize - 1).min(1)]
        .get_or_init(|| {
            let pixels = TILE_SIZE * ratio as u32;
            let pixmap = tiny_skia::Pixmap::new(pixels, pixels).expect("a tile's size");
            Bytes::from(pixmap.encode_png().expect("encoding to memory"))
        })
        .clone()
}

/// An overlay's hash, a language or none, a zoom, x, y and a pixel ratio
type TileKey = (String, String, u8, u32, u32, u8);

/// Overlays' sources, their names, where those go, and their tiles
#[derive(Clone)]
pub struct Overlays {
    /// Parsed source files, by overlay hash and URI
    sources: Cache<String, Arc<SourceCell>>,
    /// Font files, by overlay hash and URI
    fonts: Cache<String, Bytes>,
    /// A source's names laid out, by overlay hash, source, language and
    /// pixel ratio
    names: Cache<(String, usize, String, u8), Arc<SourceNames>>,
    /// The names shown, by overlay hash, language, zoom and pixel ratio
    labels: Cache<(String, String, u8, u8), Arc<Placed>>,
    tiles: Cache<TileKey, Bytes>,
}

impl Default for Overlays {
    fn default() -> Self {
        let weight = |bytes: usize| u32::try_from(bytes).unwrap_or(u32::MAX);
        Overlays {
            sources: Cache::builder()
                .max_capacity(SOURCES_KEPT)
                .weigher(move |uri: &String, cell: &Arc<SourceCell>| {
                    weight(uri.len() + cell.weight())
                })
                .build(),
            fonts: Cache::builder()
                .max_capacity(256 << 20)
                .weigher(move |uri: &String, font: &Bytes| weight(uri.len() + font.len()))
                .build(),
            names: Cache::builder()
                .max_capacity(128 << 20)
                .weigher(move |_, names: &Arc<SourceNames>| weight(names.weight() + 64))
                .build(),
            labels: Cache::builder()
                .max_capacity(64 << 20)
                .weigher(move |_, placed: &Arc<Placed>| {
                    weight(placed.labels.len() * size_of::<PlacedLabel>() + 64)
                })
                .build(),
            tiles: Cache::builder()
                .max_capacity(64 << 20)
                .weigher(move |key: &TileKey, tile: &Bytes| weight(key.0.len() + tile.len() + 64))
                .build(),
        }
    }
}

impl Overlays {
    /// Tile `z`/`x`/`y` of an overlay, as a PNG `ratio` times `TILE_SIZE`
    /// pixels across, with its names in `language`: one of the overlay's, or
    /// none for the names as its sources have them
    pub async fn tile(
        &self,
        app_state: &AppState,
        definition: &Arc<OverlayDefinition>,
        language: Option<&str>,
        (z, x, y): (u8, u32, u32),
        ratio: u8,
    ) -> Result<Bytes, StatusCode> {
        let hash = definition.hash();
        let spoken = language.unwrap_or_default().to_string();
        let draw = async {
            // Only of the sources drawn at this zoom: the rest may never be
            // needed
            let none = Arc::new(SourceCell::default());
            let sources = futures::future::join_all(definition.overlay.iter().map(|source| {
                let (none, hash) = (none.clone(), &hash);
                async move {
                    match source.drawn_at(z) {
                        true => self.source(app_state, definition, hash, source).await,
                        false => Ok(none),
                    }
                }
            }))
            .await
            .into_iter()
            .collect::<Result<Vec<_>, _>>()?;
            let fonts = self.fonts(app_state, definition, &hash, language).await?;
            let names =
                futures::future::join_all(sources.iter().enumerate().map(|(index, cell)| {
                    self.names(definition, &hash, index, cell, &fonts, language, ratio)
                }))
                .await
                .into_iter()
                .collect::<Result<Vec<_>, _>>()?;
            let placed = self
                .labels(definition, &hash, names, &spoken, z, ratio)
                .await?;

            let definition = definition.clone();
            let tile = resource_io::cpu::run(move || {
                render(
                    &definition,
                    &sources,
                    &placed.names,
                    &placed.labels,
                    &fonts,
                    (z, x, y),
                    ratio,
                )
            })
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?
            .map_err(|e| {
                tracing::warn!("Overlay tile {z}/{x}/{y} couldn't be drawn: {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            Ok(tile.map_or_else(|| empty_tile(ratio), Bytes::from))
        };
        self.tiles
            .try_get_with((hash.clone(), spoken.clone(), z, x, y, ratio), draw)
            .await
            .map_err(|status: Arc<StatusCode>| *status)
    }

    /// A source file, read whole and parsed, with the properties drawing it
    /// reads
    async fn source(
        &self,
        app_state: &AppState,
        definition: &OverlayDefinition,
        hash: &str,
        source: &OverlaySource,
    ) -> Result<Arc<SourceCell>, StatusCode> {
        let load = async {
            let uri = UriAbsoluteStr::new(&source.source)
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let bytes = app_state
                .resource_loader
                .read_async(uri)
                .await
                .map_err(|e| {
                    tracing::warn!("Overlay source {uri} couldn't be read: {e}");
                    // Not a 404: the overlay is there, its source isn't
                    match read_error_status(&e) {
                        StatusCode::NOT_FOUND => StatusCode::BAD_GATEWAY,
                        status => status,
                    }
                })?;
            let (properties, only_named) = definition.kept_of(&source.source);
            let started = std::time::Instant::now();
            let parsed = resource_io::cpu::run(move || {
                let cell = SourceCell::read(&bytes, &properties)?;
                Ok::<_, String>(match only_named {
                    true => anchors(cell),
                    false => cell,
                })
            })
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let cell = parsed.map_err(|e| {
                tracing::warn!("Overlay source {uri} couldn't be read: {e}");
                StatusCode::BAD_GATEWAY
            })?;
            tracing::info!(
                "Read overlay source {uri} in {:.1?}: {} features, {} points",
                started.elapsed(),
                cell.features.len(),
                cell.coords.len()
            );
            if cell.weight() as u64 > SOURCES_KEPT {
                tracing::warn!(
                    "Overlay source {uri} takes {}MiB, more than is kept: it's read again for every tile drawn from it",
                    cell.weight() >> 20
                );
            }
            Ok(Arc::new(cell))
        };
        self.sources
            .try_get_with(format!("{hash} {}", source.source), load)
            .await
            .map_err(|status: Arc<StatusCode>| *status)
    }

    /// The fonts an overlay's names are drawn with in a language, first to
    /// last
    async fn fonts(
        &self,
        app_state: &AppState,
        definition: &OverlayDefinition,
        hash: &str,
        language: Option<&str>,
    ) -> Result<Vec<Bytes>, StatusCode> {
        let mut fonts = vec![];
        for font in definition.fonts_in(language) {
            fonts.push(match font {
                Some(uri) => self.font(app_state, hash, uri).await?,
                None => Bytes::from_static(BUNDLED_FONT),
            });
        }
        Ok(fonts)
    }

    /// A font file, kept by overlay hash and URI, as sources are
    async fn font(
        &self,
        app_state: &AppState,
        hash: &str,
        uri: &String,
    ) -> Result<Bytes, StatusCode> {
        let load = async {
            let font = UriAbsoluteStr::new(uri).map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let bytes = app_state.resource_loader.read_async(font).await;
            let bytes = bytes
                .ok()
                .filter(|bytes| rustybuzz::Face::from_slice(bytes, 0).is_some());
            bytes.ok_or_else(|| {
                tracing::warn!("Overlay font {uri} couldn't be read as a font");
                StatusCode::BAD_GATEWAY
            })
        };
        self.fonts
            .try_get_with(format!("{hash} {uri}"), load)
            .await
            .map_err(|status: Arc<StatusCode>| *status)
    }

    /// A source's names in a language, laid out
    #[allow(clippy::too_many_arguments)]
    async fn names(
        &self,
        definition: &Arc<OverlayDefinition>,
        hash: &str,
        index: usize,
        cell: &Arc<SourceCell>,
        fonts: &[Bytes],
        language: Option<&str>,
        ratio: u8,
    ) -> Result<Arc<SourceNames>, StatusCode> {
        let source = &definition.overlay[index];
        // None of a source that isn't named, or not at the zoom asked for
        if source.label.is_none() || cell.features.is_empty() {
            return Ok(Arc::new(SourceNames::default()));
        }
        let spoken = language.map(str::to_string);
        let lay_out = async {
            let (cell, fonts, language) = (cell.clone(), fonts.to_vec(), spoken.clone());
            let read = definition.clone();
            let started = std::time::Instant::now();
            let laid_out = resource_io::cpu::run(move || {
                names(
                    &read.overlay[index],
                    &cell,
                    &fonts,
                    language.as_deref(),
                    ratio,
                )
            })
            .await
            .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)?;
            let names = laid_out.map_err(|e| {
                tracing::warn!("Overlay names couldn't be laid out: {e}");
                StatusCode::INTERNAL_SERVER_ERROR
            })?;
            tracing::debug!(
                "Laid out {} names of {} in {:.1?}",
                names.names.len(),
                source.source,
                started.elapsed()
            );
            if names.unshown > 0 {
                tracing::warn!(
                    "Overlay {}: no font has the letters of {} names of {}, which aren't shown: give the overlay a font",
                    definition.id,
                    names.unshown,
                    source.source,
                );
            }
            if names.unwritten > 0 {
                tracing::warn!(
                    "Overlay {}: no font has the letters of {} names of {} in {}. They're shown as {} has them: give the language a font",
                    definition.id,
                    names.unwritten,
                    source.source,
                    spoken.as_deref().unwrap_or_default(),
                    source
                        .label
                        .as_ref()
                        .map_or("", |label| label.text.as_str()),
                );
            }
            Ok(Arc::new(names))
        };
        let key = (
            hash.to_string(),
            index,
            language.unwrap_or_default().to_string(),
            ratio,
        );
        self.names
            .try_get_with(key, lay_out)
            .await
            .map_err(|status: Arc<StatusCode>| *status)
    }

    async fn labels(
        &self,
        definition: &Arc<OverlayDefinition>,
        hash: &str,
        names: Vec<Arc<SourceNames>>,
        language: &str,
        z: u8,
        ratio: u8,
    ) -> Result<Arc<Placed>, StatusCode> {
        let place = async {
            let definition = definition.clone();
            let placed = move || {
                let labels = place_labels(&definition, &names, z, ratio);
                Arc::new(Placed { names, labels })
            };
            resource_io::cpu::run(placed)
                .await
                .map_err(|_| StatusCode::INTERNAL_SERVER_ERROR)
        };
        self.labels
            .try_get_with((hash.to_string(), language.to_string(), z, ratio), place)
            .await
            .map_err(|status: Arc<StatusCode>| *status)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::json;
    use std::ops::Range;

    fn definition(sources: serde_json::Value) -> OverlayDefinition {
        let mut definition: OverlayDefinition =
            serde_json::from_value(json!({ "overlay": sources })).unwrap();
        definition.validate().unwrap();
        definition.id = "world".to_string();
        definition
    }

    /// Why an overlay's config is refused
    fn refused(sources: serde_json::Value) -> String {
        match serde_json::from_value::<OverlayDefinition>(json!({ "overlay": sources })) {
            Ok(definition) => definition.validate().unwrap_err(),
            Err(e) => e.to_string(),
        }
    }

    fn cell(features: Vec<serde_json::Value>) -> Arc<SourceCell> {
        let collection = json!({ "type": "FeatureCollection", "features": features });
        Arc::new(SourceCell::parse(collection.to_string().as_bytes()).unwrap())
    }

    fn feature(properties: serde_json::Value, geometry: serde_json::Value) -> serde_json::Value {
        json!({ "type": "Feature", "properties": properties, "geometry": geometry })
    }

    fn line(properties: serde_json::Value, points: serde_json::Value) -> serde_json::Value {
        feature(
            properties,
            json!({ "type": "LineString", "coordinates": points }),
        )
    }

    /// A country as Natural Earth has them: a name, a rank, the zoom it's
    /// named from and where
    fn country(name: &str, rank: u8, from: f64, lon: f64, lat: f64) -> serde_json::Value {
        feature(
            json!({ "NAME": name, "LABELRANK": rank, "MIN_LABEL": from, "LABEL_X": lon, "LABEL_Y": lat }),
            json!({ "type": "Point", "coordinates": [lon, lat] }),
        )
    }

    fn named() -> OverlayDefinition {
        definition(json!([{ "source": "file:///countries.geojson", "label": { "text": "NAME" } }]))
    }

    /// A few letters of Noto Sans TC: 臺北市高雄中華民國台灣新竹縣, digits and a space
    static CHINESE_FONT: &[u8] =
        include_bytes!("../assets/fonts/test/NotoSansTC-Medium-subset.otf");

    fn bundled() -> Vec<Bytes> {
        vec![Bytes::from_static(BUNDLED_FONT)]
    }

    fn with_chinese() -> Vec<Bytes> {
        vec![
            Bytes::from_static(BUNDLED_FONT),
            Bytes::from_static(CHINESE_FONT),
        ]
    }

    /// Every source's names, in a language or none
    fn laid_out(
        definition: &OverlayDefinition,
        sources: &[Arc<SourceCell>],
        fonts: &[Bytes],
        language: Option<&str>,
        ratio: u8,
    ) -> Vec<Arc<SourceNames>> {
        let of = |(source, cell): (&OverlaySource, &Arc<SourceCell>)| {
            Arc::new(names(source, cell, fonts, language, ratio).unwrap())
        };
        definition.overlay.iter().zip(sources).map(of).collect()
    }

    fn place(
        definition: &OverlayDefinition,
        sources: &[Arc<SourceCell>],
        z: u8,
    ) -> Vec<PlacedLabel> {
        let names = laid_out(definition, sources, &bundled(), None, 1);
        place_labels(definition, &names, z, 1)
    }

    /// The longitudes names are placed at, or their markers are, in tenths
    /// of a degree
    fn longitudes(labels: &[PlacedLabel], z: u8) -> Vec<i32> {
        let world = (1u64 << z) as f64 * TILE_SIZE as f64;
        let tenths = |label: &PlacedLabel| {
            let x = label.marker.unwrap_or(label.center)[0];
            ((x / world * 360.0 - 180.0) * 10.0).round() as i32
        };
        labels.iter().map(tenths).collect()
    }

    fn draw_in(
        definition: &OverlayDefinition,
        sources: &[Arc<SourceCell>],
        fonts: &[Bytes],
        language: Option<&str>,
        tile: (u8, u32, u32),
        ratio: u8,
    ) -> Option<tiny_skia::Pixmap> {
        let names = laid_out(definition, sources, fonts, language, ratio);
        let labels = place_labels(definition, &names, tile.0, ratio);
        render(definition, sources, &names, &labels, fonts, tile, ratio)
            .unwrap()
            .map(|png| tiny_skia::Pixmap::decode_png(&png).unwrap())
    }

    fn draw(
        definition: &OverlayDefinition,
        sources: &[Arc<SourceCell>],
        tile: (u8, u32, u32),
        ratio: u8,
    ) -> Option<tiny_skia::Pixmap> {
        draw_in(definition, sources, &bundled(), None, tile, ratio)
    }

    /// A pixel, as red, green, blue and alpha
    fn pixel(tile: &tiny_skia::Pixmap, x: u32, y: u32) -> [u8; 4] {
        let color = tile.pixel(x, y).unwrap().demultiply();
        [color.red(), color.green(), color.blue(), color.alpha()]
    }

    /// How many pixels of part of a tile have anything drawn on them
    fn ink(tile: &tiny_skia::Pixmap, xs: Range<u32>, ys: Range<u32>) -> usize {
        let drawn = |x: u32| ys.clone().filter(|y| pixel(tile, x, *y)[3] > 0).count();
        xs.map(drawn).sum()
    }

    const WHITE: [u8; 4] = [255; 4];
    const CLEAR: [u8; 4] = [0; 4];

    #[test]
    fn lines_and_names_are_white_unless_told_otherwise() {
        let plain = definition(json!([
            { "source": "s3://bucket/countries.fgb", "line": {}, "label": { "text": "NAME" } }
        ]));
        let line = plain.overlay[0].line.as_ref().unwrap();
        assert_eq!((line.color, line.width), (white(), 1.25));
        assert_eq!((line.casing_color, line.casing_width), (shade(0x59), 0.75));
        let label = plain.overlay[0].label.as_ref().unwrap();
        assert_eq!((label.color, label.size), (white(), 12.5));
        assert_eq!((label.halo_color, label.halo_width), (shade(0xb3), 1.4));
        // Natural Earth's properties say where and when, unless others do,
        // as they're written in its files: in capitals or small letters
        assert_eq!([&label.rank, &label.min_zoom, &label.lon], [&None; 3]);
        let kept = plain.overlay[0].properties(["zht".to_string()].iter());
        for name in [
            "NAME",
            "name",
            "NAME_ZHT",
            "name_zht",
            "LABELRANK",
            "labelrank",
            "MIN_LABEL",
            "MIN_ZOOM",
            "min_zoom",
            "MAX_LABEL",
            "LABEL_X",
            "LABEL_Y",
            "LONGITUDE",
            "latitude",
        ] {
            assert!(kept.keeps(name), "{name}");
        }
        assert!(!kept.keeps("NAME_FR") && !kept.keeps("POP_EST"));
        // Or however else a file writes them
        assert!(kept.keeps("Name") && kept.keeps("Min_Label") && kept.keeps("Name_Zht"));

        let styled = definition(json!([{
            "source": "file:///data/rivers.geojson",
            "minZoom": 3,
            "maxZoom": 9,
            "filter": { "KIND": ["river"] },
            "line": { "color": "#3fa9f5", "width": 2, "casingWidth": 0, "dash": [4, 2] },
            "label": { "text": "name", "size": 10, "color": "#3fa9f5", "haloColor": "#00000080",
                "uppercase": true, "letterSpacing": 0.1, "rank": "importance", "minZoom": "from" }
        }]));
        let line = styled.overlay[0].line.as_ref().unwrap();
        assert_eq!(line.color, ClassColor([0x3f, 0xa9, 0xf5, 255]));
        assert_eq!(line.dash, [4.0, 2.0]);
        assert!(styled.overlay[0].drawn_at(3) && styled.overlay[0].drawn_at(9));
        assert!(!styled.overlay[0].drawn_at(2) && !styled.overlay[0].drawn_at(10));
        // Only the properties drawing reads are kept of a source
        let kept = styled.overlay[0].properties([].iter());
        assert!(
            ["KIND", "name", "importance", "from", "LABEL_X", "MIN_ZOOM"]
                .iter()
                .all(|name| kept.keeps(name))
        );
        assert!(!kept.keeps("POP_EST") && !kept.keeps("LABELRANK") && !kept.keeps("MIN_LABEL"));
    }

    #[test]
    fn overlays_that_cant_be_drawn_are_refused() {
        let line =
            |source: &str, style: serde_json::Value| json!([{ "source": source, "line": style }]);
        for (sources, why) in [
            (json!([]), "needs a source"),
            (
                json!([{ "source": "file:///a.geojson" }]),
                "a line or a label",
            ),
            (
                line("https://example.com/a.geojson", json!({})),
                "file: or s3:",
            ),
            (line("a.geojson", json!({})), "not an absolute URI"),
            (line("file:///a.geojson", json!({ "width": 0 })), "width"),
            (
                line("file:///a.geojson", json!({ "dash": [4] })),
                "even number",
            ),
            (
                line("file:///a.geojson", json!({ "colour": "#fff" })),
                "unknown field",
            ),
            (
                line("file:///a.geojson", json!({ "color": "white" })),
                "#rrggbb",
            ),
            (
                json!([{ "source": "file:///a.geojson", "line": {}, "minZoom": 5, "maxZoom": 3 }]),
                "minZoom",
            ),
            (
                json!([{ "source": "file:///a.geojson", "label": {} }]),
                "text",
            ),
            (
                json!([{ "source": "file:///a.geojson", "label": { "text": "NAME", "size": 1 } }]),
                "size",
            ),
        ] {
            let error = refused(sources.clone());
            assert!(error.contains(why), "{sources}: {error}");
        }
        let font =
            json!({ "overlay": line("file:///a.geojson", json!({})), "font": "fonts/a.ttf" });
        let font: OverlayDefinition = serde_json::from_value(font).unwrap();
        assert!(font.validate().unwrap_err().contains("font"));
    }

    #[test]
    fn the_hash_changes_with_what_is_drawn() {
        let with_width = |width: f32| {
            definition(json!([{ "source": "file:///a.geojson", "line": { "width": width } }]))
        };
        let mut overlay = with_width(1.0);
        assert_eq!(overlay.hash(), with_width(1.0).hash());
        assert_ne!(overlay.hash(), with_width(2.0).hash());
        assert_eq!(overlay.path(), format!("overlay/world/{}", overlay.hash()));
        let before = overlay.hash();
        // Not with the name of the file it's in
        overlay.id = "other".to_string();
        assert_eq!(overlay.hash(), before);
        // With its version: the way to say a source file changed
        overlay.version = 2;
        assert_ne!(overlay.hash(), before);
    }

    #[test]
    fn the_names_that_rank_first_are_shown_where_names_would_overlap() {
        let countries = vec![
            country("Smallia", 4, 0.0, 10.5, 50.0),
            country("Bigland", 2, 0.0, 10.0, 50.0),
            country("Farawayistan", 3, 0.0, 100.0, 50.0),
        ];
        let overlay = named();
        // Half a degree is three pixels at zoom 3, and ninety at zoom 8
        let far = place(&overlay, &[cell(countries.clone())], 3);
        assert_eq!(longitudes(&far, 3), [100, 1000]);
        let near = place(&overlay, &[cell(countries.clone())], 8);
        assert_eq!(longitudes(&near, 8), [100, 1000, 105]);

        // Whatever order a source has them in
        let reversed: Vec<_> = countries.iter().rev().cloned().collect();
        let again = place(&overlay, &[cell(reversed)], 3);
        let centers =
            |labels: &[PlacedLabel]| -> Vec<_> { labels.iter().map(|l| l.center).collect() };
        assert_eq!(centers(&again), centers(&far));

        // Names that rank alike go by name
        let alike = vec![
            country("Zed", 3, 0.0, 10.5, 50.0),
            country("Aland", 3, 0.0, 10.0, 50.0),
        ];
        assert_eq!(longitudes(&place(&overlay, &[cell(alike)], 3), 3), [100]);

        // And around the world: by the antimeridian, a name is beside those
        // on its other side
        let pacific = vec![
            country("Eastia", 1, 0.0, 179.5, 0.0),
            country("Westia", 2, 0.0, -179.5, 0.0),
        ];
        let pacific = [cell(pacific)];
        assert_eq!(longitudes(&place(&overlay, &pacific, 2), 2), [1795]);
        assert_eq!(longitudes(&place(&overlay, &pacific, 8), 8), [1795, -1795]);
    }

    #[test]
    fn names_show_from_their_zoom() {
        let countries = [cell(vec![
            country("Always", 1, 0.0, 0.0, 0.0),
            country("From three", 1, 3.0, 60.0, 0.0),
            country("From two and a half", 1, 2.5, 120.0, 0.0),
            feature(
                json!({ "NAME": "Unsaid" }),
                json!({ "type": "Point", "coordinates": [-60, 0] }),
            ),
        ])];
        let overlay = named();
        assert_eq!(longitudes(&place(&overlay, &countries, 2), 2), [0, -600]);
        assert_eq!(
            longitudes(&place(&overlay, &countries, 3), 3),
            [0, 600, 1200, -600]
        );

        // Not outside the zooms its source is drawn at
        let late = definition(json!([
            { "source": "file:///countries.geojson", "label": { "text": "NAME" }, "minZoom": 4 }
        ]));
        assert!(place(&late, &countries, 3).is_empty());
        assert_eq!(place(&late, &countries, 4).len(), 4);

        // Nor without a name
        let unnamed = definition(json!([
            { "source": "file:///countries.geojson", "label": { "text": "NAME_FR" } }
        ]));
        assert!(place(&unnamed, &countries, 4).is_empty());
    }

    #[test]
    fn names_go_in_the_middle_of_what_they_name_unless_told_where() {
        let square = |west: f64, south: f64, size: f64| {
            let (east, north) = (west + size, south + size);
            json!([[
                [west, south],
                [east, south],
                [east, north],
                [west, north],
                [west, south]
            ]])
        };
        let shapes = [cell(vec![
            feature(
                json!({ "NAME": "Mainland and island" }),
                json!({ "type": "MultiPolygon", "coordinates": [square(0.0, 0.0, 1.0), square(20.0, 0.0, 10.0)] }),
            ),
            line(
                json!({ "NAME": "Border" }),
                json!([[-100, 40], [-90, 40], [-80, 40], [-70, 40], [-60, 40]]),
            ),
            feature(
                json!({ "NAME": "Town" }),
                json!({ "type": "Point", "coordinates": [100, -30] }),
            ),
        ])];
        let labels = place(&named(), &shapes, 4);
        let world = 16.0 * TILE_SIZE as f64;
        let at = |lon: f64, lat: f64| project(lon, lat).map(|v| v * world);
        let close =
            |a: [f64; 2], b: [f64; 2]| (a[0] - b[0]).abs() < 1e-6 && (a[1] - b[1]).abs() < 1e-6;
        // Sorted by name, having no ranks
        let centers: Vec<_> = labels.iter().map(|label| label.center).collect();
        assert!(close(centers[0], at(-80.0, 40.0)), "{centers:?}");
        // The middle of the larger part, as it is on the map
        let middle = [at(25.0, 0.0)[0], (at(0.0, 0.0)[1] + at(0.0, 10.0)[1]) / 2.0];
        assert!(close(centers[1], middle), "{centers:?}");
        assert!(close(centers[2], at(100.0, -30.0)), "{centers:?}");
    }

    #[test]
    fn long_names_go_on_more_lines() {
        let files = bundled();
        let face = Fonts::new(&files).unwrap();
        let layout = |fonts: &Fonts, text: &str, style: &LabelStyle, ratio: f32| {
            super::layout(fonts, text, style, ratio).unwrap()
        };
        let style = |more: serde_json::Value| -> LabelStyle {
            let mut style = json!({ "text": "NAME" });
            style
                .as_object_mut()
                .unwrap()
                .extend(more.as_object().unwrap().clone());
            serde_json::from_value(style).unwrap()
        };
        let plain = style(json!({}));
        let line_height = 12.5 * 1.2;

        let (glyphs, half) = layout(&face, "Chad", &plain, 1.0);
        assert_eq!(glyphs.len(), 4);
        assert_eq!(half[1], line_height / 2.0);
        // Around its middle
        assert!((glyphs[0].x + half[0]).abs() < 0.01, "{glyphs:?}");

        let (_, long) = layout(&face, "Bosnia and Herzegovina", &plain, 1.0);
        assert_eq!(long[1], line_height);
        assert!(long[0] * 2.0 <= 9.0 * 12.5, "{long:?}");
        // More, the less room a line has
        let (_, narrow) = layout(
            &face,
            "Bosnia and Herzegovina",
            &style(json!({ "wrap": 3 })),
            1.0,
        );
        assert_eq!(narrow[1], line_height * 1.5);
        // A word is never broken
        let (_, word) = layout(
            &face,
            "Llanfairpwllgwyngyllgogerychwyrndrobwll",
            &plain,
            1.0,
        );
        assert_eq!(word[1], line_height / 2.0);
        // Nor a line, with room for it
        let (_, wide) = layout(
            &face,
            "Bosnia and Herzegovina",
            &style(json!({ "wrap": 20 })),
            1.0,
        );
        assert_eq!(wide[1], line_height / 2.0);

        // Twice the pixels is twice the size
        let (_, sharp) = layout(&face, "Chad", &plain, 2.0);
        assert!((sharp[0] - 2.0 * half[0]).abs() < 0.01 && sharp[1] == line_height);

        let ids =
            |glyphs: Vec<Glyph>| -> Vec<u16> { glyphs.iter().map(|glyph| glyph.id).collect() };
        let upper = layout(&face, "Chad", &style(json!({ "uppercase": true })), 1.0);
        assert_eq!(ids(upper.0), ids(layout(&face, "CHAD", &plain, 1.0).0));
        let (_, spaced) = layout(&face, "Chad", &style(json!({ "letterSpacing": 0.2 })), 1.0);
        assert!((spaced[0] - (half[0] + 3.0 * 0.2 * 12.5 / 2.0)).abs() < 0.01);
    }

    #[test]
    fn lines_are_drawn_with_their_width_and_casing() {
        // Along the equator, across the middle half of the world's one tile
        let equator = [cell(vec![line(json!({}), json!([[-90, 0], [90, 0]]))])];
        let styled = |style: serde_json::Value| {
            definition(json!([{ "source": "file:///lines.geojson", "line": style }]))
        };
        let wide = styled(json!({ "width": 2, "casingWidth": 2 }));
        let tile = draw(&wide, &equator, (0, 0, 0), 1).unwrap();
        assert_eq!((tile.width(), tile.height()), (256, 256));
        // The line, a pixel either side of row 128's top edge
        assert_eq!(pixel(&tile, 128, 127), WHITE);
        assert_eq!(pixel(&tile, 128, 128), WHITE);
        // Its casing, two pixels more
        assert_eq!(pixel(&tile, 128, 125), [0, 0, 0, 0x59]);
        assert_eq!(pixel(&tile, 128, 130), [0, 0, 0, 0x59]);
        assert_eq!(pixel(&tile, 128, 124), CLEAR);
        assert_eq!(pixel(&tile, 128, 131), CLEAR);
        // And only where it runs
        assert_eq!(pixel(&tile, 70, 127), WHITE);
        assert_eq!(pixel(&tile, 186, 127), WHITE);
        assert_eq!(pixel(&tile, 56, 127), CLEAR);
        assert_eq!(pixel(&tile, 200, 127), CLEAR);

        // With twice the pixels, the same line
        let sharp = draw(&wide, &equator, (0, 0, 0), 2).unwrap();
        assert_eq!((sharp.width(), sharp.height()), (512, 512));
        assert_eq!(pixel(&sharp, 256, 254), WHITE);
        assert_eq!(pixel(&sharp, 256, 257), WHITE);
        assert_eq!(pixel(&sharp, 256, 251), [0, 0, 0, 0x59]);
        assert_eq!(pixel(&sharp, 256, 248), CLEAR);

        // In its color, without casing, dashed
        let colored = styled(json!({ "width": 2, "color": "#ff8000", "casingWidth": 0 }));
        let tile = draw(&colored, &equator, (0, 0, 0), 1).unwrap();
        assert_eq!(pixel(&tile, 128, 127), [255, 128, 0, 255]);
        assert_eq!(pixel(&tile, 128, 126), CLEAR);
        let solid = ink(&tile, 0..256, 127..128);
        let dashed = styled(json!({ "width": 2, "casingWidth": 0, "dash": [6, 6] }));
        let tile = draw(&dashed, &equator, (0, 0, 0), 1).unwrap();
        let dashes = ink(&tile, 0..256, 127..128);
        assert!((120..=140).contains(&solid), "{solid}");
        assert!((60..=90).contains(&dashes), "{dashes}");
    }

    #[test]
    fn polygons_are_drawn_as_their_outlines() {
        let ring = json!([[[-90, -60], [90, -60], [90, 60], [-90, 60], [-90, -60]]]);
        let land = [cell(vec![feature(
            json!({}),
            json!({ "type": "Polygon", "coordinates": ring }),
        )])];
        let overlay =
            definition(json!([{ "source": "file:///land.geojson", "line": { "width": 2 } }]));
        let tile = draw(&overlay, &land, (0, 0, 0), 1).unwrap();
        // Its west and east sides, and nothing inside
        assert_eq!(pixel(&tile, 63, 128), WHITE);
        assert_eq!(pixel(&tile, 64, 128), WHITE);
        assert_eq!(pixel(&tile, 192, 128), WHITE);
        assert_eq!(ink(&tile, 70..186, 100..156), 0);
    }

    #[test]
    fn lines_carry_on_from_tile_to_tile() {
        let lines = [cell(vec![
            line(json!({}), json!([[-90, 40], [90, 40]])),
            line(json!({}), json!([[-45, 64], [45, 56]])),
        ])];
        let overlay =
            definition(json!([{ "source": "file:///lines.geojson", "line": { "width": 3 } }]));
        let west = draw(&overlay, &lines, (1, 0, 0), 1).unwrap();
        let east = draw(&overlay, &lines, (1, 1, 0), 1).unwrap();
        // What's drawn at the edge they share is the same either side of it,
        // but for the little the sloping line moves down in between
        let column = |tile: &tiny_skia::Pixmap, x: u32| -> Vec<u8> {
            (0..256).map(|y| pixel(tile, x, y)[3]).collect()
        };
        let (last, first) = (column(&west, 255), column(&east, 0));
        assert!(
            last.iter().filter(|alpha| **alpha == 255).count() >= 4,
            "{last:?}"
        );
        let differing = last
            .iter()
            .zip(&first)
            .filter(|(a, b)| a.abs_diff(**b) > 64)
            .count();
        assert_eq!(differing, 0, "{last:?}\n{first:?}");

        // A tile nothing reaches has nothing drawn, and none where a source
        // isn't drawn at its zoom
        assert!(draw(&overlay, &lines, (2, 0, 3), 1).is_none());
        let far = definition(json!([
            { "source": "file:///lines.geojson", "line": {}, "maxZoom": 0 }
        ]));
        assert!(draw(&far, &lines, (0, 0, 0), 1).is_some());
        assert!(draw(&far, &lines, (1, 0, 0), 1).is_none());
    }

    #[test]
    fn only_features_that_pass_the_filter_are_drawn() {
        let lines = [cell(vec![
            line(
                json!({ "KIND": "border", "SCALERANK": 1 }),
                json!([[-90, 40], [90, 40]]),
            ),
            line(
                json!({ "KIND": "river", "SCALERANK": 5 }),
                json!([[-90, -40], [90, -40]]),
            ),
            line(json!({}), json!([[-90, 0], [90, 0]])),
        ])];
        let drawn = |filter: serde_json::Value| {
            let overlay = definition(json!([
                { "source": "file:///lines.geojson", "line": {}, "filter": filter }
            ]));
            let tile = draw(&overlay, &lines, (0, 0, 0), 1);
            let rows = |ys: Range<u32>| {
                tile.as_ref()
                    .is_some_and(|tile| ink(tile, 100..150, ys) > 0)
            };
            // North, on the equator, south
            [rows(90..110), rows(120..136), rows(146..166)]
        };
        assert_eq!(drawn(json!({})), [true, true, true]);
        assert_eq!(drawn(json!({ "KIND": ["border"] })), [true, false, false]);
        assert_eq!(
            drawn(json!({ "KIND": ["border", "river"] })),
            [true, false, true]
        );
        assert_eq!(drawn(json!({ "SCALERANK": [5, 6] })), [false, false, true]);
        assert_eq!(
            drawn(json!({ "KIND": ["river"], "SCALERANK": [1] })),
            [false, false, false]
        );
        assert_eq!(drawn(json!({ "KIND": ["road"] })), [false, false, false]);
    }

    #[test]
    fn a_name_across_tiles_is_drawn_in_each() {
        // One where four tiles of zoom 1 meet, one where they meet again,
        // on the antimeridian
        let countries = [cell(vec![
            country("Meridia", 1, 0.0, 0.0, 0.0),
            country("Meridia", 1, 0.0, 180.0, 0.0),
        ])];
        let overlay = named();
        // As it is when it's whole, in the middle of the world's one tile
        let whole = draw(&overlay, &countries, (0, 0, 0), 1).unwrap();
        let name = |dx: i64, dy: i64| pixel(&whole, (128 + dx) as u32, (128 + dy) as u32);
        let around = || (-45..45).flat_map(|dx| (-14..14).map(move |dy| (dx, dy)));
        // White letters, with a dark halo around them
        let light = |[r, g, b, a]: [u8; 4]| a > 200 && r > 128 && g > 128 && b > 128;
        let lights = around().filter(|&(dx, dy)| light(name(dx, dy))).count();
        let inked = around().filter(|&(dx, dy)| name(dx, dy)[3] > 0).count();
        assert!(lights > 80, "{lights} of {inked}");
        let dark = |[r, g, b, a]: [u8; 4]| a > 0 && r < 40 && g < 40 && b < 40;
        assert!(around().filter(|&(dx, dy)| dark(name(dx, dy))).count() > 100);

        let quarters: Vec<_> = [(0, 0), (1, 0), (0, 1), (1, 1)]
            .map(|(x, y)| draw(&overlay, &countries, (1, x, y), 1).unwrap())
            .into();
        // A pixel of the world at zoom 1, which is 512 pixels around
        let world = |x: i64, y: i64| {
            let (x, y) = (x.rem_euclid(512) as u32, y as u32);
            pixel(
                &quarters[(y / 256 * 2 + x / 256) as usize],
                x % 256,
                y % 256,
            )
        };
        // The same but for rounding, where an edge of a letter is
        let same = |a: [u8; 4], b: [u8; 4]| a.iter().zip(&b).all(|(a, b)| a.abs_diff(*b) <= 24);
        for (dx, dy) in around() {
            let whole = name(dx, dy);
            assert!(same(world(256 + dx, 256 + dy), whole), "{dx}, {dy}");
            assert!(
                same(world(dx, 256 + dy), whole),
                "{dx}, {dy} of the antimeridian"
            );
        }
        // And in the one tile, at both of its sides
        for (dx, dy) in around() {
            let x = dx.rem_euclid(256) as u32;
            assert!(
                same(pixel(&whole, x, (128 + dy) as u32), name(dx, dy)),
                "{dx}, {dy}"
            );
        }
    }

    #[test]
    fn natural_earths_properties_are_read_as_its_files_write_them() {
        // As its states are: in small letters, with a place of their own
        // for their name, and zooms to be named from and to
        let square = json!({ "type": "Polygon", "coordinates": [[[0, 0], [10, 0], [10, 10], [0, 10], [0, 0]]] });
        let state = |name: &str, rank: u8, zooms: [f64; 2], lon: f64| {
            let properties = json!({
                "name": name, "labelrank": rank, "min_label": zooms[0], "max_label": zooms[1],
                "longitude": lon, "latitude": 0.0,
            });
            feature(properties, square.clone())
        };
        let states = [cell(vec![
            state("Statia", 2, [3.5, 6.0], 40.0),
            state("Provincia", 1, [2.0, 7.5], -40.0),
        ])];
        let overlay = definition(
            json!([{ "source": "file:///states.geojson", "label": { "text": "name" } }]),
        );
        let shown = |overlay: &OverlayDefinition, z: u8| longitudes(&place(overlay, &states, z), z);
        assert_eq!(shown(&overlay, 1), [0; 0]);
        assert_eq!(shown(&overlay, 2), [-400]);
        assert_eq!(shown(&overlay, 4), [-400, 400]);
        assert_eq!(shown(&overlay, 6), [-400, 400]);
        assert_eq!(shown(&overlay, 7), [-400]);
        assert_eq!(shown(&overlay, 8), [0; 0]);
        // The name of its property in other case is as good
        let capitals = definition(
            json!([{ "source": "file:///states.geojson", "label": { "text": "NAME" } }]),
        );
        assert_eq!(shown(&capitals, 4), [-400, 400]);

        // As its cities are: in capitals, with the zoom they're drawn from
        let town = json!({ "NAME": "Townton", "LABELRANK": 3, "MIN_ZOOM": 4.0, "LONGITUDE": 5.0, "LATITUDE": 5.0 });
        let cities = [cell(vec![feature(
            town,
            json!({ "type": "Point", "coordinates": [5, 5] }),
        )])];
        assert!(place(&named(), &cities, 3).is_empty());
        assert_eq!(longitudes(&place(&named(), &cities, 4), 4), [50]);

        // Other properties, when the overlay names them. One that a file
        // doesn't have leaves names where they are, and at every zoom.
        let own = definition(json!([{
            "source": "file:///states.geojson",
            "label": { "text": "name", "minZoom": "labelrank", "maxZoom": "none", "lon": "none" }
        }]));
        assert_eq!(shown(&own, 0), [0; 0]);
        assert_eq!(shown(&own, 1), [50]);
        assert_eq!(shown(&own, 12).first(), Some(&50));
    }

    #[test]
    fn the_source_listed_first_keeps_its_names() {
        let countries = cell(vec![country("Countria", 6, 0.0, 10.0, 50.0)]);
        let cities = cell(vec![
            country("Capital City", 1, 0.0, 10.2, 50.0),
            country("Far Town", 1, 0.0, 60.0, 50.0),
        ]);
        let listed = |first: &str, second: &str| {
            definition(json!([
                { "source": format!("file:///{first}.geojson"), "label": { "text": "NAME" } },
                { "source": format!("file:///{second}.geojson"), "label": { "text": "NAME" } },
            ]))
        };
        // Whatever their ranks: those are within a source
        let labels = place(
            &listed("countries", "cities"),
            &[countries.clone(), cities.clone()],
            3,
        );
        assert_eq!(longitudes(&labels, 3), [100, 600]);
        let of: Vec<_> = labels
            .iter()
            .map(|label| (label.source, label.name))
            .collect();
        assert_eq!(of, [(0, 0), (1, 1)]);
        let labels = place(&listed("cities", "countries"), &[cities, countries], 3);
        assert_eq!(longitudes(&labels, 3), [102, 600]);
    }

    #[test]
    fn names_are_shown_in_a_language_that_has_them() {
        let local = |name: &str, rank: u8, lon: f64, lat: f64, chinese: &str| {
            let mut place = country(name, rank, 0.0, lon, lat);
            place["properties"]["NAME_ZHT"] = json!(chinese);
            place
        };
        let places = cell(vec![
            local("Taiwan", 2, 121.0, 24.0, "中華民國"),
            local("Taipei 101", 3, 60.0, 0.0, "臺北 101"),
            // Letters the test font is without
            local("Tokyo", 4, 0.0, 0.0, "東京"),
            country("Nowhere", 5, 0.0, -60.0, 0.0),
        ]);
        let overlay = named();
        let source = &overlay.overlay[0];
        let fonts = with_chinese();
        let own = names(source, &places, &fonts, None, 1).unwrap();
        let chinese = names(source, &places, &fonts, Some("zht"), 1).unwrap();
        let fonts_of =
            |name: &Name| -> Vec<u8> { name.glyphs.iter().map(|glyph| glyph.font).collect() };
        let places_of =
            |names: &SourceNames| -> Vec<_> { names.names.iter().map(|name| name.place).collect() };
        // The same names in the same order, whatever they're written in
        assert_eq!(places_of(&chinese), places_of(&own));
        assert_eq!(fonts_of(&own.names[0]), [0; 6]);
        assert_eq!(fonts_of(&own.names[1]), [0; 10]);
        // In the font that has their letters: and what follows stays in it,
        // while it has that too
        assert_eq!(fonts_of(&chinese.names[0]), [1; 4]);
        assert_eq!(fonts_of(&chinese.names[1]), [1; 6]);
        // A name no font has every letter of is shown as the source has it,
        // like one that has no name in the language
        assert_eq!(chinese.unwritten, 1);
        assert_eq!(chinese.names[2].glyphs, own.names[2].glyphs);
        assert_eq!(chinese.names[3].glyphs, own.names[3].glyphs);
        // So are all of them without a font for the language, or in a
        // language the source has no names in
        let glyphs_of = |names: &SourceNames| -> Vec<_> {
            names.names.iter().map(|name| name.glyphs.clone()).collect()
        };
        let unread = names(source, &places, &bundled(), Some("zht"), 1).unwrap();
        assert_eq!((unread.unwritten, glyphs_of(&unread)), (3, glyphs_of(&own)));
        let french = names(source, &places, &fonts, Some("fr"), 1).unwrap();
        assert_eq!((french.unwritten, glyphs_of(&french)), (0, glyphs_of(&own)));

        // And drawn so: Taiwan's name is at 214, 110 of the world's one tile
        let cells = [places];
        let english = draw_in(&overlay, &cells, &fonts, None, (0, 0, 0), 1).unwrap();
        let drawn = draw_in(&overlay, &cells, &fonts, Some("zht"), (0, 0, 0), 1).unwrap();
        let around_taiwan = |tile: &tiny_skia::Pixmap| -> Vec<[u8; 4]> {
            (185..245)
                .flat_map(|x| (100..122).map(move |y| (x, y)))
                .map(|(x, y)| pixel(tile, x, y))
                .collect()
        };
        assert!(ink(&drawn, 185..245, 100..122) > 300);
        assert_ne!(around_taiwan(&drawn), around_taiwan(&english));
        // Where the name is the same, so is the tile
        let around_nowhere = |tile: &tiny_skia::Pixmap| -> Vec<[u8; 4]> {
            (50..120)
                .flat_map(|x| (118..138).map(move |y| (x, y)))
                .map(|(x, y)| pixel(tile, x, y))
                .collect()
        };
        assert_eq!(around_nowhere(&drawn), around_nowhere(&english));
    }

    #[test]
    fn a_languages_font_is_for_the_letters_the_overlays_lacks() {
        let overlay = |font: Option<&str>| -> OverlayDefinition {
            let mut overlay = json!({
                "overlay": [{ "source": "file:///a.geojson", "label": { "text": "NAME" } }],
                "languages": { "zht": { "font": "s3://fonts/tc.otf" }, "fr": {} },
            });
            if let Some(font) = font {
                overlay["font"] = json!(font);
            }
            serde_json::from_value(overlay).unwrap()
        };
        let (tc, own) = (
            "s3://fonts/tc.otf".to_string(),
            "s3://fonts/own.ttf".to_string(),
        );
        // The bundled font first, where the overlay has none of its own: a
        // name is the same in every language it isn't written differently in
        let plain = overlay(None);
        assert_eq!(plain.fonts_in(None), [None]);
        assert_eq!(plain.fonts_in(Some("fr")), [None]);
        assert_eq!(plain.fonts_in(Some("zht")), [None, Some(&tc)]);
        // The overlay's own first, and the bundled one after all
        let with_own = overlay(Some(&own));
        assert_eq!(with_own.fonts_in(None), [Some(&own), None]);
        assert_eq!(
            with_own.fonts_in(Some("zht")),
            [Some(&own), Some(&tc), None]
        );
    }

    #[test]
    fn lines_read_from_the_right_are_set_from_the_right() {
        assert!(right_to_left("شارع 5 الملك"));
        assert!(right_to_left("5 תל אביב"));
        for from_left in ["Paris", "臺北", "12 Αθήνα", "101", ""] {
            assert!(!right_to_left(from_left), "{from_left}");
        }
    }

    #[test]
    fn names_no_font_can_write_are_counted() {
        let places = cell(vec![
            country("東京", 1, 0.0, 0.0, 0.0),
            country("Paris", 2, 0.0, 60.0, 0.0),
        ]);
        let overlay = named();
        let shown = names(&overlay.overlay[0], &places, &bundled(), None, 1).unwrap();
        assert_eq!(
            (shown.names.len(), shown.unwritten, shown.unshown),
            (1, 0, 1)
        );
    }

    #[test]
    fn a_small_polygons_name_is_in_its_middle() {
        // Thirty metres across, far from the corner of the world its
        // coordinates are measured from
        let (west, south, size) = (121.5, 25.03, 0.0003);
        let (east, north) = (west + size, south + size);
        let ring = json!([[
            [west, south],
            [east, south],
            [east, north],
            [west, north],
            [west, south]
        ]]);
        let building = cell(vec![feature(
            json!({ "NAME": "Hall" }),
            json!({ "type": "Polygon", "coordinates": ring }),
        )]);
        let anchored = anchor(&building, &building.features[0]).unwrap();
        let middle = project(west + size / 2.0, south + size / 2.0);
        // Within a tenth of a metre: the world is 40,000km around
        let off = (anchored[0] - middle[0]).hypot(anchored[1] - middle[1]);
        assert!(off < 2.5e-9, "{off}");
    }

    #[test]
    fn dashes_carry_on_from_tile_to_tile() {
        let lines = [cell(vec![line(json!({}), json!([[-90, 40], [90, 40]]))])];
        let overlay = definition(json!([{
            "source": "file:///lines.geojson",
            "line": { "width": 2, "casingWidth": 0, "dash": [6, 6] }
        }]));
        let west = draw(&overlay, &lines, (1, 0, 0), 1).unwrap();
        let east = draw(&overlay, &lines, (1, 1, 0), 1).unwrap();
        // Along the line, from where it starts in the west tile to where it
        // ends in the east one: what's drawn and what isn't, in runs
        let drawn = |tile: &tiny_skia::Pixmap, x: u32| pixel(tile, x, 193)[3] > 128;
        let along = (128..256)
            .map(|x| drawn(&west, x))
            .chain((0..128).map(|x| drawn(&east, x)));
        let mut runs: Vec<(bool, usize)> = vec![];
        for drawn in along {
            match runs.last_mut() {
                Some((last, length)) if *last == drawn => *length += 1,
                _ => runs.push((drawn, 1)),
            }
        }
        // Twenty-one dashes and the gaps between them, all alike: those the
        // tiles' edge runs through too
        assert!((41..=44).contains(&runs.len()), "{runs:?}");
        let inner = &runs[1..runs.len() - 1];
        for kind in [true, false] {
            let lengths: Vec<usize> = inner
                .iter()
                .filter(|run| run.0 == kind)
                .map(|run| run.1)
                .collect();
            let (least, most) = (lengths.iter().min().unwrap(), lengths.iter().max().unwrap());
            assert!(most - least <= 1, "{kind}: {runs:?}");
        }

        // Around a corner too, and only as far as the line goes
        let bent = [cell(vec![line(
            json!({}),
            json!([[-90, 0], [0, 0], [0, 60]]),
        )])];
        let tile = draw(&overlay, &bent, (0, 0, 0), 1).unwrap();
        let along_equator = ink(&tile, 64..128, 127..129);
        let up_the_meridian = ink(&tile, 127..129, 80..127);
        assert!((60..=100).contains(&along_equator), "{along_equator}");
        assert!((40..=75).contains(&up_the_meridian), "{up_the_meridian}");
        assert_eq!(ink(&tile, 140..256, 0..256) + ink(&tile, 0..120, 0..120), 0);
    }

    #[test]
    fn chinese_names_break_between_any_two_letters() {
        let owned = |pieces: &[(&str, bool)]| -> Vec<(String, bool)> {
            pieces
                .iter()
                .map(|(piece, spaced)| (piece.to_string(), *spaced))
                .collect()
        };
        assert_eq!(
            pieces("臺北 Taipei101  高雄市"),
            owned(&[
                ("臺", false),
                ("北", false),
                ("Taipei101", true),
                ("高", true),
                ("雄", false),
                ("市", false)
            ])
        );
        assert_eq!(
            pieces("Saint-Étienne du Rouvray"),
            owned(&[("Saint-Étienne", false), ("du", true), ("Rouvray", true)])
        );
        assert_eq!(pieces("  "), owned(&[]));

        let files = with_chinese();
        let fonts = Fonts::new(&files).unwrap();
        let style = |wrap: f32| -> LabelStyle {
            serde_json::from_value(json!({ "text": "NAME", "wrap": wrap })).unwrap()
        };
        let line_height = 12.5 * 1.2;
        // Eight letters, each as wide as the font is tall
        let (glyphs, half) = layout(&fonts, "中華民國台灣新竹", &style(9.0), 1.0).unwrap();
        assert_eq!((glyphs.len(), half[1]), (8, line_height / 2.0));
        assert!((half[0] - 50.0).abs() < 0.01, "{half:?}");
        let (glyphs, half) = layout(&fonts, "中華民國台灣新竹", &style(3.5), 1.0).unwrap();
        assert_eq!((glyphs.len(), half[1]), (8, line_height * 1.5));
        assert!((half[0] - 18.75).abs() < 0.01, "{half:?}");
        // A name with a letter no font has can't be written
        assert!(layout(&fonts, "東京", &style(9.0), 1.0).is_none());
    }

    #[test]
    fn a_name_goes_beside_its_marker() {
        let overlay = definition(json!([
            { "source": "file:///cities.geojson", "label": { "text": "NAME", "marker": {} } }
        ]));
        let cities = [cell(vec![
            country("Dotville", 2, 0.0, 0.0, 0.0),
            country("Bigger", 1, 0.0, 12.0, 0.0),
            country("Under", 3, 0.0, 14.0, 0.0),
        ])];
        let halves: Vec<_> = laid_out(&overlay, &cities, &bundled(), None, 1)[0]
            .names
            .iter()
            .map(|name| name.half[0] as f64)
            .collect();
        // The world is 1024 pixels around at zoom 2: 12° is 34 of them
        let labels = place(&overlay, &cities, 2);
        let east = 512.0 + 12.0 / 360.0 * 1024.0;
        // To the right of its marker: the dot, its casing and a gap away
        let reach = 2.5 + 1.0 + 2.0;
        assert_eq!(labels[0].marker, Some([east, 512.0]));
        assert!((labels[0].center[0] - (east + reach + halves[0])).abs() < 1e-6);
        assert_eq!(labels[0].center[1], 512.0);
        // To the left, where the right is taken
        assert_eq!(labels[1].marker, Some([512.0, 512.0]));
        assert!((labels[1].center[0] - (512.0 - reach - halves[1])).abs() < 1e-6);
        // And a place whose marker would be under a name isn't shown
        assert_eq!(labels.len(), 2);
        // With room, all three are
        assert_eq!(place(&overlay, &cities, 6).len(), 3);

        // Drawn: a white dot with a dark edge, in the middle of the world's
        // one tile, and its name clear of it
        let alone = [cell(vec![country("Dotville", 1, 0.0, 0.0, 0.0)])];
        let tile = draw(&overlay, &alone, (0, 0, 0), 1).unwrap();
        for (x, y) in [(127, 127), (128, 128), (126, 128), (128, 129)] {
            assert_eq!(pixel(&tile, x, y), WHITE, "{x}, {y}");
        }
        for (x, y) in [(131, 128), (124, 127), (128, 124)] {
            let [r, _, _, a] = pixel(&tile, x, y);
            assert!(a > 40 && r < 80, "{x}, {y}: {:?}", pixel(&tile, x, y));
        }
        assert_eq!(ink(&tile, 132..134, 120..136), 0);
        assert!(ink(&tile, 134..190, 120..136) > 200);
        assert_eq!(ink(&tile, 60..124, 100..156), 0);
        // Markers are drawn at both sides of the antimeridian too
        let far = [cell(vec![country("Dateline", 1, 0.0, 180.0, 0.0)])];
        let tile = draw(&overlay, &far, (0, 0, 0), 1).unwrap();
        assert_eq!(pixel(&tile, 0, 128), WHITE);
        assert_eq!(pixel(&tile, 255, 127), WHITE);
    }

    #[test]
    fn lines_are_drawn_from_their_zoom() {
        let lines = [cell(vec![
            line(json!({ "MIN_ZOOM": 0 }), json!([[-90, 40], [90, 40]])),
            line(json!({ "MIN_ZOOM": 1.5 }), json!([[-90, 0], [90, 0]])),
            line(json!({ "from": 1 }), json!([[-90, -40], [90, -40]])),
        ])];
        let drawn = |style: serde_json::Value| {
            let overlay = definition(json!([{ "source": "file:///lines.geojson", "line": style }]));
            let tile = draw(&overlay, &lines, (0, 0, 0), 1);
            let rows = |ys: Range<u32>| {
                tile.as_ref()
                    .is_some_and(|tile| ink(tile, 100..150, ys) > 0)
            };
            // North, on the equator, south
            let far = [rows(90..110), rows(120..136), rows(146..166)];
            // The equator is the bottom edge of the tiles north of it
            let equator = |z: u8| {
                let tile = draw(&overlay, &lines, (z, (1 << z) / 2 - 1, (1 << z) / 2 - 1), 1);
                tile.is_some_and(|tile| ink(&tile, 100..150, 250..256) > 0)
            };
            (far, equator(1), equator(2))
        };
        // As Natural Earth says, where it does
        assert_eq!(drawn(json!({})), ([true, false, true], false, true));
        // As the property the overlay names says
        assert_eq!(
            drawn(json!({ "minZoom": "from" })),
            ([true, true, false], true, true)
        );
    }

    #[test]
    fn a_source_that_is_only_named_keeps_only_where_its_names_go() {
        let shapes = || {
            let square = json!([[[20, 0], [30, 0], [30, 10], [20, 10], [20, 0]]]);
            let collection = json!({ "type": "FeatureCollection", "features": [
                feature(json!({ "NAME": "Squareland", "LABELRANK": 2 }), json!({ "type": "Polygon", "coordinates": square })),
                line(json!({ "NAME": "Border", "LABELRANK": 1 }), json!([[-100, 40], [-80, 40], [-60, 40]])),
                country("Elsewhere", 3, 0.0, 100.0, -30.0),
            ] });
            SourceCell::parse(collection.to_string().as_bytes()).unwrap()
        };
        let reduced = anchors(shapes());
        assert_eq!(
            (
                reduced.coords.len(),
                reduced.parts.len(),
                reduced.features.len()
            ),
            (3, 3, 3)
        );
        assert!(
            reduced
                .features
                .iter()
                .all(|feature| feature.kind == GeometryKind::Point)
        );
        // And is named just the same
        let overlay = named();
        let of = |cell: &SourceCell| {
            let names = names(&overlay.overlay[0], cell, &bundled(), None, 1).unwrap();
            names
                .names
                .iter()
                .map(|name| (name.place, name.glyphs.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(of(&reduced), of(&shapes()));
        assert_eq!(of(&reduced).len(), 3);
    }

    #[test]
    fn languages_are_named_as_paths_and_properties_can_be() {
        let with = |languages: serde_json::Value| {
            let overlay = json!({
                "overlay": [{ "source": "file:///a.geojson", "label": { "text": "NAME" } }],
                "languages": languages,
            });
            match serde_json::from_value::<OverlayDefinition>(overlay) {
                Ok(definition) => definition.validate(),
                Err(e) => Err(e.to_string()),
            }
        };
        assert_eq!(
            with(
                json!({ "zh": {}, "zht": { "font": "s3://fonts/NotoSansTC-Medium.otf" }, "pt-BR": {} })
            ),
            Ok(())
        );
        for (languages, why) in [
            (json!({ "zh_TW": {} }), "Language"),
            (json!({ "1": {} }), "Language"),
            (json!({ "": {} }), "Language"),
            (json!({ "a-very-long-language": {} }), "Language"),
            (
                json!({ "zh": { "font": "fonts/a.otf" } }),
                "font of language zh",
            ),
            (json!({ "zh": { "fonts": [] } }), "unknown field"),
        ] {
            let error = with(languages.clone()).unwrap_err();
            assert!(error.contains(why), "{languages}: {error}");
        }
        // A language's names are in the property named for it
        let label: LabelStyle = serde_json::from_value(json!({ "text": "name" })).unwrap();
        assert_eq!(label.text_in("zht"), "name_zht");
        assert_eq!(label.text_in("pt-BR"), "name_pt_BR");
    }

    /// A folder of an overlay's source files, and an overlay of them
    pub(crate) struct Fixture {
        pub dir: std::path::PathBuf,
        pub app: AppState,
        pub definition: Arc<OverlayDefinition>,
    }

    /// An overlay `world` of a line along 40°N from a FlatGeobuf file, and of
    /// a country named from GeoJSON, in Chinese too, in a layer folder of its
    /// own
    pub(crate) async fn fixture(name: &str) -> Fixture {
        let dir =
            std::env::temp_dir().join(format!("porter-overlay-{name}-{}", std::process::id()));
        let sources = dir.join("sources");
        std::fs::create_dir_all(&sources).unwrap();
        let collection = |features: Vec<serde_json::Value>| {
            json!({ "type": "FeatureCollection", "features": features }).to_string()
        };
        let lines = collection(vec![line(
            json!({ "KIND": "border" }),
            json!([[-90, 40], [90, 40]]),
        )]);
        let lines = crate::vector_source::flatgeobuf_from_geojson(&lines);
        std::fs::write(sources.join("lines.fgb"), lines).unwrap();
        let mut meridia = country("Meridia", 1, 0.0, 0.0, 20.0);
        meridia["properties"]["NAME_ZHT"] = json!("中華民國");
        std::fs::write(sources.join("countries.geojson"), collection(vec![meridia])).unwrap();
        std::fs::write(sources.join("font.ttf"), BUNDLED_FONT).unwrap();
        std::fs::write(sources.join("chinese.otf"), CHINESE_FONT).unwrap();
        let uri = |file: &str| format!("file://{}", sources.join(file).display());
        let config = json!({
            "description": "Countries",
            "languages": { "zht": { "font": uri("chinese.otf") }, "fr": {} },
            "overlay": [
                { "source": uri("lines.fgb"), "line": {} },
                { "source": uri("countries.geojson"), "label": { "text": "NAME" } },
            ],
        });
        std::fs::write(dir.join("world.json"), config.to_string()).unwrap();
        let app = crate::app_state::tests::state(&dir).await;
        let definition = app.get_overlay("world").await.unwrap();
        Fixture {
            dir,
            app,
            definition,
        }
    }

    #[tokio::test]
    async fn tiles_are_drawn_from_source_files() {
        let fixture = fixture("tiles").await;
        let (app, overlay) = (&fixture.app, &fixture.definition);
        let overlays = &app.overlays;

        let tile = overlays
            .tile(app, overlay, None, (1, 0, 0), 1)
            .await
            .unwrap();
        let drawn = tiny_skia::Pixmap::decode_png(&tile).unwrap();
        assert_eq!(drawn.width(), 256);
        // The line from the FlatGeobuf file, and the name from the GeoJSON
        assert!(ink(&drawn, 128..256, 185..202) > 300);
        assert!(ink(&drawn, 226..256, 210..245) > 50);
        // Kept, once drawn
        let again = overlays
            .tile(app, overlay, None, (1, 0, 0), 1)
            .await
            .unwrap();
        assert_eq!(again.as_ptr(), tile.as_ptr());

        let sharp = overlays
            .tile(app, overlay, None, (1, 0, 0), 2)
            .await
            .unwrap();
        assert_eq!(tiny_skia::Pixmap::decode_png(&sharp).unwrap().width(), 512);

        // In Chinese, with the font the language has: and as the source has
        // its names, in a language it has none in
        let chinese = overlays
            .tile(app, overlay, Some("zht"), (1, 0, 0), 1)
            .await
            .unwrap();
        assert_ne!(chinese, tile);
        assert_eq!(
            tiny_skia::Pixmap::decode_png(&chinese).unwrap().width(),
            256
        );
        let french = overlays
            .tile(app, overlay, Some("fr"), (1, 0, 0), 1)
            .await
            .unwrap();
        assert_eq!(french, tile);

        // A file can be drawn from more than once: its names, and then some
        // of its lines one way and the rest another. What each needs of it
        // is kept, whichever is asked for first.
        let mut twice = (**overlay).clone();
        let lines = twice.overlay[0].source.clone();
        twice.overlay = vec![
            serde_json::from_value(json!({ "source": lines, "label": { "text": "KIND" } })).unwrap(),
            serde_json::from_value(json!({
                "source": lines, "line": { "color": "#ff0000", "width": 3 }, "filter": { "KIND": ["border"] }
            }))
            .unwrap(),
            serde_json::from_value(json!({ "source": lines, "line": {}, "filter": { "KIND": ["river"] } }))
                .unwrap(),
        ];
        let (kept, only_named) = twice.kept_of(&lines);
        assert!(kept.keeps("KIND") && kept.keeps("MIN_ZOOM") && kept.keeps("LABELRANK"));
        assert!(!only_named && twice.kept_of("file:///other.fgb").1);
        let twice = overlays
            .tile(app, &Arc::new(twice), None, (1, 0, 0), 1)
            .await
            .unwrap();
        let drawn = tiny_skia::Pixmap::decode_png(&twice).unwrap();
        // The border in red, and named "border" over its middle, which is at
        // the edge of the tile
        assert_eq!(pixel(&drawn, 160, 193), [255, 0, 0, 255]);
        assert_eq!(ink(&drawn, 140..200, 184..190), 0);
        let named = ink(&drawn, 226..256, 184..191);
        assert!(named > 5, "{named}");

        // Where there's nothing, a tile of nothing
        let empty = overlays
            .tile(app, overlay, None, (5, 3, 28), 1)
            .await
            .unwrap();
        let drawn = tiny_skia::Pixmap::decode_png(&empty).unwrap();
        assert_eq!((drawn.width(), ink(&drawn, 0..256, 0..256)), (256, 0));
        let empty = overlays
            .tile(app, overlay, None, (5, 3, 28), 2)
            .await
            .unwrap();
        assert_eq!(tiny_skia::Pixmap::decode_png(&empty).unwrap().width(), 512);

        // With a font of its own, which here is the same one
        let own_font = |file: &str| {
            let mut own = (**overlay).clone();
            own.font = Some(format!(
                "file://{}",
                fixture.dir.join("sources").join(file).display()
            ));
            Arc::new(own)
        };
        let same = overlays
            .tile(app, &own_font("font.ttf"), None, (1, 0, 0), 1)
            .await
            .unwrap();
        assert_eq!(same, tile);

        // A source or a font that can't be read is the server's trouble, not
        // a missing tile
        let unreadable = overlays
            .tile(app, &own_font("lines.fgb"), None, (1, 0, 0), 1)
            .await;
        assert_eq!(unreadable.unwrap_err(), StatusCode::BAD_GATEWAY);
        let mut missing = (**overlay).clone();
        missing.overlay[0].source = missing.overlay[0].source.replace("lines", "gone");
        let missing = overlays
            .tile(app, &Arc::new(missing), None, (1, 0, 0), 1)
            .await;
        assert_eq!(missing.unwrap_err(), StatusCode::BAD_GATEWAY);
        let mut garbled = (**overlay).clone();
        garbled.overlay[1].source = garbled.overlay[1]
            .source
            .replace("countries.geojson", "font.ttf");
        let garbled = overlays
            .tile(app, &Arc::new(garbled), None, (1, 0, 0), 1)
            .await;
        assert_eq!(garbled.unwrap_err(), StatusCode::BAD_GATEWAY);

        std::fs::remove_dir_all(&fixture.dir).unwrap();
    }
}
