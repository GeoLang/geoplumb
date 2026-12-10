use std::collections::HashMap;

use serde_json::Value;
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
    clip_linestring_rect, intersection,
};

use super::vector::OgrFieldType;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OgrGeometryType {
    Unknown,
    Point,
    MultiPoint,
    LineString,
    MultiLineString,
    Polygon,
    MultiPolygon,
}

impl OgrGeometryType {
    pub fn ogr_name(self) -> &'static str {
        match self {
            // ogrinfo -json names the unknown geometry type Geometry
            OgrGeometryType::Unknown => "Geometry",
            OgrGeometryType::Point => "Point",
            OgrGeometryType::MultiPoint => "MultiPoint",
            OgrGeometryType::LineString => "LineString",
            OgrGeometryType::MultiLineString => "MultiLineString",
            OgrGeometryType::Polygon => "Polygon",
            OgrGeometryType::MultiPolygon => "MultiPolygon",
        }
    }

    pub(crate) fn collection(self) -> OgrGeometryType {
        match self {
            OgrGeometryType::Point | OgrGeometryType::MultiPoint => OgrGeometryType::MultiPoint,
            OgrGeometryType::LineString | OgrGeometryType::MultiLineString => {
                OgrGeometryType::MultiLineString
            }
            OgrGeometryType::Polygon | OgrGeometryType::MultiPolygon => {
                OgrGeometryType::MultiPolygon
            }
            OgrGeometryType::Unknown => OgrGeometryType::Unknown,
        }
    }

    pub(crate) fn tilestats(geometry: &str) -> OgrGeometryType {
        match geometry {
            "Point" => OgrGeometryType::MultiPoint,
            "LineString" => OgrGeometryType::MultiLineString,
            "Polygon" => OgrGeometryType::MultiPolygon,
            _ => OgrGeometryType::Unknown,
        }
    }
}

#[derive(Debug, Clone)]
enum TileValue {
    String(String),
    Float32(f64),
    Float64(f64),
    Integer(i64),
    Boolean(bool),
}

impl TileValue {
    fn field_type(&self) -> OgrFieldType {
        match self {
            TileValue::String(_) => OgrFieldType::String,
            TileValue::Float32(_) => OgrFieldType::Float32,
            TileValue::Float64(_) => OgrFieldType::Real,
            TileValue::Integer(value) if i32::try_from(*value).is_ok() => OgrFieldType::Integer,
            TileValue::Integer(_) => OgrFieldType::Integer64,
            TileValue::Boolean(_) => OgrFieldType::Boolean,
        }
    }
}

pub(crate) struct TileLayer {
    pub name: String,
    extent: u32,
    keys: Vec<String>,
    values: Vec<TileValue>,
    pub features: Vec<TileFeature>,
}

pub(crate) struct TileFeature {
    id: Option<u64>,
    geometry_type: u64,
    tags: Vec<u32>,
    commands: Vec<u32>,
}

const WIRE_VARINT: u64 = 0;
const WIRE_FIXED64: u64 = 1;
const WIRE_BYTES: u64 = 2;
const WIRE_FIXED32: u64 = 5;

struct ProtobufReader<'a> {
    data: &'a [u8],
    position: usize,
}

impl<'a> ProtobufReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        ProtobufReader { data, position: 0 }
    }

    fn at_end(&self) -> bool {
        self.position >= self.data.len()
    }

    fn varint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self
                .data
                .get(self.position)
                .ok_or("the tile ends inside a varint")?;
            self.position += 1;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err("a varint is longer than 10 bytes".into())
    }

    fn bytes(&mut self) -> Result<&'a [u8], String> {
        let length = usize::try_from(self.varint()?).map_err(|e| e.to_string())?;
        let end = self
            .position
            .checked_add(length)
            .filter(|end| *end <= self.data.len())
            .ok_or("a field is longer than the tile")?;
        let bytes = &self.data[self.position..end];
        self.position = end;
        Ok(bytes)
    }

    fn fixed<const N: usize>(&mut self) -> Result<[u8; N], String> {
        let end = self.position + N;
        let bytes = self
            .data
            .get(self.position..end)
            .ok_or("the tile ends inside a fixed-width field")?;
        self.position = end;
        Ok(bytes.try_into().expect("the slice has N bytes"))
    }

    fn text(&mut self) -> Result<String, String> {
        String::from_utf8(self.bytes()?.to_vec()).map_err(|e| e.to_string())
    }

    fn packed(&mut self) -> Result<Vec<u32>, String> {
        let mut packed = ProtobufReader::new(self.bytes()?);
        let mut values = Vec::new();
        while !packed.at_end() {
            // gdal reads geometry commands and tags as 32 bit varints, keeping the low bits
            values.push(packed.varint()? as u32);
        }
        Ok(values)
    }

    fn skip(&mut self, wire_type: u64) -> Result<(), String> {
        match wire_type {
            WIRE_VARINT => self.varint().map(drop),
            WIRE_FIXED64 => self.fixed::<8>().map(drop),
            WIRE_BYTES => self.bytes().map(drop),
            WIRE_FIXED32 => self.fixed::<4>().map(drop),
            other => Err(format!("unknown protobuf wire type {other}")),
        }
    }
}

pub(crate) fn decode_tile(data: &[u8]) -> Result<Vec<TileLayer>, String> {
    let mut reader = ProtobufReader::new(data);
    let mut layers = Vec::new();
    while !reader.at_end() {
        let key = reader.varint()?;
        // gdal's MVT driver stops at zero padding after the layers
        if key == 0 && !layers.is_empty() {
            break;
        }
        match key {
            0x1a => layers.push(decode_layer(reader.bytes()?)?),
            _ => reader.skip(key & 7)?,
        }
    }
    Ok(layers)
}

fn decode_layer(data: &[u8]) -> Result<TileLayer, String> {
    let mut reader = ProtobufReader::new(data);
    let mut layer = TileLayer {
        name: String::new(),
        extent: 4096,
        keys: Vec::new(),
        values: Vec::new(),
        features: Vec::new(),
    };
    while !reader.at_end() {
        let key = reader.varint()?;
        match key {
            0x0a => layer.name = reader.text()?,
            0x12 => layer.features.push(decode_feature(reader.bytes()?)?),
            0x1a => layer.keys.push(reader.text()?),
            0x22 => {
                if let Some(value) = decode_value(reader.bytes()?)? {
                    layer.values.push(value);
                }
            }
            // gdal's MVT driver raises a zero extent to 1
            0x28 => layer.extent = (reader.varint()? as u32).max(1),
            _ => reader.skip(key & 7)?,
        }
    }
    Ok(layer)
}

fn decode_value(data: &[u8]) -> Result<Option<TileValue>, String> {
    // gdal's MVT driver reads the first field of a value and skips a value of another type
    let mut reader = ProtobufReader::new(data);
    Ok(Some(match reader.varint()? {
        0x0a => TileValue::String(reader.text()?),
        0x15 => TileValue::Float32(f64::from(f32::from_le_bytes(reader.fixed()?))),
        0x19 => TileValue::Float64(f64::from_le_bytes(reader.fixed()?)),
        0x20 | 0x28 => TileValue::Integer(reader.varint()? as i64),
        0x30 => {
            let zigzag = reader.varint()?;
            TileValue::Integer((zigzag >> 1) as i64 ^ -((zigzag & 1) as i64))
        }
        0x38 => TileValue::Boolean(reader.varint()? as u32 != 0),
        _ => return Ok(None),
    }))
}

fn decode_feature(data: &[u8]) -> Result<TileFeature, String> {
    let mut reader = ProtobufReader::new(data);
    let mut feature = TileFeature {
        id: None,
        geometry_type: 0,
        tags: Vec::new(),
        commands: Vec::new(),
    };
    while !reader.at_end() {
        let key = reader.varint()?;
        match key {
            0x08 => feature.id = Some(reader.varint()?),
            0x12 => feature.tags = reader.packed()?,
            0x18 => feature.geometry_type = reader.varint()?,
            0x22 => feature.commands = reader.packed()?,
            _ => reader.skip(key & 7)?,
        }
    }
    Ok(feature)
}

const GEOMETRY_POINT: u64 = 1;
const GEOMETRY_LINESTRING: u64 = 2;
const GEOMETRY_POLYGON: u64 = 3;
const COMMAND_MOVE_TO: u32 = 1;

impl TileLayer {
    fn tag_pairs<'a>(
        &'a self,
        feature: &'a TileFeature,
    ) -> impl Iterator<Item = (&'a str, &'a TileValue)> {
        feature.tags.as_chunks::<2>().0.iter().filter_map(|pair| {
            Some((
                self.keys.get(pair[0] as usize)?.as_str(),
                self.values.get(pair[1] as usize)?,
            ))
        })
    }

    pub(crate) fn scanned_fields(&self) -> Vec<(String, OgrFieldType)> {
        let mut fields: Vec<(String, OgrFieldType)> = Vec::new();
        for feature in &self.features {
            for (key, value) in self.tag_pairs(feature) {
                let kind = value.field_type();
                match fields.iter_mut().find(|(name, _)| name == key) {
                    // OgrFieldType's order is how gdal's MVT MergeFieldDefn widens a field
                    Some((_, seen)) => *seen = (*seen).max(kind),
                    None => fields.push((key.to_string(), kind)),
                }
            }
        }
        fields
    }

    pub(crate) fn scanned_geometry_type(&self) -> OgrGeometryType {
        let mut layer_type: Option<OgrGeometryType> = None;
        for feature in &self.features {
            let commands = &feature.commands;
            let several_parts = |closes_path: bool| {
                let lineto_count = commands.get(3).map_or(0, |command| command >> 3) as usize;
                commands.len() > 4 + 2 * lineto_count + usize::from(closes_path)
            };
            let feature_type = match feature.geometry_type {
                _ if commands.is_empty() => continue,
                GEOMETRY_POINT if commands[0] & 7 == COMMAND_MOVE_TO && commands[0] >> 3 > 1 => {
                    OgrGeometryType::MultiPoint
                }
                GEOMETRY_POINT => OgrGeometryType::Point,
                GEOMETRY_LINESTRING if several_parts(false) => OgrGeometryType::MultiLineString,
                GEOMETRY_LINESTRING => OgrGeometryType::LineString,
                GEOMETRY_POLYGON if several_parts(true) => OgrGeometryType::MultiPolygon,
                GEOMETRY_POLYGON => OgrGeometryType::Polygon,
                _ => continue,
            };
            layer_type = Some(match layer_type {
                None => feature_type,
                Some(seen) if seen == feature_type.collection() => seen,
                Some(seen) if feature_type == seen.collection() => feature_type,
                Some(seen) if seen != feature_type => OgrGeometryType::Unknown,
                Some(seen) => seen,
            });
        }
        layer_type.unwrap_or(OgrGeometryType::Unknown)
    }
}

pub(crate) struct TilePlacement {
    pub top_x: f64,
    pub top_y: f64,
    pub tile_size: f64,
}

pub(crate) struct DecodedFeature {
    pub geometry: Option<FeatureGeometry>,
    pub properties: HashMap<String, Value>,
}

enum TileShape {
    Points(Vec<Coord>),
    Lines(Vec<Vec<Coord>>),
    Polygons(Vec<Polygon>),
}

fn zigzag(value: u32) -> i32 {
    (value >> 1) as i32 ^ -((value & 1) as i32)
}

struct CommandReader<'a> {
    commands: &'a [u32],
    index: usize,
    cursor: (i32, i32),
}

impl CommandReader<'_> {
    fn word(&mut self) -> Option<u32> {
        let word = *self.commands.get(self.index)?;
        self.index += 1;
        Some(word)
    }

    fn coords(&mut self, count: u32) -> Option<Vec<Coord>> {
        let mut coords = Vec::new();
        for _ in 0..count {
            let dx = zigzag(self.word()?);
            let dy = zigzag(self.word()?);
            // gdal's MVT driver lets corrupt deltas wrap around
            self.cursor = (
                self.cursor.0.wrapping_add(dx),
                self.cursor.1.wrapping_add(dy),
            );
            coords.push(Coord::new(
                f64::from(self.cursor.0),
                f64::from(self.cursor.1),
            ));
        }
        Some(coords)
    }
}

fn parse_shape(geometry_type: u64, commands: &[u32]) -> Option<TileShape> {
    let mut reader = CommandReader {
        commands,
        index: 0,
        cursor: (0, 0),
    };
    match geometry_type {
        GEOMETRY_POINT => {
            let command = reader.word()?;
            if command & 7 != COMMAND_MOVE_TO {
                return None;
            }
            let points = reader.coords(command >> 3)?;
            (!points.is_empty()).then_some(TileShape::Points(points))
        }
        GEOMETRY_LINESTRING | GEOMETRY_POLYGON => {
            let closes_path = geometry_type == GEOMETRY_POLYGON;
            let mut parts = Vec::new();
            // gdal's MVT driver takes each part as one MoveTo, one LineTo and for a polygon a ClosePath
            while reader.index < commands.len() {
                reader.word()?;
                let mut part = reader.coords(1)?;
                let lineto = reader.word()?;
                part.extend(reader.coords(lineto >> 3)?);
                if closes_path {
                    reader.index += 1;
                    if part.first() != part.last() {
                        part.push(part[0]);
                    }
                }
                parts.push(part);
            }
            match closes_path {
                false => (!parts.is_empty()).then_some(TileShape::Lines(parts)),
                true => (!parts.is_empty()).then(|| TileShape::Polygons(assemble_polygons(parts))),
            }
        }
        _ => None,
    }
}

fn mapserver_point(geometry_type: u64, commands: &[u32]) -> Option<Coord> {
    // gdal's MVT driver reads the point some mapserver versions write with a count of 2 and one coordinate pair
    match (geometry_type, commands) {
        (GEOMETRY_POINT, [command, x, y])
            if command & 7 == COMMAND_MOVE_TO && command >> 3 == 2 =>
        {
            Some(Coord::new(f64::from(zigzag(*x)), f64::from(zigzag(*y))))
        }
        _ => None,
    }
}

fn assemble_polygons(rings: Vec<Vec<Coord>>) -> Vec<Polygon> {
    // gdal's isClockwise works in y-up map units, where a positive area in y-down tile units reads clockwise
    let clockwise = |ring: &[Coord]| ring.len() < 3 || topoi_core::signed_ring_area(ring) > 0.0;
    let mut polygons: Vec<(Ring, Vec<Ring>)> = Vec::new();
    let mut exterior_clockwise = false;
    for ring in rings {
        let ring_clockwise = clockwise(&ring);
        match polygons.last_mut() {
            Some((_, holes)) if ring_clockwise != exterior_clockwise => holes.push(Ring::new(ring)),
            _ => {
                if polygons.is_empty() {
                    exterior_clockwise = ring_clockwise;
                }
                polygons.push((Ring::new(ring), Vec::new()));
            }
        }
    }
    polygons
        .into_iter()
        .map(|(exterior, holes)| Polygon::new(exterior, holes))
        .collect()
}

fn clip_shape(shape: TileShape, extent: f64) -> Option<TileShape> {
    let coords: Vec<Coord> = match &shape {
        TileShape::Points(points) => points.clone(),
        TileShape::Lines(lines) => lines.concat(),
        TileShape::Polygons(polygons) => polygons
            .iter()
            .flat_map(|polygon| polygon.exterior().coords().iter().copied())
            .collect(),
    };
    let (min_x, max_x) = coords
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), c| {
            (lo.min(c.x), hi.max(c.x))
        });
    let (min_y, max_y) = coords
        .iter()
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(lo, hi), c| {
            (lo.min(c.y), hi.max(c.y))
        });
    if min_x >= 0.0 && min_y >= 0.0 && max_x <= extent && max_y <= extent {
        return Some(shape);
    }
    // gdal's MVT driver drops a feature whose envelope only touches the tile
    if !(min_x < extent && min_y < extent && max_x > 0.0 && max_y > 0.0) {
        return None;
    }
    let clipped = match shape {
        TileShape::Points(points) => TileShape::Points(
            points
                .into_iter()
                .filter(|c| (0.0..=extent).contains(&c.x) && (0.0..=extent).contains(&c.y))
                .collect(),
        ),
        TileShape::Lines(lines) => TileShape::Lines(
            lines
                .iter()
                .flat_map(|line| clip_linestring_rect(line, 0.0, 0.0, extent, extent))
                .collect(),
        ),
        TileShape::Polygons(polygons) => {
            let tile = Polygon::from_coords(&[
                Coord::new(0.0, 0.0),
                Coord::new(extent, 0.0),
                Coord::new(extent, extent),
                Coord::new(0.0, extent),
            ]);
            TileShape::Polygons(intersection(&polygons, &tile).polygons().to_vec())
        }
    };
    let empty = match &clipped {
        TileShape::Points(parts) => parts.is_empty(),
        TileShape::Lines(parts) => parts.is_empty(),
        TileShape::Polygons(parts) => parts.is_empty(),
    };
    (!empty).then_some(clipped)
}

fn place_geometry(
    shape: TileShape,
    layer_type: OgrGeometryType,
    placement: &TilePlacement,
    extent: f64,
) -> FeatureGeometry {
    // gdal's MVT GetXY multiplies by the tile size before dividing by the extent
    let place = |c: &Coord| {
        Coord::new(
            placement.top_x + c.x * placement.tile_size / extent,
            placement.top_y - c.y * placement.tile_size / extent,
        )
    };
    let place_ring = |ring: &Ring| Ring::new(ring.coords().iter().map(place).collect());
    match shape {
        TileShape::Points(points) => {
            let multi = layer_type == OgrGeometryType::MultiPoint;
            let mut points: Vec<Point> = points.iter().map(|c| Point(place(c))).collect();
            match (points.len(), multi) {
                (1, false) => FeatureGeometry::Point(points.remove(0)),
                _ => FeatureGeometry::MultiPoint(MultiPoint::new(points)),
            }
        }
        TileShape::Lines(lines) => {
            let multi = layer_type == OgrGeometryType::MultiLineString;
            let mut lines: Vec<LineString> = lines
                .iter()
                .map(|line| LineString::new(line.iter().map(place).collect()))
                .collect();
            match (lines.len(), multi) {
                (1, false) => FeatureGeometry::LineString(lines.remove(0)),
                _ => FeatureGeometry::MultiLineString(MultiLineString::new(lines)),
            }
        }
        TileShape::Polygons(polygons) => {
            let multi = layer_type == OgrGeometryType::MultiPolygon;
            let mut polygons: Vec<Polygon> = polygons
                .iter()
                .map(|polygon| {
                    Polygon::new(
                        place_ring(polygon.exterior()),
                        polygon.interiors().iter().map(place_ring).collect(),
                    )
                })
                .collect();
            match (polygons.len(), multi) {
                (1, false) => FeatureGeometry::Polygon(polygons.remove(0)),
                _ => FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons)),
            }
        }
    }
}

impl TileLayer {
    pub(crate) fn feature(
        &self,
        feature: &TileFeature,
        layer_type: OgrGeometryType,
        fields: &[(String, OgrFieldType)],
        placement: &TilePlacement,
    ) -> Option<DecodedFeature> {
        let extent = f64::from(self.extent);
        let geometry = match mapserver_point(feature.geometry_type, &feature.commands) {
            Some(point) => Some(place_geometry(
                clip_shape(TileShape::Points(vec![point]), extent)?,
                OgrGeometryType::Point,
                placement,
                extent,
            )),
            None => match parse_shape(feature.geometry_type, &feature.commands) {
                // gdal's MVT driver drops a feature that clipping leaves empty
                Some(shape) => Some(place_geometry(
                    clip_shape(shape, extent)?,
                    layer_type,
                    placement,
                    extent,
                )),
                None => None,
            },
        };
        let mut properties: HashMap<String, Value> = fields
            .iter()
            .map(|(name, _)| (name.clone(), Value::Null))
            .collect();
        if let Some(id) = feature.id {
            properties.insert(MVT_ID.to_string(), Value::from(id as i64));
        }
        for (key, value) in self.tag_pairs(feature) {
            if let Some((name, kind)) = fields.iter().find(|(name, _)| name == key) {
                properties.insert(name.clone(), field_value(*kind, value));
            }
        }
        Some(DecodedFeature {
            geometry,
            properties,
        })
    }

    pub(crate) fn has_tags(&self, feature: &TileFeature) -> bool {
        !feature.tags.is_empty()
    }
}

pub(crate) const MVT_ID: &str = "mvt_id";

fn field_value(kind: OgrFieldType, value: &TileValue) -> Value {
    let integer = |value: &TileValue| -> i64 {
        match value {
            TileValue::Integer(integer) => *integer,
            // c++ casts truncate toward zero and saturate here, nan reads as the minimum
            TileValue::Float32(real) | TileValue::Float64(real) => match real.is_nan() {
                true => i64::MIN,
                false => *real as i64,
            },
            TileValue::Boolean(flag) => i64::from(*flag),
            TileValue::String(text) => leading_integer(text),
        }
    };
    let clamp_32 = |value: i64| value.clamp(i64::from(i32::MIN), i64::from(i32::MAX));
    match kind {
        OgrFieldType::String => Value::String(match value {
            TileValue::String(text) => text.clone(),
            TileValue::Integer(integer) => integer.to_string(),
            TileValue::Float32(real) | TileValue::Float64(real) => printf_g16(*real),
            TileValue::Boolean(flag) => i32::from(*flag).to_string(),
        }),
        OgrFieldType::Integer => Value::from(clamp_32(integer(value))),
        OgrFieldType::Integer64 => Value::from(integer(value)),
        OgrFieldType::Boolean => Value::Bool(match value {
            TileValue::String(text) => boolean_text(text),
            other => clamp_32(integer(other)) != 0,
        }),
        OgrFieldType::Real | OgrFieldType::Float32 => Value::from(match value {
            TileValue::Float32(real) | TileValue::Float64(real) => *real,
            TileValue::Integer(integer) => *integer as f64,
            TileValue::Boolean(flag) => f64::from(u8::from(*flag)),
            TileValue::String(text) => leading_real(text),
        }),
    }
}

fn number_prefix(text: &str, with_fraction: bool) -> &str {
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let digits_from = |mut at: usize| {
        while at < bytes.len() && bytes[at].is_ascii_digit() {
            at += 1;
        }
        at
    };
    let mut end = digits_from(usize::from(matches!(bytes.first(), Some(b'+' | b'-'))));
    if with_fraction {
        if bytes.get(end) == Some(&b'.') {
            end = digits_from(end + 1);
        }
        if matches!(bytes.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
            let exponent_end = digits_from(end + 1 + sign);
            if exponent_end > end + 1 + sign {
                end = exponent_end;
            }
        }
    }
    &text[..end]
}

pub(crate) fn leading_integer(text: &str) -> i64 {
    // gdal parses text into an integer field with strtoll, which saturates
    let prefix = number_prefix(text, false);
    match prefix.parse::<i64>() {
        Ok(value) => value,
        Err(_) if prefix.trim_start_matches(['+', '-']).is_empty() => 0,
        Err(_) if prefix.starts_with('-') => i64::MIN,
        Err(_) => i64::MAX,
    }
}

fn leading_real(text: &str) -> f64 {
    number_prefix(text, true).parse().unwrap_or(0.0)
}

fn boolean_text(text: &str) -> bool {
    match text.to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => true,
        "0" | "false" | "off" | "no" => false,
        // gdal reads other text as false, and other numbers as true
        other => other.trim().parse::<f64>().is_ok(),
    }
}

fn printf_g16(value: f64) -> String {
    // gdal's SetField writes a real into a string field with printf %.16g
    if value == 0.0 || !value.is_finite() {
        return match value {
            v if v.is_nan() => "nan".into(),
            v if v == f64::INFINITY => "inf".into(),
            v if v == f64::NEG_INFINITY => "-inf".into(),
            v if v.is_sign_negative() => "-0".into(),
            _ => "0".into(),
        };
    }
    let scientific = format!("{value:.15e}");
    let (mantissa, exponent) = scientific.split_once('e').expect("rust writes an exponent");
    let exponent: i32 = exponent.parse().expect("rust writes an integer exponent");
    let trim = |digits: String| match digits.contains('.') {
        true => digits
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string(),
        false => digits,
    };
    if !(-4..16).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{}e{sign}{:02}", trim(mantissa.to_string()), exponent.abs());
    }
    let decimals = usize::try_from(15 - exponent).expect("the exponent is below 16");
    trim(format!("{value:.decimals$}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_printf_g16_matches_c() {
        assert_eq!(printf_g16(0.1), "0.1");
        assert_eq!(printf_g16(1.0 / 3.0), "0.3333333333333333");
        assert_eq!(printf_g16(1e16), "1e+16");
        assert_eq!(printf_g16(123456789.5), "123456789.5");
        assert_eq!(printf_g16(0.00001234), "1.234e-05");
        assert_eq!(printf_g16(-2.5), "-2.5");
    }

    #[test]
    fn test_ring_winding_splits_polygons_and_holes() {
        let square = |x: f64, size: f64, clockwise_in_tile: bool| {
            let mut ring = vec![
                Coord::new(x, 0.0),
                Coord::new(x + size, 0.0),
                Coord::new(x + size, size),
                Coord::new(x, size),
                Coord::new(x, 0.0),
            ];
            if !clockwise_in_tile {
                ring.reverse();
            }
            ring
        };
        let polygons = assemble_polygons(vec![
            square(0.0, 10.0, true),
            square(2.0, 2.0, false),
            square(20.0, 5.0, true),
        ]);
        assert_eq!(polygons.len(), 2);
        assert_eq!(polygons[0].interiors().len(), 1);
        assert!(polygons[1].interiors().is_empty());
    }
}
