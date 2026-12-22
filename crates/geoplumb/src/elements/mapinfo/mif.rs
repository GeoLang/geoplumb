use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{Coord, LineString, MultiLineString, MultiPoint, Point};

use super::super::ogr_text::{DateKind, gdal_atof, gdal_atoll, json_real, ogr_integer};
use super::super::organize_polygons::polygons_from_rings;
use super::super::vector::OgrLayer;
use super::coordsys::{crs_from_projection_info, projection_info_from_coordsys};
use super::fields::{DateParts, MapInfoField, MapInfoFieldType, TextEncoding, charset_encoding};
use super::objects::{
    arc_line, close_ring, ellipse_polygon, ordered_bounds, polygons_geometry, rectangle_polygon,
    text_point,
};
use super::{atoi, existing_file_with_extension, split_lines, starts_with_word, tokens};
use crate::window::Bbox;

pub(super) fn read_mif(path: &Path) -> Result<OgrLayer, String> {
    // gdal's MIFFile::Open keeps an upper case .MID or .MIF extension upper case
    let upper_case = path
        .extension()
        .is_some_and(|extension| extension == "MID" || extension == "MIF");
    let mif_extension = if upper_case { "MIF" } else { "mif" };
    let mif_path = existing_file_with_extension(path, mif_extension)
        .ok_or_else(|| format!("no .{mif_extension} file to open"))?;
    let mif_bytes = std::fs::read(&mif_path).map_err(|e| format!("{}: {e}", mif_path.display()))?;
    let lines = split_lines(&mif_bytes);
    let header = parse_header(&lines)?;
    let mid_extension = match mif_path
        .extension()
        .is_some_and(|extension| extension == "MIF")
    {
        true => "MID",
        false => "mid",
    };
    // gdal reads a .mif whose .mid is missing with every field unset
    let mid_path = (header.attribute_count > 0)
        .then(|| existing_file_with_extension(&mif_path, mid_extension))
        .flatten();
    let mid_bytes = match &mid_path {
        Some(mid_path) => {
            Some(std::fs::read(mid_path).map_err(|e| format!("{}: {e}", mid_path.display()))?)
        }
        None => None,
    };
    let mid = mid_bytes.as_deref().map(|bytes| MidRecords {
        lines: split_lines(bytes),
        next: 0,
        delimiter: &header.delimiter,
    });
    let features = read_features(&lines, &header, mid)?;
    // gdal warns and gives the layer no crs when the CoordSys value does not parse
    let crs = match header
        .coordsys
        .as_deref()
        .map(projection_info_from_coordsys)
    {
        Some(Ok(info)) => crs_from_projection_info(&info)?,
        Some(Err(_)) | None => None,
    };
    Ok(OgrLayer {
        collection: FeatureCollection { features },
        crs,
        // gdal's MIFFile::Open counts the object types only in a file it has already scanned, which it never has
        ogr_geometry_type: "Geometry",
        ogr_field_types: header
            .fields
            .iter()
            .map(|field| (field.name.clone(), field.field_type.ogr_name()))
            .collect(),
        extent: data_extent(&lines, &header),
    })
}

fn line_tokens(line: Option<&[u8]>, delimiters: &[u8]) -> Vec<Vec<u8>> {
    line.map_or_else(Vec::new, |line| tokens(line, delimiters))
}

fn atof(token: &[u8]) -> f64 {
    gdal_atof(&String::from_utf8_lossy(token))
}

const FEATURE_KEYWORDS: [&str; 12] = [
    "NONE",
    "POINT",
    "LINE",
    "PLINE",
    "REGION",
    "ARC",
    "TEXT",
    "RECT",
    "ROUNDRECT",
    "ELLIPSE",
    "MULTIPOINT",
    "COLLECTION",
];

fn is_feature_start(line: &[u8]) -> bool {
    // gdal's MIDDATAFile::IsValidFeature splits the line on spaces only
    tokens(line, b" ").first().is_some_and(|first| {
        FEATURE_KEYWORDS
            .iter()
            .any(|keyword| first.eq_ignore_ascii_case(keyword.as_bytes()))
    })
}

struct MifLines<'a> {
    lines: &'a [&'a [u8]],
    next: usize,
    last: Option<&'a [u8]>,
    skips_tabs: bool,
}

impl<'a> MifLines<'a> {
    fn new(lines: &'a [&'a [u8]], skips_tabs: bool) -> MifLines<'a> {
        MifLines {
            lines,
            next: 0,
            last: None,
            skips_tabs,
        }
    }

    fn read(&mut self) -> Option<&'a [u8]> {
        // gdal's MIDDATAFile::GetLine skips leading spaces, and leading tabs unless tab is the delimiter
        let line = self.lines.get(self.next).map(|line| {
            let skipped = line
                .iter()
                .take_while(|&&byte| byte == b' ' || (self.skips_tabs && byte == b'\t'))
                .count();
            &line[skipped..]
        });
        self.next += usize::from(line.is_some());
        self.last = line;
        line
    }

    fn skip_past_data_line(&mut self) {
        while let Some(line) = self.read() {
            if starts_with_word(line, "DATA") {
                return;
            }
        }
    }

    fn skip_to_feature(&mut self) {
        while let Some(line) = self.read() {
            if is_feature_start(line) {
                return;
            }
        }
    }

    fn skip_to_feature_from_last(&mut self) {
        let mut line = self.last;
        while let Some(current) = line {
            if is_feature_start(current) {
                return;
            }
            line = self.read();
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Transform {
    x_multiplier: f64,
    y_multiplier: f64,
    x_displacement: f64,
    y_displacement: f64,
}

impl Transform {
    fn coord(&self, x: &[u8], y: &[u8]) -> Coord {
        Coord::new(
            atof(x) * self.x_multiplier + self.x_displacement,
            atof(y) * self.y_multiplier + self.y_displacement,
        )
    }
}

struct Header {
    fields: Vec<MapInfoField>,
    attribute_count: i32,
    encoding: &'static TextEncoding,
    delimiter: Vec<u8>,
    transform: Transform,
    coordsys: Option<String>,
    has_features: bool,
}

fn parse_header(lines: &[&[u8]]) -> Result<Header, String> {
    // gdal's MIFFile::ParseMIFHeader, reading lines before the delimiter is known, so leading tabs stay
    let mut reader = MifLines::new(lines, false);
    let mut fields = Vec::new();
    let mut taken_names = HashSet::new();
    let mut attribute_count = 0;
    let mut encoding = &TextEncoding::Undeclared;
    let mut delimiter = b"\t".to_vec();
    let mut transform = Transform {
        x_multiplier: 1.0,
        y_multiplier: 1.0,
        x_displacement: 0.0,
        y_displacement: 0.0,
    };
    let mut coordsys: Vec<u8> = Vec::new();
    let mut columns_left = 0;
    let mut in_columns = false;
    let mut all_columns_read = false;
    let mut in_coordsys = false;
    let mut unique_seen = false;
    let mut index_seen = false;
    let mut line_count = 0;
    while let Some(line) = reader.read() {
        if all_columns_read && starts_with_word(line, "Data") {
            break;
        }
        line_count += 1;
        if line_count == 100_000 {
            return Err("the header has too many lines".to_string());
        }
        if in_columns && columns_left > 0 {
            let words = tokens(line, b" (,)\t");
            match MapInfoFieldType::from_tokens(&words) {
                Some(field_type) => {
                    let name = normalized_field_name(&words[0], encoding, &mut taken_names);
                    fields.push(MapInfoField { name, field_type });
                    columns_left -= 1;
                    if columns_left == 0 {
                        all_columns_read = true;
                        in_columns = false;
                    }
                }
                None => in_columns = false,
            }
        } else if starts_with_word(line, "VERSION") {
            in_columns = false;
            in_coordsys = false;
        } else if starts_with_word(line, "CHARSET") {
            in_columns = false;
            in_coordsys = false;
            if let [_, charset] = tokens(line, b" ()\t").as_slice() {
                encoding = charset_encoding(charset);
            }
        } else if starts_with_word(line, "DELIMITER") {
            in_columns = false;
            in_coordsys = false;
            if let [_, declared] = tokens(line, b" ()\t").as_slice() {
                delimiter = declared.clone();
            }
        } else if !unique_seen && starts_with_word(line, "UNIQUE") {
            in_columns = false;
            in_coordsys = false;
            unique_seen = true;
        } else if !index_seen && starts_with_word(line, "INDEX") {
            in_columns = false;
            in_coordsys = false;
            index_seen = true;
        } else if coordsys.is_empty() && starts_with_word(line, "COORDSYS") && line.len() >= 9 {
            in_coordsys = true;
            coordsys = line[9..].to_vec();
        } else if starts_with_word(line, "TRANSFORM") {
            in_columns = false;
            in_coordsys = false;
            if let [
                _,
                x_multiplier,
                y_multiplier,
                x_displacement,
                y_displacement,
            ] = tokens(line, b" ,\t").as_slice()
            {
                // gdal's mitab takes a zero multiplier as one
                let multiplier = |token: &[u8]| {
                    let value = atof(token);
                    if value == 0.0 { 1.0 } else { value }
                };
                transform = Transform {
                    x_multiplier: multiplier(x_multiplier),
                    y_multiplier: multiplier(y_multiplier),
                    x_displacement: atof(x_displacement),
                    y_displacement: atof(y_displacement),
                };
            }
        } else if starts_with_word(line, "COLUMNS") {
            in_coordsys = false;
            in_columns = true;
            match tokens(line, b" ()\t").as_slice() {
                [_, count] => {
                    columns_left = atoi(count);
                    attribute_count = columns_left;
                    if columns_left == 0 {
                        all_columns_read = true;
                        in_columns = false;
                    }
                }
                _ => {
                    in_columns = false;
                    attribute_count = 0;
                }
            }
        } else if in_coordsys {
            if coordsys.len() > 10_000 {
                return Err("the CoordSys value is too long".to_string());
            }
            coordsys.push(b' ');
            coordsys.extend_from_slice(line);
        }
    }
    if !all_columns_read {
        return Err(
            "the header has no Columns line or fewer field lines than it declares".to_string(),
        );
    }
    if !reader
        .last
        .is_some_and(|line| starts_with_word(line, "DATA"))
    {
        return Err("the header has no Data line".to_string());
    }
    reader.skip_to_feature();
    Ok(Header {
        fields,
        attribute_count,
        encoding,
        delimiter,
        transform,
        coordsys: (!coordsys.is_empty()).then(|| String::from_utf8_lossy(&coordsys).into_owned()),
        has_features: reader.last.is_some(),
    })
}

fn normalized_field_name(
    raw: &[u8],
    encoding: &TextEncoding,
    taken_names: &mut HashSet<Vec<u8>>,
) -> String {
    // gdal's IMapInfoFile::NormalizeFieldName cuts names to 31 bytes and numbers repeats, comparing ascii upper case
    let stem = &raw[..raw.len().min(29)];
    let mut candidate = raw[..raw.len().min(31)].to_vec();
    for number in 1..100 {
        if !taken_names.contains(&candidate.to_ascii_uppercase()) {
            break;
        }
        let suffix = match number {
            1..10 => format!("_{number}"),
            _ => format!("{number:02}"),
        };
        candidate = [stem, suffix.as_bytes()].concat();
    }
    let name = encoding.decode(&candidate);
    taken_names.insert(name.as_bytes().to_ascii_uppercase());
    name
}

struct MidRecords<'a> {
    lines: Vec<&'a [u8]>,
    next: usize,
    delimiter: &'a [u8],
}

impl<'a> MidRecords<'a> {
    fn next_line(&mut self) -> Option<&'a [u8]> {
        let line = self.lines.get(self.next).copied();
        self.next += usize::from(line.is_some());
        line
    }

    fn next_record(&mut self) -> Option<Vec<Vec<u8>>> {
        // gdal's CSVReadParseLine3L joins the next line while a double quoted value is open
        let delimiter = self.delimiter;
        let mut line = self.next_line()?.to_vec();
        if !line.contains(&b'"') {
            return Some(csv_values(&line, delimiter));
        }
        let mut in_string = false;
        let mut at = 0;
        loop {
            while at < line.len() {
                if line[at] == b'"' {
                    // a quote opens a value only at the line start or after a delimiter
                    if !in_string {
                        in_string = at == 0 || line[..at].ends_with(delimiter);
                    } else if line.get(at + 1) == Some(&b'"') {
                        at += 1;
                    } else {
                        in_string = false;
                    }
                }
                at += 1;
            }
            if !in_string {
                return Some(csv_values(&line, delimiter));
            }
            let next = self.next_line()?;
            line.push(b'\n');
            line.extend_from_slice(next);
        }
    }
}

fn csv_values(line: &[u8], delimiter: &[u8]) -> Vec<Vec<u8>> {
    // gdal's CSVSplitLine, keeping empty values and treating a quote inside a value as text
    let mut values = Vec::new();
    let mut at = 0;
    while at < line.len() {
        let mut value = Vec::new();
        let mut in_string = false;
        loop {
            if !in_string && line[at..].starts_with(delimiter) {
                at += delimiter.len();
                break;
            }
            let mut keep = true;
            if line[at] == b'"' {
                if !in_string && !value.is_empty() {
                } else if !in_string || line.get(at + 1) != Some(&b'"') {
                    in_string = !in_string;
                    keep = false;
                } else {
                    at += 1;
                }
            }
            if keep {
                value.push(line[at]);
            }
            at += 1;
            if at >= line.len() {
                break;
            }
        }
        values.push(value);
        if at >= line.len() && line.ends_with(delimiter) {
            values.push(Vec::new());
        }
    }
    values
}

fn record_properties(
    mut values: Vec<Vec<u8>>,
    fields: &[MapInfoField],
    encoding: &TextEncoding,
) -> Result<HashMap<String, Value>, String> {
    // gdal's TABFeature::ReadRecordFromMIDFile reads a blank line as one empty value when there is one field
    if fields.len() == 1 && values.is_empty() {
        values.push(Vec::new());
    }
    if values.len() < fields.len() {
        return Err(format!(
            "a .mid record has {} values for {} fields",
            values.len(),
            fields.len()
        ));
    }
    let mut date_parts = DateParts::default();
    Ok(fields
        .iter()
        .zip(values)
        .map(|(field, value)| {
            let text = || String::from_utf8_lossy(&value).into_owned();
            let json = match field.field_type {
                MapInfoFieldType::Char => Value::String(encoding.decode(&value)),
                MapInfoFieldType::Integer | MapInfoFieldType::SmallInt => {
                    Value::from(ogr_integer(&text()))
                }
                MapInfoFieldType::LargeInt => Value::from(gdal_atoll(&text())),
                MapInfoFieldType::Decimal | MapInfoFieldType::Float => {
                    json_real(gdal_atof(&text()))
                }
                MapInfoFieldType::Logical => Value::Bool(matches!(
                    value.first(),
                    Some(b'T' | b't' | b'Y' | b'y' | b'1')
                )),
                MapInfoFieldType::Date => mid_date_value(DateKind::Date, &value, &mut date_parts),
                MapInfoFieldType::Time => mid_date_value(DateKind::Time, &value, &mut date_parts),
                MapInfoFieldType::DateTime => {
                    mid_date_value(DateKind::DateTime, &value, &mut date_parts)
                }
            };
            (field.name.clone(), json)
        })
        .collect())
}

fn mid_date_value(kind: DateKind, value: &[u8], parts: &mut DateParts) -> Value {
    // gdal's mitab scans only the compact mid forms, keeping the parts sscanf misses from the record's previous date
    let (length, first_part, widths): (usize, usize, &[usize]) = match kind {
        DateKind::Date => (8, 0, &[4, 2, 2]),
        DateKind::Time => (9, 3, &[2, 2, 2, 3]),
        DateKind::DateTime => (17, 0, &[4, 2, 2, 2, 2, 2, 3]),
    };
    if value.len() != length {
        return Value::Null;
    }
    let mut slots = [
        &mut parts.year,
        &mut parts.month,
        &mut parts.day,
        &mut parts.hour,
        &mut parts.minute,
        &mut parts.second,
        &mut parts.millisecond,
    ];
    for (slot, scanned) in slots[first_part..]
        .iter_mut()
        .zip(scanned_integers(value, widths))
    {
        **slot = scanned;
    }
    parts.value(kind)
}

fn scanned_integers(text: &[u8], widths: &[usize]) -> Vec<i32> {
    // c's sscanf %Nd skips white space, then reads a sign and digits up to N bytes, stopping at the first miss
    let mut values = Vec::new();
    let mut at = 0;
    for &width in widths {
        at += text[at..]
            .iter()
            .take_while(|byte| b" \t\n\x0b\x0c\r".contains(byte))
            .count();
        let start = at;
        let mut end = at;
        if matches!(text.get(end), Some(b'+' | b'-')) && width > 1 {
            end += 1;
        }
        let digits_start = end;
        while end - start < width && text.get(end).is_some_and(u8::is_ascii_digit) {
            end += 1;
        }
        if end == digits_start {
            break;
        }
        let digits = std::str::from_utf8(&text[start..end]).expect("a sign and ascii digits");
        values.push(digits.parse().expect("at most four digits fit an i32"));
        at = end;
    }
    values
}

#[derive(Debug, Clone, Copy)]
enum MifObject {
    None,
    Point,
    Polyline,
    Region,
    Arc,
    Text,
    Rectangle,
    Ellipse,
    MultiPoint,
    Collection,
}

// gdal's MIFFile::GetFeatureRef tests these line prefixes in this order
const OBJECT_PREFIXES: [(&str, MifObject); 12] = [
    ("NONE", MifObject::None),
    ("POINT", MifObject::Point),
    ("LINE", MifObject::Polyline),
    ("PLINE", MifObject::Polyline),
    ("REGION", MifObject::Region),
    ("ARC", MifObject::Arc),
    ("TEXT", MifObject::Text),
    ("RECT", MifObject::Rectangle),
    ("ROUNDRECT", MifObject::Rectangle),
    ("ELLIPSE", MifObject::Ellipse),
    ("MULTIPOINT", MifObject::MultiPoint),
    ("COLLECTION", MifObject::Collection),
];

fn read_features(
    lines: &[&[u8]],
    header: &Header,
    mut mid: Option<MidRecords>,
) -> Result<Vec<Feature>, String> {
    let mut features = Vec::new();
    if !header.has_features {
        return Ok(features);
    }
    // gdal's MIFFile::ResetReading rereads the file from its first line starting with DATA, now skipping tabs per the delimiter
    let mut reader = MifLines::new(lines, header.delimiter.first() != Some(&b'\t'));
    reader.skip_past_data_line();
    reader.skip_to_feature();
    while let Some(line) = reader.last {
        let object = OBJECT_PREFIXES
            .iter()
            .find(|(prefix, _)| starts_with_word(line, prefix))
            .map(|(_, object)| *object);
        let Some(object) = object else {
            // gdal's MIFFile::GetFeatureRef ends the layer without an error at a blank line where an object should start
            if line.is_empty() {
                break;
            }
            return Err(format!(
                "unknown object type '{}'",
                String::from_utf8_lossy(line)
            ));
        };
        let properties = match &mut mid {
            Some(records) => record_properties(
                records
                    .next_record()
                    .ok_or("the .mid file ends before the .mif objects")?,
                &header.fields,
                header.encoding,
            )?,
            None => header
                .fields
                .iter()
                .map(|field| (field.name.clone(), Value::Null))
                .collect(),
        };
        let geometry = read_object(object, line, &mut reader, &header.transform)?;
        features.push(Feature {
            // gdal's MIFFile counts fids from 1
            id: Some((features.len() as u64 + 1).into()),
            geometry,
            properties,
        });
    }
    Ok(features)
}

fn read_object(
    object: MifObject,
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<Option<FeatureGeometry>, String> {
    match object {
        MifObject::None => {
            reader.skip_to_feature();
            Ok(None)
        }
        MifObject::Point => read_point(line, reader, transform).map(Some),
        MifObject::Polyline => read_polyline(line, reader, transform),
        MifObject::Region => read_region(line, reader, transform),
        MifObject::Arc => read_arc(line, reader, transform).map(Some),
        MifObject::Text => read_text(line, reader, transform),
        MifObject::Rectangle => read_rectangle(line, reader, transform).map(Some),
        MifObject::Ellipse => read_ellipse(line, reader, transform).map(Some),
        MifObject::MultiPoint => read_multipoint(line, reader, transform).map(Some),
        MifObject::Collection => read_collection(line, reader, transform).map(Some),
    }
}

fn invalid_line(object: &str, line: &[u8]) -> String {
    format!("invalid {object} line '{}'", String::from_utf8_lossy(line))
}

fn read_point(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<FeatureGeometry, String> {
    let [_, x, y]: [Vec<u8>; 3] = tokens(line, b" \t")
        .try_into()
        .map_err(|_| invalid_line("point", line))?;
    let point = transform.coord(&x, &y);
    let symbol_line = reader.read();
    let symbol = line_tokens(symbol_line, b" ,()\t");
    // gdal's MIFFile::GetFeatureRef picks the point kind from the count of Symbol values
    if symbol
        .first()
        .is_some_and(|word| starts_with_word(word, "SYMBOL"))
        && !matches!(symbol.len(), 4 | 5 | 7)
    {
        return Err(invalid_line("symbol", symbol_line.unwrap_or_default()));
    }
    reader.skip_to_feature_from_last();
    Ok(FeatureGeometry::Point(Point(point)))
}

fn read_pline_vertices(
    reader: &mut MifLines,
    transform: &Transform,
    count: i32,
) -> Result<Vec<Coord>, String> {
    if count < 0 {
        return Err(format!("invalid number of vertices ({count}) in a PLINE"));
    }
    (0..count)
        .map(|_| {
            let vertex = reader.read();
            match line_tokens(vertex, b" \t").as_slice() {
                [x, y] => Ok(transform.coord(x, y)),
                _ => Err(invalid_line("PLINE vertex", vertex.unwrap_or_default())),
            }
        })
        .collect()
}

fn counted_line(reader: &mut MifLines, object: &str) -> Result<i32, String> {
    reader
        .read()
        .map(atoi)
        .ok_or_else(|| format!("the file ends inside a {object}"))
}

fn read_polyline(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<Option<FeatureGeometry>, String> {
    let words = tokens(line, b" \t");
    let first = words
        .first()
        .ok_or_else(|| invalid_line("polyline", line))?;
    let geometry = if starts_with_word(first, "LINE") {
        let [_, x1, y1, x2, y2]: [Vec<u8>; 5] =
            words.try_into().map_err(|_| invalid_line("LINE", line))?;
        let points = vec![transform.coord(&x1, &y1), transform.coord(&x2, &y2)];
        Some(FeatureGeometry::LineString(LineString::new(points)))
    } else if starts_with_word(first, "PLINE") {
        let multiple = |word: &[u8]| starts_with_word(word, "MULTIPLE");
        let (section_count, first_count) = match words.as_slice() {
            [_] => (None, counted_line(reader, "PLINE")?),
            [_, count] => (None, atoi(count)),
            [_, word, sections] if multiple(word) => {
                (Some(atoi(sections)), counted_line(reader, "PLINE")?)
            }
            [_, word, sections, count] if multiple(word) => (Some(atoi(sections)), atoi(count)),
            _ => return Err(invalid_line("PLINE", line)),
        };
        match section_count {
            None => Some(FeatureGeometry::LineString(LineString::new(
                read_pline_vertices(reader, transform, first_count)?,
            ))),
            Some(sections) => {
                let mut parts = Vec::new();
                let mut count = first_count;
                for section in 0..sections {
                    if section != 0 {
                        count = counted_line(reader, "PLINE")?;
                    }
                    parts.push(LineString::new(read_pline_vertices(
                        reader, transform, count,
                    )?));
                }
                Some(FeatureGeometry::MultiLineString(MultiLineString::new(
                    parts,
                )))
            }
        }
    } else {
        None
    };
    reader.skip_to_feature();
    Ok(geometry)
}

fn read_region(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<Option<FeatureGeometry>, String> {
    let section_count = match tokens(line, b" \t").as_slice() {
        [_, count] => atoi(count),
        _ => 0,
    };
    if !(0..=i32::MAX / 8).contains(&section_count) {
        return Err(format!(
            "invalid number of REGION sections: {section_count}"
        ));
    }
    let mut rings = Vec::new();
    for _ in 0..section_count {
        let vertex_count = reader.read().map_or(0, atoi);
        if vertex_count < 2 {
            return Err(format!(
                "invalid number of points ({vertex_count}) in a REGION section"
            ));
        }
        let mut ring = (0..vertex_count)
            .map(|_| {
                let vertex = reader.read();
                match line_tokens(vertex, b" ,\t").as_slice() {
                    [x, y, ..] => Ok(transform.coord(x, y)),
                    _ => Err(invalid_line("REGION vertex", vertex.unwrap_or_default())),
                }
            })
            .collect::<Result<Vec<Coord>, String>>()?;
        close_ring(&mut ring);
        rings.push(ring);
    }
    reader.skip_to_feature();
    // gdal's TABRegion::ReadGeometryFromMIFFile nests the sections with organizePolygons METHOD=DEFAULT
    Ok(polygons_geometry(polygons_from_rings(rings)))
}

fn read_rectangle(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<FeatureGeometry, String> {
    let words = tokens(line, b" \t");
    if words.len() < 5 {
        return Err(invalid_line("RECT", line));
    }
    let bounds = ordered_bounds(
        transform.coord(&words[1], &words[2]),
        transform.coord(&words[3], &words[4]),
    );
    let corner_radius = match (starts_with_word(&words[0], "ROUNDRECT"), words.get(5)) {
        (false, _) => 0.0,
        (true, Some(diameter)) if words.len() == 6 => atof(diameter) / 2.0,
        (true, _) => match line_tokens(reader.read(), b" \t").as_slice() {
            [diameter] => atof(diameter) / 2.0,
            _ => 0.0,
        },
    };
    reader.skip_to_feature();
    Ok(FeatureGeometry::Polygon(rectangle_polygon(
        &bounds,
        corner_radius,
        corner_radius,
    )))
}

fn read_ellipse(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<FeatureGeometry, String> {
    let [_, x1, y1, x2, y2]: [Vec<u8>; 5] = tokens(line, b" \t")
        .try_into()
        .map_err(|_| invalid_line("ELLIPSE", line))?;
    let polygon = ellipse_polygon(transform.coord(&x1, &y1), transform.coord(&x2, &y2));
    reader.skip_to_feature();
    Ok(FeatureGeometry::Polygon(polygon))
}

fn read_arc(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<FeatureGeometry, String> {
    let words = tokens(line, b" \t");
    let (start, end) = match words.as_slice() {
        [_, _, _, _, _] => {
            let angle_line = reader.read();
            match line_tokens(angle_line, b" \t").as_slice() {
                [start, end] => (atof(start), atof(end)),
                _ => return Err(invalid_line("ARC angle", angle_line.unwrap_or_default())),
            }
        }
        [_, _, _, _, _, start, end] => (atof(start), atof(end)),
        _ => return Err(invalid_line("ARC", line)),
    };
    // gdal's TABArc::ReadGeometryFromMIFFile mirrors the angles when the Transform flips the x axis
    let (start, end) = match transform.x_multiplier <= 0.0 {
        true => (360.0 - start, 360.0 - end),
        false => (start, end),
    };
    let arc = arc_line(
        transform.coord(&words[1], &words[2]),
        transform.coord(&words[3], &words[4]),
        start,
        end,
    )?;
    reader.skip_to_feature();
    Ok(FeatureGeometry::LineString(arc))
}

fn read_multipoint(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<FeatureGeometry, String> {
    let [_, count]: [Vec<u8>; 2] = tokens(line, b" \t")
        .try_into()
        .map_err(|_| invalid_line("MULTIPOINT", line))?;
    let points = (0..atoi(&count))
        .map(|_| {
            let vertex = reader.read();
            match line_tokens(vertex, b" \t").as_slice() {
                // gdal 3.13's TABMultiPoint::ReadGeometryFromMIFFile applies the x Transform to y, geoplumb applies the y Transform
                [x, y] => Ok(Point(transform.coord(x, y))),
                _ => Err(invalid_line(
                    "MULTIPOINT vertex",
                    vertex.unwrap_or_default(),
                )),
            }
        })
        .collect::<Result<Vec<Point>, String>>()?;
    reader.skip_to_feature();
    Ok(FeatureGeometry::MultiPoint(MultiPoint::new(points)))
}

fn read_text(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<Option<FeatureGeometry>, String> {
    let words = tokens(line, b" \t");
    let (text, box_words) = match words.as_slice() {
        [_] => {
            let next_line = reader.read();
            let next = line_tokens(next_line, b" \t");
            match next.len() {
                4 => (Vec::new(), Some(next)),
                0 => (Vec::new(), None),
                1 => (next[0].clone(), None),
                _ => return Err(invalid_line("TEXT", next_line.unwrap_or_default())),
            }
        }
        [_, text] => (text.clone(), None),
        _ => return Err(invalid_line("TEXT", line)),
    };
    let box_words = box_words.unwrap_or_else(|| line_tokens(reader.read(), b" \t"));
    let [x1, y1, x2, y2]: [Vec<u8>; 4] = box_words
        .try_into()
        .map_err(|_| "a TEXT box line needs four values".to_string())?;
    let first = transform.coord(&x1, &y1);
    let second = transform.coord(&x2, &y2);
    let height = (second.y - first.y).abs();
    let bounds = ordered_bounds(first, second);
    let mut angle = 0.0;
    while let Some(style) = reader.read() {
        if is_feature_start(style) {
            break;
        }
        if let [word, value] = tokens(style, b"() ,").as_slice()
            && starts_with_word(word, "Angle")
        {
            // gdal's TABText::SetTextAngle keeps the angle in [0, 360)
            angle = atof(value) % 360.0;
            if angle < 0.0 {
                angle += 360.0;
            }
        }
    }
    // gdal's MIFFile::GetFeatureRef turns a text with an empty string into a feature with no geometry
    if text.is_empty() {
        return Ok(None);
    }
    Ok(Some(FeatureGeometry::Point(Point(text_point(
        &bounds, height, angle,
    )))))
}

fn read_collection(
    line: &[u8],
    reader: &mut MifLines,
    transform: &Transform,
) -> Result<FeatureGeometry, String> {
    let [_, count]: [Vec<u8>; 2] = tokens(line, b" \t")
        .try_into()
        .map_err(|_| invalid_line("COLLECTION", line))?;
    let mut region = None;
    let mut polyline = None;
    let mut multipoint = None;
    let mut part_line = reader.read();
    // gdal's TABCollection::ReadGeometryFromMIFFile counts a blank line as a part
    for _ in 0..atoi(&count) {
        let current = part_line.ok_or("the file ends inside a COLLECTION")?;
        let skipped = current
            .iter()
            .take_while(|byte| matches!(byte, b' ' | b'\t'))
            .count();
        let trimmed = &current[skipped..];
        if trimmed.is_empty() {
            part_line = reader.read();
            continue;
        }
        if starts_with_word(trimmed, "REGION") {
            region = read_region(current, reader, transform)?;
        } else if starts_with_word(trimmed, "LINE") || starts_with_word(trimmed, "PLINE") {
            polyline = read_polyline(current, reader, transform)?;
        } else if starts_with_word(trimmed, "MULTIPOINT") {
            multipoint = Some(read_multipoint(current, reader, transform)?);
        } else {
            return Err(format!(
                "a COLLECTION part is none of REGION, PLINE or MULTIPOINT: '{}'",
                String::from_utf8_lossy(current)
            ));
        }
        part_line = reader.last;
    }
    let members = [region, polyline, multipoint]
        .into_iter()
        .flatten()
        .collect();
    Ok(FeatureGeometry::GeometryCollection(members))
}

fn data_extent(lines: &[&[u8]], header: &Header) -> Option<Bbox> {
    // gdal's MIFFile::PreParseFile takes the extent from the coordinates it finds on object lines, which ogrinfo reports
    let mut reader = MifLines::new(lines, header.delimiter.first() != Some(&b'\t'));
    reader.skip_past_data_line();
    let mut extent: Option<Bbox> = None;
    let mut include = |point: Coord| match &mut extent {
        None => extent = Some(Bbox::new(point.x, point.y, point.x, point.y)),
        Some(bounds) => {
            if point.x < bounds.min_x {
                bounds.min_x = point.x;
            }
            if point.x > bounds.max_x {
                bounds.max_x = point.x;
            }
            if point.y < bounds.min_y {
                bounds.min_y = point.y;
            }
            if point.y > bounds.max_y {
                bounds.max_y = point.y;
            }
        }
    };
    let transform = &header.transform;
    let numeric = |word: &[u8]| b"-.0123456789".contains(&word[0]);
    let mut in_vertices = false;
    let mut in_text = false;
    while let Some(line) = reader.read() {
        if is_feature_start(line) {
            in_vertices = false;
            in_text = false;
        }
        let words = tokens(line, b" \t");
        let two_corners = ["LINE", "RECT", "ROUNDRECT", "ARC", "ELLIPSE"]
            .iter()
            .any(|word| starts_with_word(line, word));
        if starts_with_word(line, "POINT") {
            if let [_, x, y] = words.as_slice() {
                include(transform.coord(x, y));
            }
        } else if two_corners {
            if let [_, x1, y1, x2, y2] = words.as_slice() {
                include(transform.coord(x1, y1));
                include(transform.coord(x2, y2));
            }
        } else if starts_with_word(line, "REGION") || starts_with_word(line, "PLINE") {
            in_vertices = true;
        } else if starts_with_word(line, "TEXT") {
            in_text = true;
        } else if in_vertices {
            if let [x, y] = words.as_slice()
                && numeric(x)
            {
                include(transform.coord(x, y));
            }
        } else if in_text
            && let [x1, y1, x2, y2] = words.as_slice()
            && numeric(x1)
        {
            include(transform.coord(x1, y1));
            include(transform.coord(x2, y2));
        }
    }
    extent
}
