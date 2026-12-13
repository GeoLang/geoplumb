use std::fmt;
use std::path::Path;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::{Number, Value};
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point};

use super::ogr_text::{DateKind, OgrDateTime, gdal_atoll, ogr_parse_date};
use super::organize_polygons::polygons_from_rings;
use super::stac::civil_from_days;
use super::vector::{OgrLayer, VecSrc, geometries_extent};
use projicio_core::iso19111;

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

#[derive(Debug, Clone, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl<'de> Deserialize<'de> for Json {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Json, D::Error> {
        deserializer.deserialize_any(JsonVisitor)
    }
}

struct JsonVisitor;

impl<'de> Visitor<'de> for JsonVisitor {
    type Value = Json;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("a json value")
    }

    fn visit_unit<E>(self) -> std::result::Result<Json, E> {
        Ok(Json::Null)
    }

    fn visit_bool<E>(self, value: bool) -> std::result::Result<Json, E> {
        Ok(Json::Bool(value))
    }

    fn visit_i64<E>(self, value: i64) -> std::result::Result<Json, E> {
        Ok(Json::Number(value.into()))
    }

    fn visit_u64<E>(self, value: u64) -> std::result::Result<Json, E> {
        Ok(Json::Number(value.into()))
    }

    fn visit_f64<E>(self, value: f64) -> std::result::Result<Json, E> {
        Ok(Number::from_f64(value).map_or(Json::Null, Json::Number))
    }

    fn visit_str<E>(self, value: &str) -> std::result::Result<Json, E> {
        Ok(Json::String(value.to_string()))
    }

    fn visit_string<E>(self, value: String) -> std::result::Result<Json, E> {
        Ok(Json::String(value))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<Json, A::Error> {
        let mut items = Vec::new();
        while let Some(item) = seq.next_element()? {
            items.push(item);
        }
        Ok(Json::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> std::result::Result<Json, A::Error> {
        let mut members: Vec<(String, Json)> = Vec::new();
        while let Some((key, value)) = map.next_entry::<String, Json>()? {
            // json-c keeps a repeated key at its first place with its last value
            match members.iter_mut().find(|(existing, _)| *existing == key) {
                Some(member) => member.1 = value,
                None => members.push((key, value)),
            }
        }
        Ok(Json::Object(members))
    }
}

impl Json {
    fn member(&self, name: &str) -> Option<&Json> {
        // gdal's OGRGeoJSONFindMemberByName takes the first member whose name matches in any case
        let Json::Object(members) = self else {
            return None;
        };
        members
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    fn members(&self) -> &[(String, Json)] {
        match self {
            Json::Object(members) => members,
            _ => &[],
        }
    }

    fn items(&self) -> Option<&[Json]> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }

    fn get_int64(&self) -> i64 {
        // json-c's json_object_get_int64
        match self {
            Json::Bool(value) => i64::from(*value),
            Json::Number(number) => match (number.as_i64(), number.as_u64()) {
                (Some(value), _) => value,
                (None, Some(_)) => i64::MAX,
                (None, None) => {
                    let value = number
                        .as_f64()
                        .expect("a json number is an integer or a double");
                    value.clamp(i64::MIN as f64, i64::MAX as f64) as i64
                }
            },
            Json::String(text) => gdal_atoll(text),
            Json::Null | Json::Array(_) | Json::Object(_) => 0,
        }
    }

    fn get_int(&self) -> i32 {
        // json-c's json_object_get_int clamps to the 32 bit range
        match self {
            Json::Number(number) if number.is_f64() => {
                let value = number
                    .as_f64()
                    .expect("a json number is an integer or a double");
                value.clamp(f64::from(i32::MIN), f64::from(i32::MAX)) as i32
            }
            other => other
                .get_int64()
                .clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
        }
    }

    fn get_double(&self) -> f64 {
        // json-c's json_object_get_double reads a string only when strtod takes all of it
        match self {
            Json::Bool(value) => f64::from(u8::from(*value)),
            Json::Number(number) => number.as_f64().expect("a json number converts to a double"),
            Json::String(text) => text.trim_start().parse().unwrap_or(0.0),
            Json::Null | Json::Array(_) | Json::Object(_) => 0.0,
        }
    }

    fn get_string(&self) -> String {
        match self {
            Json::String(text) => text.clone(),
            other => serde_json::to_string(&other.to_value()).expect("a json value serialises"),
        }
    }

    fn to_value(&self) -> Value {
        match self {
            Json::Null => Value::Null,
            Json::Bool(value) => Value::Bool(*value),
            Json::Number(number) => Value::Number(number.clone()),
            Json::String(text) => Value::String(text.clone()),
            Json::Array(items) => Value::Array(items.iter().map(Json::to_value).collect()),
            Json::Object(members) => Value::Object(
                members
                    .iter()
                    .map(|(key, value)| (key.clone(), value.to_value()))
                    .collect(),
            ),
        }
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldSubtype {
    None,
    Int16,
    Float32,
    Uuid,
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
            (FieldKind::String, _) => "String",
            (FieldKind::Integer, _) => "Integer",
            (FieldKind::Integer64, _) => "Integer64",
            (FieldKind::Real, _) => "Real",
            (FieldKind::DateTime, _) => "DateTime",
            (FieldKind::Date, _) => "Date",
            (FieldKind::Time, _) => "Time",
        }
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

fn layer_fields(response: &Json) -> std::result::Result<Vec<Field>, String> {
    if let Some(fields) = response.member("fields").and_then(Json::items) {
        // gdal's GenerateLayerDefn skips a field with no name or type and goes on
        return Ok(fields.iter().filter_map(esri_field).collect());
    }
    if let Some(aliases @ Json::Object(_)) = response.member("fieldAliases") {
        return Ok(aliases
            .members()
            .iter()
            .map(|(name, _)| Field {
                name: name.clone(),
                kind: FieldKind::String,
                subtype: FieldSubtype::None,
            })
            .collect());
    }
    // TODO: gdal guesses the fields of a response with neither from the attribute values, as its GeoJSON driver does
    Err("names its fields in neither fields nor fieldAliases".to_string())
}

fn field_value(field: &Field, value: &Json) -> Value {
    // gdal's OGRESRIJSONReader::ReadFeature
    match field.kind {
        FieldKind::Integer => Value::from(value.get_int()),
        FieldKind::Real => Number::from_f64(value.get_double()).map_or(Value::Null, Value::Number),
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OgrFlatType {
    Point,
    LineString,
    Polygon,
    MultiPoint,
    MultiLineString,
    MultiPolygon,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OgrType {
    flat: OgrFlatType,
    z: bool,
    m: bool,
}

impl OgrType {
    fn ogr_name(self) -> &'static str {
        // ogrinfo -json's names, a Z and an M suffix after the flat name
        const NAMES: [[&str; 4]; 6] = [
            ["Point", "PointZ", "PointM", "PointZM"],
            ["LineString", "LineStringZ", "LineStringM", "LineStringZM"],
            ["Polygon", "PolygonZ", "PolygonM", "PolygonZM"],
            ["MultiPoint", "MultiPointZ", "MultiPointM", "MultiPointZM"],
            [
                "MultiLineString",
                "MultiLineStringZ",
                "MultiLineStringM",
                "MultiLineStringZM",
            ],
            [
                "MultiPolygon",
                "MultiPolygonZ",
                "MultiPolygonM",
                "MultiPolygonZM",
            ],
        ];
        NAMES[self.flat as usize][usize::from(self.z) + 2 * usize::from(self.m)]
    }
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
    // TODO: gdal's importFromEPSGA swaps a deprecated code for its one replacement
    if let Ok(crs) = Crs::from_epsg(code) {
        return Some(crs);
    }
    if code < FIRST_NON_DEPRECATED_ESRI_CODE {
        return None;
    }
    let esri = iso19111::Crs::from_user_input(&format!("ESRI:{code}")).ok()?;
    Crs::without_epsg(&esri).ok()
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

fn read_page(
    response: &Json,
    fields: &[Field],
    has_geometry: bool,
) -> std::result::Result<Page, String> {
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
        let mut properties = std::collections::HashMap::new();
        for field in fields {
            properties.insert(field.name.clone(), Value::Null);
        }
        if let Some(attributes @ Json::Object(_)) = feature.member("attributes") {
            for (key, value) in attributes.members() {
                // ogr's GetFieldIndex matches a field name in any case, and json-c holds a json null as no value
                let Some(field) = fields
                    .iter()
                    .find(|field| field.name.eq_ignore_ascii_case(key))
                else {
                    continue;
                };
                if *value == Json::Null {
                    continue;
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
        if has_geometry
            && let Ok(Some(member)) = geometry_member
            && let Some(read) = read_geometry(member)
        {
            page.feature_types.push(read.ogr_type);
            geometry = read.geometry;
        }
        page.features.push(Feature {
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

struct LayerSchema {
    fields: Vec<Field>,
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
        fields: layer_fields(response)?,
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
    let page = read_page(&response, &schema.fields, schema.has_geometry).map_err(named)?;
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
    let page = read_page(&first, &schema.fields, schema.has_geometry)
        .map_err(|e| Error::Source(format!("{url} {e}")))?;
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
        let next = read_page(&next, &schema.fields, schema.has_geometry)
            .map_err(|e| Error::Source(format!("{next_url} {e}")))?;
        pages.push(next);
    }
    Ok(ogr_layer(schema, pages))
}
