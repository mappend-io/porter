//! FlatGeobuf files, read whole into a `SourceCell` as GeoJSON is

use super::{Bbox, Builder, GeometryKind, PropValue, PropertyFilter, SourceCell};
use flatgeobuf::geozero::error::Result as PropertyResult;
use flatgeobuf::geozero::{ColumnValue, PropertyProcessor};
use flatgeobuf::{FallibleStreamingIterator, FeatureProperties, FgbReader, Geometry, GeometryType};

/// What a FlatGeobuf file starts with
pub const MAGIC: &[u8] = b"fgb";

/// A feature's properties, into the cell's
struct Properties<'b>(&'b mut Builder);

impl PropertyProcessor for Properties<'_> {
    fn property(&mut self, _: usize, name: &str, value: &ColumnValue) -> PropertyResult<bool> {
        let Some(key) = self.0.key(name) else {
            return Ok(false);
        };
        // Whole numbers as GeoJSON's are read: unsigned unless below zero
        let whole = |v: i64| match u64::try_from(v) {
            Ok(v) => PropValue::UInt(v),
            Err(_) => PropValue::Int(v),
        };
        let value = match *value {
            ColumnValue::Byte(v) => self.0.scalar(whole(v.into())),
            ColumnValue::Short(v) => self.0.scalar(whole(v.into())),
            ColumnValue::Int(v) => self.0.scalar(whole(v.into())),
            ColumnValue::Long(v) => self.0.scalar(whole(v)),
            ColumnValue::UByte(v) => self.0.scalar(PropValue::UInt(v.into())),
            ColumnValue::UShort(v) => self.0.scalar(PropValue::UInt(v.into())),
            ColumnValue::UInt(v) => self.0.scalar(PropValue::UInt(v.into())),
            ColumnValue::ULong(v) => self.0.scalar(PropValue::UInt(v)),
            ColumnValue::Float(v) => self.0.scalar(PropValue::Double(v.into())),
            ColumnValue::Double(v) => self.0.scalar(PropValue::Double(v)),
            ColumnValue::Bool(v) => self.0.scalar(PropValue::Bool(v)),
            ColumnValue::String(v) | ColumnValue::Json(v) | ColumnValue::DateTime(v) => {
                self.0.string(v)
            }
            ColumnValue::Binary(_) => return Ok(false),
        };
        self.0.cell.tags.push([key, value]);
        Ok(false)
    }
}

/// Add a geometry's parts to the cell, as one geometry of the feature being
/// read, or one for each member of a collection. `declared` is the type the
/// file gives all its geometries, if it does.
fn geometry(
    builder: &mut Builder,
    geometry: Geometry,
    declared: GeometryType,
    positions: &mut Vec<[f64; 2]>,
) -> Result<(), String> {
    let geometry_type = match declared {
        GeometryType::Unknown => geometry.type_(),
        declared => declared,
    };
    if geometry_type == GeometryType::GeometryCollection {
        for member in geometry.parts().into_iter().flatten() {
            self::geometry(builder, member, GeometryType::Unknown, positions)?;
        }
        return Ok(());
    }
    let kind = match geometry_type {
        GeometryType::Point | GeometryType::MultiPoint => GeometryKind::Point,
        GeometryType::LineString | GeometryType::MultiLineString => GeometryKind::Line,
        GeometryType::Polygon | GeometryType::MultiPolygon => GeometryKind::Polygon,
        other => return Err(format!("{other:?} geometries aren't read")),
    };
    let first_part = builder.cell.parts.len() as u32;
    let mut bbox = Bbox::EMPTY;
    match geometry_type {
        GeometryType::MultiPolygon => {
            for polygon in geometry.parts().into_iter().flatten() {
                runs(builder, polygon, kind, positions, &mut bbox)?;
            }
        }
        _ => runs(builder, geometry, kind, positions, &mut bbox)?,
    }
    let parts = (first_part, builder.cell.parts.len() as u32);
    if bbox != Bbox::EMPTY {
        builder.pending.push((kind, parts, bbox));
    }
    Ok(())
}

/// Add the runs of points a geometry holds itself: its points as one part,
/// its lines, or the rings of one polygon, the first its outer ring
fn runs(
    builder: &mut Builder,
    geometry: Geometry,
    kind: GeometryKind,
    positions: &mut Vec<[f64; 2]>,
    bbox: &mut Bbox,
) -> Result<(), String> {
    let Some(xy) = geometry.xy() else {
        return Ok(());
    };
    if xy.len() % 2 == 1 {
        return Err("a geometry has half a point".to_string());
    }
    positions.clear();
    positions.extend((0..xy.len() / 2).map(|i| [xy.get(2 * i), xy.get(2 * i + 1)]));
    // A file can be in another coordinate system without saying which
    let degrees = |[lon, lat]: &[f64; 2]| lon.abs() <= 360.0 && lat.abs() <= 90.0001;
    if let Some([x, y]) = positions.iter().find(|position| !degrees(position)) {
        return Err(format!(
            "its coordinates aren't longitude and latitude (EPSG:4326): {x}, {y}"
        ));
    }
    // One run, unless it says where several end
    let ends: Vec<usize> = match geometry.ends().filter(|_| kind != GeometryKind::Point) {
        Some(ends) if !ends.is_empty() => ends.iter().map(|end| end as usize).collect(),
        _ => vec![positions.len()],
    };
    let mut start = 0;
    for (run, end) in ends.into_iter().enumerate() {
        if end < start || end > positions.len() {
            return Err("a geometry's parts end outside its points".to_string());
        }
        if end > start {
            let exterior = kind == GeometryKind::Polygon && run == 0;
            builder.push_part(&positions[start..end], exterior, bbox);
        }
        start = end;
    }
    Ok(())
}

/// Parse a FlatGeobuf file, keeping the properties `filter` keeps
pub fn parse(file: &[u8], filter: &PropertyFilter) -> Result<SourceCell, String> {
    let failed = |e: flatgeobuf::Error| format!("not a readable FlatGeobuf file: {e}");
    let reader = FgbReader::open(file).map_err(failed)?;
    let header = reader.header();
    // Porter projects from longitude and latitude, as GeoJSON has
    if let Some(code) = header.crs().map(|crs| crs.code())
        && ![0, 84, 4326, 4979].contains(&code)
    {
        return Err(format!(
            "its coordinates are in EPSG:{code}, not longitude and latitude (EPSG:4326)"
        ));
    }
    let declared = header.geometry_type();
    let mut builder = Builder {
        filter: filter.clone(),
        ..Builder::default()
    };
    // Room for what a file this long can hold, whatever its header says
    builder.cell.coords.reserve(file.len() / 16);
    let features = (header.features_count() as usize).min(file.len() / 16);
    builder.cell.features.reserve(features);

    let mut positions = vec![];
    let mut features = reader.select_all_seq().map_err(failed)?;
    while let Some(feature) = features.next().map_err(failed)? {
        let first_tag = builder.cell.tags.len() as u32;
        feature
            .process_properties(&mut Properties(&mut builder))
            .map_err(|e| format!("a feature's properties can't be read: {e}"))?;
        if let Some(shape) = feature.geometry() {
            geometry(&mut builder, shape, declared, &mut positions)?;
        }
        builder.finish_feature(None, first_tag);
    }
    Ok(builder.cell)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use flatgeobuf::{FgbCrs, FgbWriter, FgbWriterOptions};
    use geozero::GeozeroDatasource;
    use geozero::geojson::GeoJsonReader;
    use serde_json::json;

    /// How a file is written: its features in the order given, as they are,
    /// in longitude and latitude, unless a test says otherwise
    fn options() -> FgbWriterOptions<'static> {
        FgbWriterOptions {
            write_index: false,
            detect_type: false,
            promote_to_multi: false,
            crs: FgbCrs {
                code: 4326,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    fn written(geojson: &str, geometry_type: GeometryType, options: FgbWriterOptions) -> Vec<u8> {
        let mut writer = FgbWriter::create_with_options("test", geometry_type, options).unwrap();
        GeoJsonReader(geojson.as_bytes())
            .process(&mut writer)
            .unwrap();
        let mut file = vec![];
        writer.write(&mut file).unwrap();
        file
    }

    /// A GeoJSON feature collection as a FlatGeobuf file
    pub(crate) fn from_geojson(geojson: &str) -> Vec<u8> {
        written(geojson, GeometryType::Unknown, options())
    }

    /// A cell's features, each as its kind, parts and properties by name
    fn described(cell: &SourceCell) -> Vec<String> {
        let describe = |feature: &super::super::SourceFeature| {
            let parts: Vec<_> = (feature.parts.0..feature.parts.1)
                .map(|part| (cell.parts[part as usize].exterior, cell.part_coords(part)))
                .collect();
            let mut properties: Vec<_> = cell.tags
                [feature.tags.0 as usize..feature.tags.1 as usize]
                .iter()
                .map(|tag| (&cell.keys[tag[0] as usize], &cell.values[tag[1] as usize]))
                .collect();
            properties.sort_by_key(|(name, _)| *name);
            format!(
                "{:?} {parts:?} {properties:?} {:?}",
                feature.kind, feature.bbox
            )
        };
        cell.features.iter().map(describe).collect()
    }

    fn collection() -> String {
        // Every feature has the same properties, as tables have: the writer
        // numbers a feature's properties as they come
        let feature = |name: &str, rank: u8, depth: i32, geometry: serde_json::Value| {
            let properties = json!({
                "DEPTH": depth, "LABELRANK": rank, "MIN_LABEL": rank as f64 + 0.7,
                "NAME": name, "OPEN": rank.is_multiple_of(2),
            });
            json!({ "type": "Feature", "properties": properties, "geometry": geometry })
        };
        let ring = |x: f64, y: f64, size: f64| {
            json!([
                [x, y],
                [x + size, y],
                [x + size, y + size],
                [x, y + size],
                [x, y]
            ])
        };
        let point = json!({ "type": "Point", "coordinates": [12.5, 41.9] });
        let points = json!({ "type": "MultiPoint", "coordinates": [[1, 2], [3, 4]] });
        let line = json!({ "type": "LineString", "coordinates": [[0, 0], [1, 1], [2, 0]] });
        let lines = json!({ "type": "MultiLineString", "coordinates":
            [[[0, 0], [1, 1]], [[5, 5], [6, 6], [7, 5]]] });
        let polygon = json!({ "type": "Polygon", "coordinates":
            [ring(0.0, 0.0, 10.0), ring(2.0, 2.0, 1.0)] });
        let polygons = json!({ "type": "MultiPolygon", "coordinates":
            [[ring(20.0, 0.0, 4.0), ring(21.0, 1.0, 1.0)], [ring(30.0, 0.0, 2.0)]] });
        json!({ "type": "FeatureCollection", "features": [
            feature("Somewhere", 2, -40, point),
            feature("Dots", 3, 0, points),
            feature("A border", 4, 7, line),
            feature("A coast", 5, -1, lines),
            feature("With a lake", 6, 300, polygon),
            feature("Islands", 7, 12, polygons),
        ] })
        .to_string()
    }

    #[test]
    fn reads_what_geojson_of_the_same_features_does() {
        let geojson = collection();
        let from_geojson = SourceCell::parse(geojson.as_bytes()).unwrap();
        assert_eq!(from_geojson.features.len(), 6);

        // Through `read`, which tells the two kinds of file apart
        let all = PropertyFilter::All;
        let file = self::from_geojson(&geojson);
        let cell = SourceCell::read(&file, &all).unwrap();
        assert_eq!(described(&cell), described(&from_geojson));
        assert_eq!(cell.bbox, from_geojson.bbox);
        let read_as_geojson = SourceCell::read(geojson.as_bytes(), &all).unwrap();
        assert_eq!(described(&read_as_geojson), described(&from_geojson));
    }

    #[test]
    fn reads_files_of_one_geometry_type_with_an_index() {
        // As GDAL writes them: every polygon as a multipolygon, the type in
        // the header alone, and the features in the order of their index
        let polygons = json!({ "type": "FeatureCollection", "features": [
            { "type": "Feature", "properties": { "NAME": "One" }, "geometry": { "type": "Polygon",
                "coordinates": [[[0, 0], [4, 0], [4, 4], [0, 0]], [[1, 1], [2, 1], [2, 2], [1, 1]]] } },
            { "type": "Feature", "properties": { "NAME": "Two" }, "geometry": { "type": "MultiPolygon",
                "coordinates": [[[[50, 0], [54, 0], [54, 4], [50, 0]]], [[[60, 0], [64, 0], [64, 4], [60, 0]]]] } },
        ] })
        .to_string();
        let options = FgbWriterOptions {
            write_index: true,
            promote_to_multi: true,
            ..options()
        };
        let file = written(&polygons, GeometryType::MultiPolygon, options);
        let mut read = described(&parse(&file, &PropertyFilter::All).unwrap());
        let mut expected = described(&SourceCell::parse(polygons.as_bytes()).unwrap());
        read.sort();
        expected.sort();
        assert_eq!(read, expected);
    }

    #[test]
    fn keeps_the_properties_asked_for() {
        let file = from_geojson(&collection());
        let only = PropertyFilter::Only(["NAME".to_string()].into());
        let cell = parse(&file, &only).unwrap();
        assert_eq!(cell.keys, ["NAME"]);
        assert_eq!(cell.tags.len(), 6);
        assert_eq!(cell.features.len(), 6);
    }

    #[test]
    fn refuses_files_it_would_draw_wrong() {
        // Coordinates that aren't longitude and latitude
        let mercator = FgbWriterOptions {
            crs: FgbCrs {
                code: 3857,
                ..Default::default()
            },
            ..options()
        };
        let file = written(&collection(), GeometryType::Unknown, mercator);
        let error = parse(&file, &PropertyFilter::All).unwrap_err();
        assert!(error.contains("EPSG:3857"), "{error}");

        // Or that are in metres, in a file that doesn't say what they're in
        let metres = json!({ "type": "FeatureCollection", "features": [{
            "type": "Feature", "properties": { "NAME": "Somewhere" },
            "geometry": { "type": "LineString", "coordinates": [[500000, 4649776], [500100, 4649876]] },
        }] })
        .to_string();
        let unsaid = FgbWriterOptions {
            crs: FgbCrs::default(),
            ..options()
        };
        let file = written(&metres, GeometryType::Unknown, unsaid);
        let error = parse(&file, &PropertyFilter::All).unwrap_err();
        assert!(error.contains("aren't longitude and latitude"), "{error}");

        // A file cut short, or that only starts like one: an error, no panic
        let file = from_geojson(&collection());
        for cut in [3, 8, 40, file.len() / 2, file.len() - 5] {
            assert!(parse(&file[..cut], &PropertyFilter::All).is_err(), "{cut}");
        }
        assert!(SourceCell::read(b"fgb, said the file", &PropertyFilter::All).is_err());
    }
}
