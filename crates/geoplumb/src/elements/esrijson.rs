use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point};

use super::json_c::Json;
use super::ogr_text::{
    DateKind, ListKind, OgrDateTime, gdal_atoll, json_real, ogr_list_from_text, ogr_parse_date,
};
use super::organize_polygons::polygons_from_rings;
use super::stac::civil_from_days;
use super::vector::{OgrFlatType, OgrLayer, OgrType, VecSrc, geometries_extent};
use projicio_core::registry::{Authority, AuthorityCode, CrsCode};

use crate::caps::{Crs, esri_wkt_match};
use crate::error::{Error, Result};

// gdal's ESRIJSON driver names a layer read from a url ESRIJSON
pub const ESRIJSON_URL_LAYER: &str = "ESRIJSON";

// gdal's importFromEPSGA looks a code up as an ESRI one from here when EPSG has no crs for it
const FIRST_NON_DEPRECATED_ESRI_CODE: u32 = 53001;

// gdal's ESRIJSON driver looks for its markers in a file's first 6000 bytes
const DETECTION_BYTES: usize = 6000;

impl VecSrc {
    pub fn from_esrijson(read: OgrLayer, crs: Option<Crs>, source: &str) -> Result<Self> {
        let crs = crs.or(read.crs).ok_or_else(|| {
            Error::Source(format!(
                "{source} names no spatial reference gdal reads, give the layer a crs"
            ))
        })?;
        VecSrc::new(read.collection, crs)
    }
}

pub fn is_likely_esrijson_url(url: &str) -> bool {
    // gdal's IsLikelyESRIJSONURL
    (url.contains("f=json") || url.contains("f=pjson") || url.contains("resultRecordCount="))
        && !url.contains("/items?")
}

pub fn is_esrijson(head: &[u8]) -> bool {
    // gdal's ESRIJSONIsObject on the first bytes of a file
    let head = &head[..head.len().min(DETECTION_BYTES)];
    let text = String::from_utf8_lossy(head);
    let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
    let object = text.trim_start();
    let object = ["loadGeoJSON(", "jsonp("]
        .iter()
        .find_map(|prefix| object.strip_prefix(prefix))
        .unwrap_or(object);
    if !object.starts_with('{') {
        return false;
    }
    if (text.contains("\"geometryType\"") && text.contains("\"esriGeometry"))
        || text.contains("\"fieldAliases\"")
        || (text.contains("\"fields\"") && text.contains("\"esriFieldType"))
    {
        return true;
    }
    let compact = compact_json(text);
    compact.contains("\"features\":[{\"geometry\":{\"rings\":[")
        || compact.contains("\"features\":[{\"attributes\":{")
        || compact.contains("\"spatialReference\":{\"wkid\":")
}

fn compact_json(text: &str) -> String {
    // gdal's GetCompactJSon drops whitespace outside strings
    let mut compact = String::with_capacity(text.len());
    let mut in_string = false;
    let mut chars = text.chars();
    while let Some(character) = chars.next() {
        match (in_string, character) {
            (true, '\\') => {
                compact.push(character);
                if let Some(escaped) = chars.next() {
                    compact.push(escaped);
                }
            }
            (true, '"') => {
                in_string = false;
                compact.push(character);
            }
            (false, '"') => {
                in_string = true;
                compact.push(character);
            }
            (false, character) if character.is_ascii_whitespace() => {}
            (_, character) => compact.push(character),
        }
    }
    compact
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    String,
    Integer,
    Integer64,
    Real,
    DateTime,
    Date,
    Time,
    IntegerList,
    Integer64List,
    RealList,
    StringList,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldSubtype {
    None,
    Boolean,
    Int16,
    Float32,
    Uuid,
    Json,
}

struct Field {
    name: String,
    kind: FieldKind,
    subtype: FieldSubtype,
}

impl Field {
    fn ogr_name(&self) -> &'static str {
        match (self.kind, self.subtype) {
            (FieldKind::Integer, FieldSubtype::Int16) => "Integer(Int16)",
            (FieldKind::Real, FieldSubtype::Float32) => "Real(Float32)",
            (FieldKind::String, FieldSubtype::Uuid) => "String(UUID)",
            (FieldKind::Integer, FieldSubtype::Boolean) => "Integer(Boolean)",
            (FieldKind::IntegerList, FieldSubtype::Boolean) => "IntegerList(Boolean)",
            (FieldKind::String, FieldSubtype::Json) => "String(JSON)",
            (FieldKind::String, _) => "String",
            (FieldKind::Integer, _) => "Integer",
            (FieldKind::Integer64, _) => "Integer64",
            (FieldKind::Real, _) => "Real",
            (FieldKind::DateTime, _) => "DateTime",
            (FieldKind::Date, _) => "Date",
            (FieldKind::Time, _) => "Time",
            (FieldKind::IntegerList, _) => "IntegerList",
            (FieldKind::Integer64List, _) => "Integer64List",
            (FieldKind::RealList, _) => "RealList",
            (FieldKind::StringList, _) => "StringList",
        }
    }

    fn set_kind(&mut self, kind: FieldKind) {
        // ogr's SetType drops a subtype the new type cannot carry
        let compatible = match self.subtype {
            FieldSubtype::None => true,
            FieldSubtype::Boolean => matches!(kind, FieldKind::Integer | FieldKind::IntegerList),
            FieldSubtype::Int16 => kind == FieldKind::Integer,
            FieldSubtype::Float32 => kind == FieldKind::Real,
            FieldSubtype::Uuid | FieldSubtype::Json => kind == FieldKind::String,
        };
        if !compatible {
            self.subtype = FieldSubtype::None;
        }
        self.kind = kind;
    }

    fn retype(&mut self, kind: FieldKind, subtype: FieldSubtype) {
        self.subtype = FieldSubtype::None;
        self.set_kind(kind);
        self.subtype = subtype;
    }
}

fn esri_field(field: &Json) -> Option<Field> {
    // gdal's OGRESRIJSONReader::ParseField, every type it does not know read as a string
    let name = field.member("name")?.get_string();
    let esri_type = field.member("type")?.get_string();
    let (kind, subtype) = match esri_type.as_str() {
        "esriFieldTypeOID" | "esriFieldTypeInteger" => (FieldKind::Integer, FieldSubtype::None),
        "esriFieldTypeSmallInteger" => (FieldKind::Integer, FieldSubtype::Int16),
        "esriFieldTypeSingle" => (FieldKind::Real, FieldSubtype::Float32),
        "esriFieldTypeDouble" => (FieldKind::Real, FieldSubtype::None),
        "esriFieldTypeDate" => (FieldKind::DateTime, FieldSubtype::None),
        "esriFieldTypeDateOnly" => (FieldKind::Date, FieldSubtype::None),
        "esriFieldTypeTimeOnly" => (FieldKind::Time, FieldSubtype::None),
        "esriFieldTypeBigInteger" => (FieldKind::Integer64, FieldSubtype::None),
        "esriFieldTypeGUID" | "esriFieldTypeGlobalID" => (FieldKind::String, FieldSubtype::Uuid),
        _ => (FieldKind::String, FieldSubtype::None),
    };
    Some(Field {
        name,
        kind,
        subtype,
    })
}

fn property_type(value: &Json) -> (FieldKind, FieldSubtype) {
    // gdal's GeoJSONPropertyToFieldType, json-c telling integers from doubles by their text
    match value {
        Json::Null | Json::String(_) => (FieldKind::String, FieldSubtype::None),
        Json::Bool(_) => (FieldKind::Integer, FieldSubtype::Boolean),
        Json::Number(number) if number.is_f64() => (FieldKind::Real, FieldSubtype::None),
        Json::Number(_) => match i32::try_from(value.get_int64()) {
            Ok(_) => (FieldKind::Integer, FieldSubtype::None),
            Err(_) => (FieldKind::Integer64, FieldSubtype::None),
        },
        Json::Object(_) => (FieldKind::String, FieldSubtype::Json),
        Json::Array(items) => array_type(items),
    }
}

fn array_type(items: &[Json]) -> (FieldKind, FieldSubtype) {
    // gdal's GeoJSONPropertyToFieldType on an array, any mix it cannot hold in one list type read as json text
    let json = (FieldKind::String, FieldSubtype::Json);
    if items.is_empty() {
        return json;
    }
    let (mut kind, mut subtype) = (FieldKind::IntegerList, FieldSubtype::None);
    for (index, item) in items.iter().enumerate() {
        match item {
            Json::String(_) if index == 0 || kind == FieldKind::StringList => {
                kind = FieldKind::StringList
            }
            Json::Number(number)
                if number.is_f64()
                    && subtype == FieldSubtype::None
                    && (index == 0
                        || matches!(
                            kind,
                            FieldKind::RealList | FieldKind::IntegerList | FieldKind::Integer64List
                        )) =>
            {
                kind = FieldKind::RealList
            }
            Json::Number(number) if !number.is_f64() && subtype == FieldSubtype::None => match kind
            {
                FieldKind::IntegerList if i32::try_from(item.get_int64()).is_err() => {
                    kind = FieldKind::Integer64List
                }
                FieldKind::IntegerList | FieldKind::Integer64List | FieldKind::RealList => {}
                _ => return json,
            },
            Json::Bool(_)
                if index == 0
                    || (kind == FieldKind::IntegerList && subtype == FieldSubtype::Boolean) =>
            {
                subtype = FieldSubtype::Boolean
            }
            _ => return json,
        }
    }
    (kind, subtype)
}

fn string_property_type(value: &Json) -> FieldKind {
    // gdal's GeoJSONStringPropertyToFieldType
    if *value == Json::Null {
        return FieldKind::String;
    }
    let text = value.get_string();
    if ogr_parse_date(&text).is_none() {
        return FieldKind::String;
    }
    let has_date = text.contains(['/', '-']);
    match (has_date, text.contains(':')) {
        (true, true) => FieldKind::DateTime,
        (true, false) => FieldKind::Date,
        (false, _) => FieldKind::Time,
    }
}

struct FieldGuess {
    field: Field,
    // gdal types a field first seen as null by its next value that is not
    undetermined: bool,
}

fn update_guess(guess: &mut FieldGuess, value: &Json) {
    // gdal's OGRGeoJSONReaderAddOrUpdateField on a field it has seen before
    use FieldKind as Kind;
    let (new_kind, new_subtype) = property_type(value);
    let new_is_empty_array = value.items().is_some_and(<[Json]>::is_empty);
    let field = &mut guess.field;
    let as_json = (Kind::String, FieldSubtype::Json);
    if guess.undetermined {
        field.retype(new_kind, FieldSubtype::None);
        if field.kind == Kind::String {
            field.set_kind(string_property_type(value));
        }
        field.subtype = match field.kind {
            Kind::String | Kind::Integer | Kind::IntegerList => new_subtype,
            _ => FieldSubtype::None,
        };
        guess.undetermined = false;
        return;
    }
    let drops_boolean =
        field.subtype == FieldSubtype::Boolean && new_subtype != FieldSubtype::Boolean;
    let retype = match (field.kind, new_kind) {
        (Kind::Integer, Kind::Integer) if drops_boolean => {
            Some((Kind::Integer, FieldSubtype::None))
        }
        (
            Kind::Integer,
            Kind::Integer64 | Kind::Real | Kind::Integer64List | Kind::RealList | Kind::StringList,
        ) => Some((new_kind, FieldSubtype::None)),
        (Kind::Integer, Kind::IntegerList) if drops_boolean => {
            Some((Kind::IntegerList, FieldSubtype::None))
        }
        (Kind::Integer, Kind::IntegerList) => Some((Kind::IntegerList, field.subtype)),
        (Kind::Integer, Kind::Integer) => None,
        (Kind::Integer, _) => Some(as_json),
        (Kind::Integer64, Kind::Real) => Some((Kind::Real, FieldSubtype::None)),
        (Kind::Integer64, Kind::IntegerList | Kind::Integer64List) => {
            Some((Kind::Integer64List, FieldSubtype::None))
        }
        (Kind::Integer64, Kind::RealList | Kind::StringList) => {
            Some((new_kind, FieldSubtype::None))
        }
        (Kind::Integer64, Kind::Integer | Kind::Integer64) => None,
        (Kind::Integer64, _) => Some(as_json),
        (Kind::Real, Kind::IntegerList | Kind::Integer64List | Kind::RealList) => {
            Some((Kind::RealList, FieldSubtype::None))
        }
        (Kind::Real, Kind::StringList) => Some((Kind::StringList, FieldSubtype::None)),
        (Kind::Real, Kind::Integer | Kind::Integer64 | Kind::Real) => None,
        (Kind::Real, _) => Some(as_json),
        (Kind::String, Kind::StringList) if field.subtype == FieldSubtype::None => {
            Some((Kind::StringList, FieldSubtype::None))
        }
        (Kind::String, Kind::String) => None,
        (Kind::String, _) if field.subtype == FieldSubtype::None => Some(as_json),
        (Kind::String, _) => None,
        (Kind::IntegerList | Kind::Integer64List | Kind::RealList, Kind::String) => {
            (!new_is_empty_array).then_some(as_json)
        }
        (Kind::IntegerList, Kind::Integer64List | Kind::RealList | Kind::StringList) => {
            Some((new_kind, FieldSubtype::None))
        }
        (Kind::IntegerList, Kind::Integer64) => Some((Kind::Integer64List, FieldSubtype::None)),
        (Kind::IntegerList, Kind::Real) => Some((Kind::RealList, FieldSubtype::None)),
        (Kind::IntegerList, Kind::Integer | Kind::IntegerList) if drops_boolean => {
            Some((Kind::IntegerList, FieldSubtype::None))
        }
        (Kind::IntegerList, Kind::Integer | Kind::IntegerList) => None,
        (Kind::IntegerList, _) => Some(as_json),
        (Kind::Integer64List, Kind::Integer64List | Kind::RealList | Kind::StringList) => {
            Some((new_kind, FieldSubtype::None))
        }
        (Kind::Integer64List, Kind::Real) => Some((Kind::RealList, FieldSubtype::None)),
        (Kind::Integer64List, Kind::Integer | Kind::Integer64 | Kind::IntegerList) => None,
        (Kind::Integer64List, _) => Some(as_json),
        (Kind::RealList, Kind::StringList) => Some((Kind::StringList, FieldSubtype::None)),
        (
            Kind::RealList,
            Kind::Integer
            | Kind::Integer64
            | Kind::Real
            | Kind::IntegerList
            | Kind::Integer64List
            | Kind::RealList,
        ) => None,
        (Kind::RealList, _) => Some(as_json),
        (Kind::StringList, Kind::String)
            if new_subtype == FieldSubtype::Json && !new_is_empty_array =>
        {
            Some(as_json)
        }
        (Kind::StringList, _) => None,
        (Kind::Date | Kind::Time | Kind::DateTime, _) => {
            let new_kind = match (new_kind, new_subtype) {
                (Kind::String, FieldSubtype::None) => string_property_type(value),
                _ => new_kind,
            };
            match (field.kind, new_kind) {
                (old, new) if old == new => None,
                (_, Kind::String) => Some((Kind::String, new_subtype)),
                (Kind::Date, Kind::DateTime) => Some((Kind::DateTime, FieldSubtype::None)),
                (Kind::DateTime, Kind::Date) => Some((Kind::DateTime, FieldSubtype::None)),
                _ => Some(as_json),
            }
        }
    };
    if let Some((kind, subtype)) = retype {
        field.retype(kind, subtype);
    }
}

fn add_or_update_guess(
    guesses: &mut Vec<FieldGuess>,
    indices: &mut Vec<usize>,
    key: &str,
    value: &Json,
) {
    // gdal's OGRGeoJSONReaderAddOrUpdateField, which flattens an object into one field per member named <key>.<member>
    if let Json::Object(members) = value {
        for (member_key, member) in members {
            add_or_update_guess(guesses, indices, &format!("{key}.{member_key}"), member);
        }
        return;
    }
    if let Some(index) = guesses.iter().position(|guess| guess.field.name == key) {
        indices.push(index);
        if *value != Json::Null {
            update_guess(&mut guesses[index], value);
        }
        return;
    }
    let (kind, subtype) = property_type(value);
    let mut field = Field {
        name: key.to_string(),
        kind,
        subtype,
    };
    if kind == FieldKind::String {
        field.set_kind(string_property_type(value));
    }
    indices.push(guesses.len());
    guesses.push(FieldGuess {
        field,
        undetermined: *value == Json::Null,
    });
}

#[derive(Default)]
struct FieldOrder {
    outgoing: BTreeMap<usize, BTreeSet<usize>>,
    incoming: BTreeMap<usize, BTreeSet<usize>>,
}

impl FieldOrder {
    fn has_path(&self, from: usize, to: usize) -> bool {
        let mut seen = BTreeSet::from([from]);
        let mut stack = vec![from];
        while let Some(node) = stack.pop() {
            if node == to {
                return true;
            }
            for &next in self.outgoing.get(&node).into_iter().flatten() {
                if seen.insert(next) {
                    stack.push(next);
                }
            }
        }
        false
    }

    fn add_edge(&mut self, from: usize, to: usize) {
        // gdal's DirectedAcyclicGraph::addEdge adds no edge that closes a cycle
        if from == to || self.has_path(to, from) {
            return;
        }
        self.outgoing.entry(from).or_default().insert(to);
        self.incoming.entry(to).or_default().insert(from);
    }

    fn sorted(mut self, names: &[&str]) -> Vec<usize> {
        // gdal's getTopologicalOrdering takes the ready field with the smallest name first
        let mut ready: BTreeSet<(&str, usize)> = (0..names.len())
            .filter(|node| !self.incoming.contains_key(node))
            .map(|node| (names[node], node))
            .collect();
        let mut order = Vec::with_capacity(names.len());
        while let Some((_, node)) = ready.pop_first() {
            order.push(node);
            for next in self.outgoing.remove(&node).unwrap_or_default() {
                let incoming = self.incoming.get_mut(&next).expect("an edge has both ends");
                incoming.remove(&node);
                if incoming.is_empty() {
                    self.incoming.remove(&next);
                    ready.insert((names[next], next));
                }
            }
        }
        order
    }
}

fn guessed_fields(response: &Json) -> Vec<Field> {
    // gdal's OGRESRIJSONReader::GenerateLayerDefn orders the fields so each feature's attributes keep their order
    let mut guesses = Vec::new();
    let mut order = FieldOrder::default();
    let features = response
        .member("features")
        .and_then(Json::items)
        .unwrap_or_default();
    for feature in features
        .iter()
        .filter(|feature| matches!(feature, Json::Object(_)))
    {
        let Some(attributes @ Json::Object(_)) = feature.member("attributes") else {
            continue;
        };
        let mut previous = None;
        for (key, value) in attributes.members() {
            let mut indices = Vec::new();
            add_or_update_guess(&mut guesses, &mut indices, key, value);
            for index in indices {
                if let Some(previous) = previous {
                    order.add_edge(previous, index);
                }
                previous = Some(index);
            }
        }
    }
    let names: Vec<&str> = guesses
        .iter()
        .map(|guess| guess.field.name.as_str())
        .collect();
    let sorted = order.sorted(&names);
    let mut fields: Vec<Option<Field>> =
        guesses.into_iter().map(|guess| Some(guess.field)).collect();
    sorted
        .into_iter()
        .map(|index| fields[index].take().expect("each field is sorted once"))
        .collect()
}

fn layer_fields(response: &Json) -> Vec<Field> {
    if let Some(fields) = response.member("fields").and_then(Json::items) {
        // gdal's GenerateLayerDefn skips a field with no name or type and goes on
        return fields.iter().filter_map(esri_field).collect();
    }
    if let Some(aliases @ Json::Object(_)) = response.member("fieldAliases") {
        return aliases
            .members()
            .iter()
            .map(|(name, _)| Field {
                name: name.clone(),
                kind: FieldKind::String,
                subtype: FieldSubtype::None,
            })
            .collect();
    }
    guessed_fields(response)
}

fn field_value(field: &Field, value: &Json) -> Value {
    // gdal's OGRESRIJSONReader::ReadFeature
    match field.kind {
        FieldKind::Integer if field.subtype == FieldSubtype::Boolean => {
            Value::Bool(value.get_int() != 0)
        }
        FieldKind::Integer => Value::from(value.get_int()),
        FieldKind::Real => json_real(value.get_double()),
        FieldKind::DateTime => Value::String(esri_date_text(value.get_int64())),
        FieldKind::Integer64 => Value::from(gdal_atoll(&value.get_string())),
        FieldKind::Date | FieldKind::Time => {
            let kind = match field.kind {
                FieldKind::Date => DateKind::Date,
                _ => DateKind::Time,
            };
            ogr_parse_date(&value.get_string())
                .map_or(Value::Null, |date| Value::String(date.iso_text(kind)))
        }
        FieldKind::String => Value::String(value.get_string()),
        FieldKind::IntegerList if field.subtype == FieldSubtype::Boolean => {
            match ogr_list_from_text(ListKind::Integer, &value.get_string()) {
                Value::Array(items) => Value::Array(
                    items
                        .into_iter()
                        .map(|item| Value::Bool(item.as_i64() != Some(0)))
                        .collect(),
                ),
                other => other,
            }
        }
        FieldKind::IntegerList => ogr_list_from_text(ListKind::Integer, &value.get_string()),
        FieldKind::Integer64List => ogr_list_from_text(ListKind::Integer64, &value.get_string()),
        FieldKind::RealList => ogr_list_from_text(ListKind::Real, &value.get_string()),
        FieldKind::StringList => ogr_list_from_text(ListKind::String, &value.get_string()),
    }
}

fn esri_date_text(milliseconds: i64) -> String {
    // gdal's EsriDateToOGRDate splits the count truncating toward zero and adds the milliseconds to the second
    let seconds = milliseconds / 1000;
    let fraction = (milliseconds % 1000) as f32 / 1000.0;
    let (year, month, day) = civil_from_days(seconds.div_euclid(86400));
    let second_of_day = seconds.rem_euclid(86400);
    OgrDateTime::utc(
        year as i32,
        month as u8,
        day as u8,
        (second_of_day / 3600) as u8,
        (second_of_day / 60 % 60) as u8,
        (second_of_day % 60) as f32 + fraction,
    )
    .iso_text(DateKind::DateTime)
}

struct ReadGeometry {
    geometry: Option<FeatureGeometry>,
    ogr_type: OgrType,
}

#[derive(Default)]
struct Dimensions {
    z: bool,
    m: bool,
}

fn coordinate(value: &Json) -> Option<f64> {
    // gdal's OGRESRIJSONGetCoordinateToDouble takes json integers and doubles only
    match value {
        Json::Number(number) => number.as_f64(),
        _ => None,
    }
}

fn position(value: &Json, has_m: bool, dimensions: &mut Dimensions) -> Option<Coord> {
    // gdal's OGRESRIJSONReaderParseXYZMArray reads a third number as m only when hasM is set and there is no fourth
    let items = value.items()?;
    if !(2..=4).contains(&items.len()) {
        return None;
    }
    let numbers: Vec<f64> = items.iter().map(coordinate).collect::<Option<_>>()?;
    match numbers.len() {
        3 if has_m => dimensions.m = true,
        3 => dimensions.z = true,
        4 => {
            dimensions.z = true;
            dimensions.m = true;
        }
        _ => {}
    }
    Some(Coord::new(numbers[0], numbers[1]))
}

fn declares_m(geometry: &Json) -> bool {
    matches!(geometry.member("hasM"), Some(Json::Bool(true)))
}

fn positions(value: &Json, has_m: bool, dimensions: &mut Dimensions) -> Option<Vec<Coord>> {
    value
        .items()?
        .iter()
        .map(|item| position(item, has_m, dimensions))
        .collect()
}

fn read_geometry(geometry: &Json) -> Option<ReadGeometry> {
    // gdal's OGRESRIJSONReadGeometry looks for x, paths, rings and points in that order
    let mut dimensions = Dimensions::default();
    let typed = |flat: OgrFlatType, dimensions: Dimensions, geometry: Option<FeatureGeometry>| {
        Some(ReadGeometry {
            geometry,
            ogr_type: OgrType {
                flat,
                z: dimensions.z,
                m: dimensions.m,
            },
        })
    };
    if let Some(x) = geometry.member("x") {
        let x = coordinate(x)?;
        let y = coordinate(geometry.member("y")?)?;
        // gdal's OGRESRIJSONReadPoint reads z and leaves m
        if let Some(z) = geometry.member("z") {
            coordinate(z)?;
            dimensions.z = true;
        }
        let point = FeatureGeometry::Point(Point(Coord::new(x, y)));
        return typed(OgrFlatType::Point, dimensions, Some(point));
    }
    let has_m = declares_m(geometry);
    if let Some(paths) = geometry.member("paths") {
        let lines: Vec<Vec<Coord>> = paths
            .items()?
            .iter()
            .map(|path| positions(path, has_m, &mut dimensions))
            .collect::<Option<_>>()?;
        return match lines.len() {
            0 => typed(OgrFlatType::LineString, dimensions, None),
            1 => {
                let line = lines.into_iter().next().expect("one path");
                let line = FeatureGeometry::LineString(LineString::new(line));
                typed(OgrFlatType::LineString, dimensions, Some(line))
            }
            _ => {
                let lines = lines.into_iter().map(LineString::new).collect();
                let lines = FeatureGeometry::MultiLineString(MultiLineString::new(lines));
                typed(OgrFlatType::MultiLineString, dimensions, Some(lines))
            }
        };
    }
    if let Some(rings) = geometry.member("rings") {
        let rings: Vec<Vec<Coord>> = rings
            .items()?
            .iter()
            .map(|ring| positions(ring, has_m, &mut dimensions))
            .collect::<Option<_>>()?;
        let mut polygons = polygons_from_rings(rings);
        return match polygons.len() {
            0 => typed(OgrFlatType::Polygon, dimensions, None),
            1 => {
                let polygon = FeatureGeometry::Polygon(polygons.pop().expect("one polygon"));
                typed(OgrFlatType::Polygon, dimensions, Some(polygon))
            }
            _ => {
                let polygons = FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons));
                typed(OgrFlatType::MultiPolygon, dimensions, Some(polygons))
            }
        };
    }
    if let Some(points) = geometry.member("points") {
        let points = positions(points, has_m, &mut dimensions)?;
        let geometry = match points.is_empty() {
            true => None,
            false => Some(FeatureGeometry::MultiPoint(MultiPoint::new(
                points.into_iter().map(Point).collect(),
            ))),
        };
        return typed(OgrFlatType::MultiPoint, dimensions, geometry);
    }
    None
}

fn declared_type(response: &Json) -> DeclaredType {
    // gdal's OGRESRIJSONGetGeometryType
    let Some(name) = response.member("geometryType") else {
        return DeclaredType::Absent;
    };
    let flat = match name.get_string().to_ascii_lowercase().as_str() {
        "esrigeometrypoint" => OgrFlatType::Point,
        "esrigeometrypolyline" => OgrFlatType::LineString,
        "esrigeometrypolygon" => OgrFlatType::Polygon,
        "esrigeometrymultipoint" => OgrFlatType::MultiPoint,
        _ => return DeclaredType::Unknown,
    };
    DeclaredType::Flat(flat)
}

enum DeclaredType {
    Absent,
    Unknown,
    Flat(OgrFlatType),
}

fn crs_from_wkid(code: u32) -> Option<Crs> {
    let esri_code = code.to_string();
    let esri = CrsCode::Authority(AuthorityCode {
        authority: Authority::Esri,
        code: &esri_code,
    });
    let found = match Crs::from_epsg(code) {
        Ok(_) => CrsCode::Epsg(code),
        Err(_) if code >= FIRST_NON_DEPRECATED_ESRI_CODE => esri,
        Err(_) => return None,
    };
    Crs::from_code_or_replacement(found).ok()
}

fn spatial_reference(holder: &Json) -> Option<Crs> {
    // gdal's OGRESRIJSONReadSpatialReference, latestWkid before wkid before wkt, and no crs where the import fails
    let reference = holder.member("spatialReference")?;
    if let Some(wkid) = reference
        .member("latestWkid")
        .or_else(|| reference.member("wkid"))
    {
        return u32::try_from(wkid.get_int()).ok().and_then(crs_from_wkid);
    }
    let wkt = reference.member("wkt")?.get_string();
    // gdal's OGRESRIJSONReadSpatialReference keeps a FindBestMatch at confidence 70
    esri_wkt_match(&wkt, 70)
        .ok()
        .and_then(|crs| Crs::from_identified(&crs).ok())
}

struct Page {
    features: Vec<Feature>,
    feature_types: Vec<OgrType>,
    exceeded_transfer_limit: bool,
}

fn read_page(response: &Json, schema: &LayerSchema) -> std::result::Result<Page, String> {
    // gdal's OGRESRIJSONReader::ReadFeatureCollection
    let features = response
        .member("features")
        .ok_or("has no features member")?;
    let mut page = Page {
        features: Vec::new(),
        feature_types: Vec::new(),
        exceeded_transfer_limit: matches!(
            response.member("exceededTransferLimit"),
            Some(Json::Bool(true))
        ),
    };
    for feature in features.items().unwrap_or_default() {
        if !matches!(feature, Json::Object(_)) {
            continue;
        }
        let mut id = None;
        let mut properties = std::collections::HashMap::new();
        for field in &schema.fields {
            properties.insert(field.name.clone(), Value::Null);
        }
        if let Some(attributes @ Json::Object(_)) = feature.member("attributes") {
            for (key, value) in attributes.members() {
                // ogr's GetFieldIndex matches a field name in any case, and json-c holds a json null as no value
                let Some(field) = schema
                    .fields
                    .iter()
                    .find(|field| field.name.eq_ignore_ascii_case(key))
                else {
                    continue;
                };
                if *value == Json::Null {
                    continue;
                }
                if schema
                    .object_id_field
                    .as_ref()
                    .is_some_and(|name| name.eq_ignore_ascii_case(key))
                {
                    id = u64::try_from(value.get_int()).ok();
                }
                properties.insert(field.name.clone(), field_value(field, value));
            }
        }
        let mut geometry = None;
        // gdal's ReadFeature takes the last member named geometry, and a null one ends the search
        let geometry_member = feature
            .members()
            .iter()
            .filter(|(key, _)| key.eq_ignore_ascii_case("geometry"))
            .map(|(_, value)| value)
            .try_fold(None, |_, value| match value {
                Json::Null => Err(()),
                value => Ok(Some(value)),
            });
        if schema.has_geometry
            && let Ok(Some(member)) = geometry_member
            && let Some(read) = read_geometry(member)
        {
            page.feature_types.push(read.ogr_type);
            geometry = read.geometry;
        }
        page.features.push(Feature {
            id: id.map(Into::into),
            geometry,
            properties,
        });
    }
    Ok(page)
}

fn detected_layer_type(feature_types: &[OgrType]) -> &'static str {
    // gdal's OGRGeoJSONUpdateLayerGeomType, a later z promotes the layer and any other difference makes it unknown
    let mut layer: Option<OgrType> = None;
    for &kind in feature_types {
        match layer {
            None => layer = Some(kind),
            Some(seen) if kind.z && !seen.z && kind.flat == seen.flat => layer = Some(kind),
            Some(seen) if !kind.z && seen.z && kind.flat == seen.flat => {}
            Some(seen) if kind != seen => return "Geometry",
            Some(_) => {}
        }
    }
    layer.map_or("Geometry", OgrType::ogr_name)
}

fn layer_type(
    declared: &DeclaredType,
    has_geometry: bool,
    feature_types: &[OgrType],
) -> &'static str {
    match declared {
        DeclaredType::Flat(flat) => OgrType {
            flat: *flat,
            z: false,
            m: false,
        }
        .ogr_name(),
        DeclaredType::Unknown => detected_layer_type(feature_types),
        DeclaredType::Absent if has_geometry => detected_layer_type(feature_types),
        DeclaredType::Absent => "None",
    }
}

fn parse_response(text: &str) -> std::result::Result<Json, String> {
    let response: Json = serde_json::from_str(text).map_err(|e| format!("is not json: {e}"))?;
    match response {
        Json::Object(_) => Ok(response),
        _ => Err("is not a json object".to_string()),
    }
}

fn object_id_field(response: &Json) -> Option<String> {
    // gdal's OGRESRIJSONReader::ParseField keeps the last field of this type as the fid column
    response
        .member("fields")?
        .items()?
        .iter()
        .rfind(|field| {
            field
                .member("type")
                .is_some_and(|esri_type| esri_type.get_string() == "esriFieldTypeOID")
        })?
        .member("name")
        .map(Json::get_string)
}

struct LayerSchema {
    fields: Vec<Field>,
    object_id_field: Option<String>,
    declared: DeclaredType,
    has_geometry: bool,
    crs: Option<Crs>,
}

fn layer_schema(response: &Json) -> std::result::Result<LayerSchema, String> {
    // gdal's OGRESRIJSONReader::ReadLayers
    let mut crs = spatial_reference(response);
    let declared = declared_type(response);
    let mut has_geometry = !matches!(declared, DeclaredType::Absent);
    if !has_geometry {
        if crs.is_some() {
            has_geometry = true;
        } else if let Some(feature) = response
            .member("features")
            .and_then(Json::items)
            .unwrap_or_default()
            .iter()
            .filter(|feature| matches!(feature, Json::Object(_)))
            .find_map(|feature| feature.member("geometry"))
        {
            has_geometry = true;
            crs = spatial_reference(feature);
        }
    }
    Ok(LayerSchema {
        fields: layer_fields(response),
        object_id_field: object_id_field(response),
        declared,
        has_geometry,
        crs,
    })
}

fn ogr_layer(schema: LayerSchema, pages: Vec<Page>) -> OgrLayer {
    let mut features = Vec::new();
    let mut feature_types = Vec::new();
    for page in pages {
        features.extend(page.features);
        feature_types.extend(page.feature_types);
    }
    OgrLayer {
        extent: geometries_extent(
            features
                .iter()
                .filter_map(|feature| feature.geometry.as_ref()),
        ),
        ogr_geometry_type: layer_type(&schema.declared, schema.has_geometry, &feature_types),
        ogr_field_types: schema
            .fields
            .iter()
            .map(|field| (field.name.clone(), field.ogr_name()))
            .collect(),
        collection: FeatureCollection { features },
        crs: schema.crs,
    }
}

pub fn read_esrijson(path: &Path) -> Result<OgrLayer> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let text = std::fs::read_to_string(path).map_err(|e| named(e.to_string()))?;
    let response = parse_response(&text).map_err(named)?;
    let schema = layer_schema(&response).map_err(named)?;
    let page = read_page(&response, &schema).map_err(named)?;
    Ok(ogr_layer(schema, vec![page]))
}

fn url_value<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    // gdal's CPLURLGetValue
    let query = url.split_once('?')?.1;
    query.split('&').find_map(|pair| {
        pair.strip_prefix(key)
            .and_then(|rest| rest.strip_prefix('='))
    })
}

fn url_with_value(url: &str, key: &str, value: &str) -> String {
    // gdal's CPLURLAddKVP replaces the key's value or appends the pair
    let Some((base, query)) = url.split_once('?') else {
        return format!("{url}?{key}={value}");
    };
    let mut replaced = false;
    let mut pairs: Vec<String> = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| {
            match pair
                .strip_prefix(key)
                .is_some_and(|rest| rest.starts_with('='))
            {
                true => {
                    replaced = true;
                    format!("{key}={value}")
                }
                false => pair.to_string(),
            }
        })
        .collect();
    if !replaced {
        pairs.push(format!("{key}={value}"));
    }
    format!("{base}?{}", pairs.join("&"))
}

fn fetch(client: &reqwest::blocking::Client, url: &str) -> std::result::Result<Json, String> {
    let text = client
        .get(url)
        .send()
        .and_then(|response| response.error_for_status())
        .and_then(|response| response.text())
        .map_err(|e| format!("{url}: {e}"))?;
    parse_response(&text).map_err(|e| format!("{url} {e}"))
}

pub fn read_esrijson_url(url: &str) -> Result<OgrLayer> {
    let client = reqwest::blocking::Client::new();
    let first = fetch(&client, url).map_err(Error::Source)?;
    let schema = layer_schema(&first).map_err(|e| Error::Source(format!("{url} {e}")))?;
    let page = read_page(&first, &schema).map_err(|e| Error::Source(format!("{url} {e}")))?;
    // gdal's ESRIJSON driver pages a url without its own resultOffset while the server sets exceededTransferLimit
    if !page.exceeded_transfer_limit || url_value(url, "resultOffset").is_some() {
        return Ok(ogr_layer(schema, vec![page]));
    }
    // gdal fixes resultRecordCount at the first page's feature count where the url sets none
    let paged_url = match url_value(url, "resultRecordCount") {
        Some(_) => url.to_string(),
        None => url_with_value(url, "resultRecordCount", &page.features.len().to_string()),
    };
    let mut offset = 0usize;
    let mut pages = vec![page];
    while let Some(last) = pages.last().filter(|last| last.exceeded_transfer_limit) {
        if last.features.is_empty() {
            break;
        }
        offset += last.features.len();
        let next_url = url_with_value(&paged_url, "resultOffset", &offset.to_string());
        let next = fetch(&client, &next_url).map_err(Error::Source)?;
        let next =
            read_page(&next, &schema).map_err(|e| Error::Source(format!("{next_url} {e}")))?;
        pages.push(next);
    }
    Ok(ogr_layer(schema, pages))
}
