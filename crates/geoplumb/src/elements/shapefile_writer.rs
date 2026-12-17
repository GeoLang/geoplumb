use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use projicio_core::iso19111::{WktDialect, WktLayout};
use serde_json::Value;
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString, Polygon, signed_ring_area};

use super::stac::civil_from_days;
use super::vector::{
    OgrFieldType, geometry_envelope, integer_value, property_types, real_value, text_value,
};
use crate::caps::Crs;
use crate::chunk::VectorFeature;
use crate::error::{Error, Result};
use crate::window::Bbox;

pub struct RenamedField {
    pub property: String,
    pub field: String,
}

// gdal's VSI_SHP_WriteMoreDataOK warns past this size, and stops there under 2GB_LIMIT=YES
const MAX_FILE_BYTES: u64 = i32::MAX as u64;

fn grown_length(length: u64, added: u64) -> std::result::Result<u64, String> {
    let grown = length + added;
    if grown > MAX_FILE_BYTES {
        return Err(format!(
            "reaches {grown} bytes, over the 2 GB a shapefile's files can have"
        ));
    }
    Ok(grown)
}

const MAX_FIELD_NAME_BYTES: usize = 10;

fn cut_at_character(text: &str, max_bytes: usize) -> &str {
    &text[..text.floor_char_boundary(max_bytes)]
}

fn field_names(properties: &[&str]) -> std::result::Result<Vec<String>, String> {
    let upper_properties: HashSet<String> = properties
        .iter()
        .map(|property| property.to_ascii_uppercase())
        .collect();
    let mut taken: HashSet<String> = HashSet::new();
    let mut last_suffixes: HashMap<String, usize> = HashMap::new();
    let mut names = Vec::with_capacity(properties.len());
    for property in properties {
        let mut name = property.to_string();
        let upper = property.to_ascii_uppercase();
        // ogr2ogr numbers a field whose name is taken from 2 up, before the driver cuts the name
        if taken.contains(&upper) {
            let suffix = last_suffixes.entry(upper.clone()).or_insert(1);
            loop {
                *suffix += 1;
                let numbered = format!("{upper}{suffix}");
                if !taken.contains(&numbered) && !upper_properties.contains(&numbered) {
                    break;
                }
            }
            name.push_str(&suffix.to_string());
        }
        // gdal's OGRShapeLayer::CreateField cuts, trims and numbers a name this way
        let cut = cut_at_character(&name, MAX_FIELD_NAME_BYTES)
            .trim_end()
            .replace(':', "_");
        let stem = cut_at_character(&cut, 8);
        let field = std::iter::once(cut.clone())
            .chain((1..10).map(|number| format!("{stem}_{number}")))
            .chain((10..100).map(|number| format!("{stem}{number}")))
            .find(|candidate| !taken.contains(&candidate.to_ascii_uppercase()))
            .ok_or_else(|| {
                format!("over 100 properties are named {cut} once cut to 10 bytes, rename some")
            })?;
        if field.is_empty() || field.contains('\0') {
            return Err(format!("property {property:?} is no name for a .dbf field"));
        }
        taken.insert(field.to_ascii_uppercase());
        names.push(field);
    }
    Ok(names)
}

const REAL_WIDTH: usize = 24;
const REAL_DECIMALS: usize = 15;

fn real_text(value: f64) -> String {
    // gdal writes a Real as %24.15f cut to 24 characters
    let fixed = format!("{value:.REAL_DECIMALS$}");
    let cut = &fixed[..fixed.len().min(REAL_WIDTH)];
    let reads_back = cut.parse::<f64>() == Ok(value);
    if reads_back {
        return cut.to_string();
    }
    let shortest = value.to_string();
    if shortest.len() <= REAL_WIDTH {
        return shortest;
    }
    format!("{value:e}")
}

fn field_text(field_type: OgrFieldType, value: &Value) -> String {
    match field_type {
        OgrFieldType::Boolean => String::from(if integer_value(value) == 1 { "T" } else { "F" }),
        OgrFieldType::Integer | OgrFieldType::Integer64 => integer_value(value).to_string(),
        OgrFieldType::Float32 | OgrFieldType::Real => real_text(real_value(value)),
        OgrFieldType::String => text_value(value),
    }
}

const MAX_FIELD_WIDTH: usize = 254;

struct Column<'a> {
    property: &'a str,
    name: String,
    field_type: OgrFieldType,
    width: usize,
}

impl Column<'_> {
    fn text(&self, feature: &VectorFeature) -> Option<String> {
        feature
            .properties
            .get(self.property)
            .filter(|value| !value.is_null())
            .map(|value| field_text(self.field_type, value))
    }
}

fn columns(features: &[VectorFeature]) -> std::result::Result<Vec<Column<'_>>, String> {
    let types = property_types(features);
    let properties: Vec<&str> = types.keys().copied().collect();
    let names = field_names(&properties)?;
    types
        .into_iter()
        .zip(names)
        .map(|((property, field_type), name)| {
            // the widths gdal's CreateField gives a field with none, which a longer value extends
            let default_width = match field_type {
                OgrFieldType::Boolean => 1,
                OgrFieldType::Integer => 9,
                OgrFieldType::Integer64 => 18,
                OgrFieldType::Float32 | OgrFieldType::Real => REAL_WIDTH,
                OgrFieldType::String => 80,
            };
            let mut column = Column {
                property,
                name,
                field_type,
                width: default_width,
            };
            for feature in features {
                let Some(text) = column.text(feature) else {
                    continue;
                };
                if text.len() > MAX_FIELD_WIDTH {
                    return Err(format!(
                        "property {property} of feature {} is {} bytes of text, and a .dbf field \
                         has at most {MAX_FIELD_WIDTH}",
                        feature.id,
                        text.len()
                    ));
                }
                if text.contains('\0') {
                    return Err(format!(
                        "property {property} of feature {} has a NUL character",
                        feature.id
                    ));
                }
                column.width = column.width.max(text.len());
            }
            Ok(column)
        })
        .collect()
}

struct DbfField {
    name: String,
    type_letter: u8,
    width: usize,
    decimals: usize,
}

fn dbf_header(
    fields: &[DbfField],
    records: usize,
) -> std::result::Result<(Vec<u8>, usize), String> {
    let record_length = 1 + fields.iter().map(|field| field.width).sum::<usize>();
    let header_length = 32 + 32 * fields.len() + 1;
    let too_long = |what: &str, length: usize| {
        format!(
            "{} fields give {what} of {length} bytes, and a .dbf has at most 65535",
            fields.len()
        )
    };
    let header_length_field =
        u16::try_from(header_length).map_err(|_| too_long("a header", header_length))?;
    let record_length_field =
        u16::try_from(record_length).map_err(|_| too_long("records", record_length))?;
    let records_field =
        u32::try_from(records).map_err(|_| format!("{records} records do not fit a .dbf"))?;
    let days = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|e| format!("the system clock is before 1970: {e}"))?
        .as_secs()
        / 86400;
    let (year, month, day) = civil_from_days(days as i64);

    let mut header = vec![3, (year - 1900) as u8, month as u8, day as u8];
    header.extend(records_field.to_le_bytes());
    header.extend(header_length_field.to_le_bytes());
    header.extend(record_length_field.to_le_bytes());
    header.resize(32, 0);
    for field in fields {
        let mut descriptor = field.name.as_bytes().to_vec();
        descriptor.resize(11, 0);
        descriptor.push(field.type_letter);
        descriptor.resize(16, 0);
        descriptor.push(field.width as u8);
        descriptor.push(field.decimals as u8);
        descriptor.resize(32, 0);
        header.extend(descriptor);
    }
    header.push(0x0D);
    Ok((header, record_length))
}

fn write_dbf(
    out: &mut impl Write,
    features: &[VectorFeature],
    columns: &[Column],
) -> std::result::Result<(), String> {
    // a .dbf needs a field, and gdal gives a layer without any this one of record numbers
    let record_number_field = DbfField {
        name: "FID".into(),
        type_letter: b'N',
        width: 11,
        decimals: 0,
    };
    let fields: Vec<DbfField> = match columns {
        [] => vec![record_number_field],
        _ => columns
            .iter()
            .map(|column| DbfField {
                name: column.name.clone(),
                type_letter: match column.field_type {
                    OgrFieldType::Boolean => b'L',
                    OgrFieldType::String => b'C',
                    _ => b'N',
                },
                width: column.width,
                decimals: match column.field_type {
                    OgrFieldType::Float32 | OgrFieldType::Real => REAL_DECIMALS,
                    _ => 0,
                },
            })
            .collect(),
    };
    let (header, record_length) = dbf_header(&fields, features.len())?;
    grown_length(
        header.len() as u64 + 1,
        features.len() as u64 * record_length as u64,
    )?;
    let io_error = |e: std::io::Error| e.to_string();
    out.write_all(&header).map_err(io_error)?;
    for (index, feature) in features.iter().enumerate() {
        let texts: Vec<Option<String>> = match columns {
            [] => vec![Some(index.to_string())],
            _ => columns.iter().map(|column| column.text(feature)).collect(),
        };
        let mut record = String::with_capacity(record_length);
        record.push(' ');
        for (field, text) in fields.iter().zip(texts) {
            // the characters gdal's DBFGetNullCharacter fills a null of each type with
            let null_character = match field.type_letter {
                b'N' => '*',
                b'L' => '?',
                _ => ' ',
            };
            let text = text.unwrap_or_else(|| null_character.to_string().repeat(field.width));
            let padding = " ".repeat(field.width - text.len());
            let (before, after) = match field.type_letter {
                b'N' => (padding.as_str(), ""),
                _ => ("", padding.as_str()),
            };
            record.extend([before, &text, after]);
        }
        out.write_all(record.as_bytes()).map_err(io_error)?;
    }
    // dbf files end in this byte
    out.write_all(&[0x1A]).map_err(io_error)
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ShapeType {
    Point = 1,
    PolyLine = 3,
    Polygon = 5,
    MultiPoint = 8,
}

fn shape_type(geometry: &FeatureGeometry) -> Option<ShapeType> {
    match geometry {
        FeatureGeometry::Point(_) => Some(ShapeType::Point),
        FeatureGeometry::MultiPoint(_) => Some(ShapeType::MultiPoint),
        FeatureGeometry::LineString(_) | FeatureGeometry::MultiLineString(_) => {
            Some(ShapeType::PolyLine)
        }
        FeatureGeometry::Polygon(_) | FeatureGeometry::MultiPolygon(_) => Some(ShapeType::Polygon),
        FeatureGeometry::GeometryCollection(_) => None,
    }
}

fn layer_shape_type(features: &[VectorFeature]) -> std::result::Result<ShapeType, String> {
    let mut layer_type: Option<(ShapeType, &VectorFeature)> = None;
    for feature in features {
        let feature_type = shape_type(&feature.geometry).ok_or_else(|| {
            format!(
                "feature {} is a geometry collection, which a shapefile has no shape for",
                feature.id
            )
        })?;
        match layer_type {
            Some((first_type, first)) if first_type != feature_type => {
                return Err(format!(
                    "features {} and {} are of two shape types, and a shapefile has only points, \
                     only multipoints, only lines or only polygons",
                    first.id, feature.id
                ));
            }
            Some(_) => {}
            None => layer_type = Some((feature_type, feature)),
        }
    }
    // gdal writes a layer of unknown geometry type with no features as lines
    Ok(layer_type.map_or(ShapeType::PolyLine, |(shape_type, _)| shape_type))
}

fn polygon_parts(polygon: &Polygon) -> Vec<Vec<Coord>> {
    // shapefiles have clockwise outer rings and counterclockwise holes
    let wound = |ring: &[Coord], clockwise: bool| {
        let mut coords = ring.to_vec();
        if coords.first() != coords.last() {
            coords.push(coords[0]);
        }
        if (signed_ring_area(&coords) < 0.0) != clockwise {
            coords.reverse();
        }
        coords
    };
    std::iter::once(wound(polygon.exterior().coords(), true))
        .chain(
            polygon
                .interiors()
                .iter()
                .map(|hole| wound(hole.coords(), false)),
        )
        .filter(|part| !part.is_empty())
        .collect()
}

fn shape_parts(geometry: &FeatureGeometry) -> Vec<Vec<Coord>> {
    let line_parts = |lines: &[LineString]| -> Vec<Vec<Coord>> {
        lines
            .iter()
            .map(|line| line.coords().to_vec())
            .filter(|part| !part.is_empty())
            .collect()
    };
    match geometry {
        FeatureGeometry::Point(point) => vec![vec![point.0]],
        FeatureGeometry::MultiPoint(points) => {
            vec![points.points().iter().map(|point| point.0).collect()]
        }
        FeatureGeometry::LineString(line) => line_parts(std::slice::from_ref(line)),
        FeatureGeometry::MultiLineString(lines) => line_parts(lines.linestrings()),
        FeatureGeometry::Polygon(polygon) => polygon_parts(polygon),
        FeatureGeometry::MultiPolygon(polygons) => {
            polygons.polygons().iter().flat_map(polygon_parts).collect()
        }
        FeatureGeometry::GeometryCollection(members) => {
            members.iter().flat_map(shape_parts).collect()
        }
    }
}

fn push_count(content: &mut Vec<u8>, count: usize) {
    let count = u32::try_from(count).expect("a geometry in memory has under 2^32 vertices");
    content.extend(count.to_le_bytes());
}

struct Shape {
    content: Vec<u8>,
    extent: Option<Bbox>,
}

fn push_bounds(bytes: &mut Vec<u8>, bounds: &Bbox) {
    for bound in [bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y] {
        bytes.extend(bound.to_le_bytes());
    }
}

fn shape(
    shape_type: ShapeType,
    geometry: &FeatureGeometry,
) -> std::result::Result<Shape, &'static str> {
    let parts = shape_parts(geometry);
    let points: Vec<Coord> = parts.iter().flatten().copied().collect();
    if points.is_empty() {
        // shape type 0 is a null shape
        return Ok(Shape {
            content: 0i32.to_le_bytes().to_vec(),
            extent: None,
        });
    }
    if points
        .iter()
        .any(|point| !point.x.is_finite() || !point.y.is_finite())
    {
        return Err("has a coordinate that is not a finite number");
    }
    let envelope = geometry_envelope(geometry);
    let extent = Bbox::new(
        envelope.min_x,
        envelope.min_y,
        envelope.max_x,
        envelope.max_y,
    );
    let mut content = (shape_type as i32).to_le_bytes().to_vec();
    if shape_type != ShapeType::Point {
        push_bounds(&mut content, &extent);
    }
    if matches!(shape_type, ShapeType::PolyLine | ShapeType::Polygon) {
        push_count(&mut content, parts.len());
    }
    if shape_type != ShapeType::Point {
        push_count(&mut content, points.len());
    }
    if matches!(shape_type, ShapeType::PolyLine | ShapeType::Polygon) {
        let mut start = 0;
        for part in &parts {
            push_count(&mut content, start);
            start += part.len();
        }
    }
    for point in points {
        content.extend(point.x.to_le_bytes());
        content.extend(point.y.to_le_bytes());
    }
    Ok(Shape {
        content,
        extent: Some(extent),
    })
}

fn word_count(bytes: u64) -> [u8; 4] {
    // shapefile lengths and offsets count 16 bit words
    let words = u32::try_from(bytes / 2).expect("a shapefile under 2 GB has under 2^32 words");
    words.to_be_bytes()
}

const SHAPE_HEADER_BYTES: u64 = 100;

fn shape_header(length: u64, shape_type: ShapeType, extent: Option<Bbox>) -> Vec<u8> {
    let mut header = 9994i32.to_be_bytes().to_vec();
    header.resize(24, 0);
    header.extend(word_count(length));
    header.extend(1000i32.to_le_bytes());
    header.extend((shape_type as i32).to_le_bytes());
    if let Some(extent) = extent {
        push_bounds(&mut header, &extent);
    }
    header.resize(SHAPE_HEADER_BYTES as usize, 0);
    header
}

fn write_shapes(
    shp: &mut (impl Write + Seek),
    shx: &mut impl Write,
    features: &[VectorFeature],
) -> std::result::Result<(), String> {
    let io_error = |e: std::io::Error| e.to_string();
    let shape_type = layer_shape_type(features)?;
    shp.write_all(&[0; SHAPE_HEADER_BYTES as usize])
        .map_err(io_error)?;
    let mut length = SHAPE_HEADER_BYTES;
    let mut extent: Option<Bbox> = None;
    let mut index = Vec::with_capacity(features.len() * 8);
    for (position, feature) in features.iter().enumerate() {
        let shape = shape(shape_type, &feature.geometry)
            .map_err(|e| format!("feature {} {e}", feature.id))?;
        extent = match (extent, shape.extent) {
            (Some(a), Some(b)) => Some(a.union(&b)),
            (a, b) => a.or(b),
        };
        let offset = length;
        length = grown_length(length, 8 + shape.content.len() as u64)?;
        let content_words = word_count(shape.content.len() as u64);
        index.extend(word_count(offset));
        index.extend(content_words);
        let record_number = (position as u32 + 1).to_be_bytes();
        for bytes in [&record_number[..], &content_words, &shape.content] {
            shp.write_all(bytes).map_err(io_error)?;
        }
    }
    shp.seek(SeekFrom::Start(0)).map_err(io_error)?;
    shp.write_all(&shape_header(length, shape_type, extent))
        .map_err(io_error)?;
    let index_length = SHAPE_HEADER_BYTES + index.len() as u64;
    shx.write_all(&shape_header(index_length, shape_type, extent))
        .map_err(io_error)?;
    shx.write_all(&index).map_err(io_error)
}

pub fn write_shapefile(
    path: &Path,
    features: &[VectorFeature],
    crs: &Crs,
) -> Result<Vec<RenamedField>> {
    let in_file = |path: &Path, message: String| {
        let name = path.file_name().unwrap_or_default().display();
        Error::Write(format!("{name}: {message}"))
    };
    let create = |path: &Path| {
        File::create(path)
            .map(BufWriter::new)
            .map_err(|e| in_file(path, e.to_string()))
    };
    let columns = columns(features).map_err(|e| in_file(path, e))?;
    // gdal's ICreateLayer writes the .prj as one line of ESRI WKT1 with no newline
    let prj = crs
        .projicio()?
        .to_wkt(WktDialect::Wkt1Esri, WktLayout::SingleLine)
        .map_err(|e| in_file(path, format!("{crs} has no ESRI WKT for a .prj: {e}")))?;

    let shx_path = path.with_extension("shx");
    let (mut shp, mut shx) = (create(path)?, create(&shx_path)?);
    write_shapes(&mut shp, &mut shx, features).map_err(|e| in_file(path, e))?;
    let dbf_path = path.with_extension("dbf");
    let mut dbf = create(&dbf_path)?;
    write_dbf(&mut dbf, features, &columns).map_err(|e| in_file(&dbf_path, e))?;
    for (file, path) in [
        (&mut shp, path),
        (&mut shx, shx_path.as_path()),
        (&mut dbf, dbf_path.as_path()),
    ] {
        file.flush().map_err(|e| in_file(path, e.to_string()))?;
    }
    for (extension, text) in [("prj", prj.as_str()), ("cpg", "UTF-8")] {
        let path = path.with_extension(extension);
        std::fs::write(&path, text).map_err(|e| in_file(&path, e.to_string()))?;
    }
    Ok(columns
        .into_iter()
        .filter(|column| column.name != column.property)
        .map(|column| RenamedField {
            property: column.property.to_string(),
            field: column.name,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_file_stops_at_the_2_gb_gdal_s_limit_option_stops_at() {
        assert_eq!(grown_length(2_147_483_600, 47), Ok(2_147_483_647));
        let error = grown_length(2_147_483_600, 48).unwrap_err();
        assert!(error.contains("2 GB"), "{error}");
    }
}
