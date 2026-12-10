use std::collections::{BTreeMap, HashMap, HashSet};
use std::io::{BufWriter, Cursor, Read, Write};
use std::path::Path;

use quick_xml::escape::{escape, resolve_predefined_entity};
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

use super::vector::{OgrFieldType, VecSrc};
use crate::caps::Crs;
use crate::chunk::VectorFeature;
use crate::error::{Error, Result};

pub struct KmlLayer {
    pub name: String,
    pub fields: Vec<(String, OgrFieldType)>,
    pub features: FeatureCollection,
}

impl VecSrc {
    pub fn from_kml(path: &Path, layer: Option<&str>) -> Result<Self> {
        let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let mut layers = read_kml(path)?;
        let index = match layer {
            Some(name) => layers
                .iter()
                .position(|candidate| candidate.name == name)
                .ok_or_else(|| {
                    named(format!(
                        "no layer is named {name}, the layers are {}",
                        layers
                            .iter()
                            .map(|candidate| candidate.name.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    ))
                })?,
            None if layers.is_empty() => return Err(named("holds no placemark".to_string())),
            None => 0,
        };
        let layer = layers.swap_remove(index);
        if layer
            .features
            .features
            .iter()
            .all(|feature| feature.geometry.is_none())
        {
            return Err(named(format!(
                "layer {} holds no placemark with a geometry",
                layer.name
            )));
        }
        VecSrc::new(layer.features, Crs::wgs84())
    }
}

pub fn read_kml(path: &Path) -> Result<Vec<KmlLayer>> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let bytes = std::fs::read(path).map_err(|e| named(e.to_string()))?;
    // kmz is a zip archive, and zip files start with this signature
    let xml = if bytes.starts_with(b"PK\x03\x04") {
        kmz_document(bytes).map_err(named)?
    } else {
        String::from_utf8(bytes).map_err(|_| named("is not utf-8 text".to_string()))?
    };
    let stem = path
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| named("the file name is not utf-8".to_string()))?;
    let document = parse_xml(&xml).map_err(named)?;
    kml_layers(&document, stem).map_err(named)
}

fn kmz_document(bytes: Vec<u8>) -> std::result::Result<String, String> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).map_err(|e| e.to_string())?;
    for index in 0..archive.len() {
        let mut entry = archive.by_index(index).map_err(|e| e.to_string())?;
        let is_kml = entry
            .name()
            .map_err(|e| e.to_string())?
            .to_ascii_lowercase()
            .ends_with(".kml");
        if is_kml {
            let mut xml = String::new();
            entry
                .read_to_string(&mut xml)
                .map_err(|e| format!("the archive's first .kml is not utf-8 text: {e}"))?;
            return Ok(xml);
        }
    }
    Err("the archive holds no .kml".to_string())
}

#[derive(Clone, Default)]
struct Element {
    name: String,
    attributes: Vec<(String, String)>,
    children: Vec<Element>,
    text: String,
}

impl Element {
    fn open(start: &BytesStart<'_>) -> std::result::Result<Element, String> {
        let mut attributes = Vec::new();
        for attribute in start.attributes() {
            let attribute = attribute.map_err(|e| e.to_string())?;
            let value = attribute
                .normalized_value(XmlVersion::Implicit1_0)
                .map_err(|e| e.to_string())?;
            attributes.push((
                attribute.key.local_name().as_ref().to_string(),
                value.into_owned(),
            ));
        }
        Ok(Element {
            name: start.local_name().as_ref().to_string(),
            attributes,
            children: Vec::new(),
            text: String::new(),
        })
    }

    fn child(&self, name: &str) -> Option<&Element> {
        self.children.iter().find(|child| child.name == name)
    }

    fn children_named<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Element> {
        self.children.iter().filter(move |child| child.name == name)
    }

    fn attribute(&self, name: &str) -> Option<&str> {
        self.attributes
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

fn parse_xml(xml: &str) -> std::result::Result<Element, String> {
    let mut reader = Reader::from_str(xml);
    let mut open = vec![Element::default()];
    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("xml at byte {}: {e}", reader.error_position()))?;
        let current = open.last_mut().expect("the document holder stays open");
        match event {
            Event::Start(start) => open.push(Element::open(&start)?),
            Event::Empty(start) => current.children.push(Element::open(&start)?),
            Event::End(_) => {
                let closed = open
                    .pop()
                    .expect("quick-xml matches every end tag with its start tag");
                open.last_mut()
                    .expect("quick-xml matches every end tag with its start tag")
                    .children
                    .push(closed);
            }
            Event::Text(text) => current.text.push_str(&text.xml10_content()),
            Event::CData(data) => current.text.push_str(&data.xml10_content()),
            Event::GeneralRef(reference) => {
                match reference.resolve_char_ref().map_err(|e| e.to_string())? {
                    Some(character) => current.text.push(character),
                    None => current.text.push_str(
                        resolve_predefined_entity(&reference)
                            .ok_or_else(|| format!("unknown entity &{};", &*reference))?,
                    ),
                }
            }
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {}
        }
    }
    // quick-xml reaches the end of a truncated file without an error
    if open.len() > 1 {
        let unclosed = open.last().expect("more than one element is open");
        return Err(format!("the file ends inside <{}>", unclosed.name));
    }
    Ok(open.pop().expect("the document holder stays open"))
}

const FEATURE_ELEMENTS: [&str; 8] = [
    "Placemark",
    "Document",
    "Folder",
    "NetworkLink",
    "GroundOverlay",
    "PhotoOverlay",
    "ScreenOverlay",
    "Tour",
];

const CONTAINER_ELEMENTS: [&str; 2] = ["Document", "Folder"];

fn is_feature(element: &Element) -> bool {
    FEATURE_ELEMENTS.contains(&element.name.as_str())
}

fn is_container(element: &Element) -> bool {
    CONTAINER_ELEMENTS.contains(&element.name.as_str())
}

fn kml_layers(document: &Element, file_stem: &str) -> std::result::Result<Vec<KmlLayer>, String> {
    let kml = document
        .child("kml")
        .ok_or("the file has no kml root element")?;
    let feature = kml
        .children
        .iter()
        .find(|child| is_feature(child))
        .ok_or("the kml element holds no Document, Folder or Placemark")?;
    let placemark_document;
    let root = match feature.name.as_str() {
        "Document" | "Folder" => feature,
        // gdal's LIBKML driver reads a placemark at the root as a document holding it
        "Placemark" => {
            placemark_document = Element {
                name: "Document".to_string(),
                children: vec![feature.clone()],
                ..Element::default()
            };
            &placemark_document
        }
        other => {
            return Err(format!(
                "the kml element holds a {other}, not a Document, Folder or Placemark"
            ));
        }
    };
    let mut containers = Vec::new();
    if root
        .children
        .iter()
        .any(|child| is_feature(child) && !is_container(child))
    {
        let name = root
            .child("name")
            .map_or(file_stem, |name| name.text.as_str());
        containers.push((name.to_string(), root));
    }
    nested_containers(root, &mut containers);
    let root_schemas: Vec<&Element> = root.children_named("Schema").collect();
    let mut layers: Vec<KmlLayer> = Vec::new();
    for (name, container) in containers {
        let mut unique = name.clone();
        let mut counter = 2;
        while layers
            .iter()
            .any(|layer| layer.name.eq_ignore_ascii_case(&unique))
        {
            unique = format!("{name} (#{counter})");
            counter += 1;
        }
        let layer = read_layer(unique, container, &root_schemas)?;
        layers.push(layer);
    }
    Ok(layers)
}

fn nested_containers<'a>(container: &'a Element, containers: &mut Vec<(String, &'a Element)>) {
    for (index, feature) in container
        .children
        .iter()
        .filter(|child| is_feature(child))
        .enumerate()
    {
        if !is_container(feature) {
            continue;
        }
        let name = match feature.child("name") {
            Some(name) => name.text.trim_matches([' ', '\n', '\r', '\t']).to_string(),
            None => format!("Layer{index}"),
        };
        containers.push((name, feature));
        nested_containers(feature, containers);
    }
}

// gdal's LIBKML driver gives every layer these fields ahead of its own
const LIBKML_FIELDS: [&str; 12] = [
    "id",
    "Name",
    "description",
    "timestamp",
    "begin",
    "end",
    "altitudeMode",
    "tessellate",
    "extrude",
    "visibility",
    "drawOrder",
    "icon",
];

const READ_LIBKML_FIELDS: [&str; 2] = ["Name", "description"];

struct LayerFields {
    fields: Vec<(String, OgrFieldType)>,
    field_of_data_name: HashMap<String, usize>,
    lowercase_data_names: HashSet<String>,
}

impl LayerFields {
    fn new() -> LayerFields {
        LayerFields {
            fields: LIBKML_FIELDS
                .iter()
                .map(|name| (name.to_string(), OgrFieldType::String))
                .collect(),
            field_of_data_name: HashMap::new(),
            lowercase_data_names: HashSet::new(),
        }
    }

    fn is_read(index: usize) -> bool {
        LIBKML_FIELDS
            .get(index)
            .is_none_or(|name| READ_LIBKML_FIELDS.contains(name))
    }

    fn index(&self, name: &str) -> Option<usize> {
        // ogr matches field names ignoring ascii case
        self.fields
            .iter()
            .position(|(field, _)| field.eq_ignore_ascii_case(name))
    }

    fn add(&mut self, data_name: &str, field_type: OgrFieldType) {
        if !self
            .lowercase_data_names
            .insert(data_name.to_ascii_lowercase())
        {
            return;
        }
        self.field_of_data_name
            .insert(data_name.to_string(), self.fields.len());
        let mut name = data_name.to_string();
        let mut counter = 2;
        while self.index(&name).is_some() {
            name = format!("{data_name}{counter}");
            counter += 1;
        }
        self.fields.push((name, field_type));
    }

    fn add_schema(&mut self, schema: &Element) {
        for simple_field in schema.children_named("SimpleField") {
            let Some(name) = simple_field.attribute("name") else {
                continue;
            };
            let kml_type = simple_field
                .attribute("type")
                .unwrap_or("string")
                .to_ascii_lowercase();
            let field_type = match kml_type.as_str() {
                "bool" | "boolean" => OgrFieldType::Boolean,
                "int" | "short" | "ushort" => OgrFieldType::Integer,
                "uint" => OgrFieldType::Integer64,
                "float" | "double" => OgrFieldType::Real,
                _ => OgrFieldType::String,
            };
            self.add(name, field_type);
        }
    }
}

fn layer_fields(container: &Element, root_schemas: &[&Element]) -> LayerFields {
    let mut fields = LayerFields::new();
    let own_schemas: Vec<&Element> = container.children_named("Schema").collect();
    if !own_schemas.is_empty() {
        for schema in own_schemas {
            fields.add_schema(schema);
        }
        return fields;
    }
    let mut visited_urls = HashSet::new();
    for extended_data in container
        .children_named("Placemark")
        .filter_map(|placemark| placemark.child("ExtendedData"))
    {
        match extended_data.child("SchemaData") {
            Some(schema_data) => {
                let Some(url) = schema_data.attribute("schemaUrl") else {
                    continue;
                };
                if visited_urls.insert(url)
                    && let Some(schema) = find_schema(root_schemas, url)
                {
                    fields.add_schema(schema);
                }
            }
            None => {
                for name in extended_data
                    .children_named("Data")
                    .filter_map(|data| data.attribute("name"))
                {
                    fields.add(&launder(name), OgrFieldType::String);
                }
            }
        }
    }
    fields
}

fn find_schema<'a>(schemas: &[&'a Element], url: &str) -> Option<&'a Element> {
    let matching = |key: &str, wanted: &str| {
        schemas
            .iter()
            .find(|schema| {
                schema
                    .attribute(key)
                    .is_some_and(|value| value.eq_ignore_ascii_case(wanted))
            })
            .copied()
    };
    match url.split_once('#') {
        Some(("", id)) => matching("id", id),
        // gdal's LIBKML driver does not open a schema in another file
        Some(_) => None,
        None => matching("name", url),
    }
}

fn launder(name: &str) -> String {
    name.bytes()
        .map(|byte| {
            if byte.is_ascii_alphanumeric() || byte == b'_' {
                char::from(byte)
            } else {
                '_'
            }
        })
        .collect()
}

fn trim_spaces(text: &str) -> &str {
    // gdal's LIBKML driver trims SimpleData text this way
    let text = text.trim_end_matches(' ');
    text.strip_prefix('\n')
        .unwrap_or(text)
        .trim_start_matches(' ')
}

fn read_layer(
    name: String,
    container: &Element,
    root_schemas: &[&Element],
) -> std::result::Result<KmlLayer, String> {
    let fields = layer_fields(container, root_schemas);
    let features = container
        .children_named("Placemark")
        .enumerate()
        .map(|(index, placemark)| {
            read_placemark(placemark, &fields)
                .map_err(|message| format!("layer {name}, placemark {}: {message}", index + 1))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?;
    let fields = fields
        .fields
        .into_iter()
        .enumerate()
        .filter(|(index, _)| LayerFields::is_read(*index))
        .map(|(_, field)| field)
        .collect();
    Ok(KmlLayer {
        name,
        fields,
        features: FeatureCollection { features },
    })
}

fn field_value(text: &str, field_type: OgrFieldType) -> std::result::Result<Option<Value>, String> {
    let trimmed = text.trim();
    let invalid = || format!("{trimmed:?} is not a valid {} value", field_type.ogr_name());
    match field_type {
        OgrFieldType::String => Ok(Some(Value::String(text.to_string()))),
        _ if trimmed.is_empty() => Ok(None),
        // ogr reads these words as booleans
        OgrFieldType::Boolean => match trimmed.to_ascii_lowercase().as_str() {
            "1" | "true" | "on" | "yes" => Ok(Some(Value::Bool(true))),
            "0" | "false" | "off" | "no" => Ok(Some(Value::Bool(false))),
            _ => Err(invalid()),
        },
        OgrFieldType::Integer => trimmed
            .parse::<i32>()
            .map(|integer| Some(Value::from(integer)))
            .map_err(|_| invalid()),
        OgrFieldType::Integer64 => trimmed
            .parse::<i64>()
            .map(|integer| Some(Value::from(integer)))
            .map_err(|_| invalid()),
        OgrFieldType::Real => trimmed
            .parse::<f64>()
            .ok()
            .filter(|real| real.is_finite())
            .map(|real| Some(Value::from(real)))
            .ok_or_else(invalid),
    }
}

const GEOMETRY_ELEMENTS: [&str; 8] = [
    "Point",
    "LineString",
    "LinearRing",
    "Polygon",
    "MultiGeometry",
    "Model",
    "Track",
    "MultiTrack",
];

fn read_placemark(
    placemark: &Element,
    fields: &LayerFields,
) -> std::result::Result<Feature, String> {
    let mut values: Vec<Option<Value>> = vec![None; fields.fields.len()];
    for (element_name, field) in [("name", "Name"), ("description", "description")] {
        if let Some(element) = placemark.child(element_name) {
            let index = fields
                .index(field)
                .expect("every layer starts with the LIBKML fields");
            values[index] = Some(Value::String(element.text.clone()));
        }
    }
    if let Some(extended_data) = placemark.child("ExtendedData") {
        let schema_data: Vec<&Element> = extended_data.children_named("SchemaData").collect();
        for simple_data in schema_data
            .iter()
            .flat_map(|schema_data| schema_data.children_named("SimpleData"))
        {
            let Some(&index) = simple_data
                .attribute("name")
                .and_then(|name| fields.field_of_data_name.get(name))
            else {
                continue;
            };
            values[index] = field_value(trim_spaces(&simple_data.text), fields.fields[index].1)?;
        }
        if schema_data.is_empty() {
            for data in extended_data.children_named("Data") {
                let (Some(name), Some(value)) = (data.attribute("name"), data.child("value"))
                else {
                    continue;
                };
                if let Some(index) = fields.index(&launder(name)) {
                    values[index] = field_value(&value.text, fields.fields[index].1)?;
                }
            }
        }
    }
    let geometry = placemark
        .children
        .iter()
        .find(|child| GEOMETRY_ELEMENTS.contains(&child.name.as_str()))
        .map(read_geometry)
        .transpose()?;
    let properties = fields
        .fields
        .iter()
        .zip(values)
        .enumerate()
        .filter(|(index, _)| LayerFields::is_read(*index))
        .map(|(_, ((name, _), value))| (name.clone(), value.unwrap_or(Value::Null)))
        .collect();
    Ok(Feature {
        geometry,
        properties,
    })
}

fn parse_coordinates(text: &str) -> std::result::Result<Vec<Coord>, String> {
    // hand-written kml puts spaces after the commas inside a tuple
    let tuples = text.split(',').map(str::trim).collect::<Vec<_>>().join(",");
    tuples
        .split_whitespace()
        .map(|tuple| {
            let numbers = tuple
                .split(',')
                .map(str::parse::<f64>)
                .collect::<std::result::Result<Vec<_>, _>>()
                .map_err(|_| format!("coordinates {tuple:?} are not numbers"))?;
            match numbers[..] {
                [x, y] | [x, y, _] => Ok(Coord::new(x, y)),
                _ => Err(format!(
                    "coordinates {tuple:?} are not two or three numbers"
                )),
            }
        })
        .collect()
}

fn coordinates(element: &Element) -> std::result::Result<Vec<Coord>, String> {
    let text = element
        .child("coordinates")
        .map_or("", |coordinates| coordinates.text.as_str());
    let coords = parse_coordinates(text)?;
    if coords.is_empty() {
        return Err(format!("a {} has no coordinates", element.name));
    }
    Ok(coords)
}

fn read_point(element: &Element) -> std::result::Result<Point, String> {
    Ok(Point(coordinates(element)?[0]))
}

fn read_line(element: &Element) -> std::result::Result<LineString, String> {
    Ok(LineString::new(coordinates(element)?))
}

fn read_polygon(element: &Element) -> std::result::Result<Polygon, String> {
    let ring = |boundary: &Element| {
        let ring = boundary
            .child("LinearRing")
            .ok_or_else(|| format!("a {} holds no LinearRing", boundary.name))?;
        Ok::<_, String>(Ring::new(coordinates(ring)?))
    };
    let outer = element
        .child("outerBoundaryIs")
        .ok_or("a Polygon has no outerBoundaryIs")?;
    let interiors = element
        .children_named("innerBoundaryIs")
        .map(ring)
        .collect::<std::result::Result<Vec<_>, _>>()?;
    Ok(Polygon::new(ring(outer)?, interiors))
}

fn read_geometry(element: &Element) -> std::result::Result<FeatureGeometry, String> {
    match element.name.as_str() {
        "Point" => read_point(element).map(FeatureGeometry::Point),
        "LineString" | "LinearRing" => read_line(element).map(FeatureGeometry::LineString),
        "Polygon" => read_polygon(element).map(FeatureGeometry::Polygon),
        "MultiGeometry" => {
            let members: Vec<&Element> = element
                .children
                .iter()
                .filter(|child| GEOMETRY_ELEMENTS.contains(&child.name.as_str()))
                .collect();
            let shared_type = members
                .first()
                .map(|first| first.name.as_str())
                .filter(|first| members.iter().all(|member| member.name == *first));
            Ok(match shared_type {
                Some("Point") => FeatureGeometry::MultiPoint(MultiPoint::new(
                    members
                        .into_iter()
                        .map(read_point)
                        .collect::<std::result::Result<_, _>>()?,
                )),
                Some("LineString") => FeatureGeometry::MultiLineString(MultiLineString::new(
                    members
                        .into_iter()
                        .map(read_line)
                        .collect::<std::result::Result<_, _>>()?,
                )),
                Some("Polygon") => FeatureGeometry::MultiPolygon(MultiPolygon::new(
                    members
                        .into_iter()
                        .map(read_polygon)
                        .collect::<std::result::Result<_, _>>()?,
                )),
                _ => FeatureGeometry::GeometryCollection(
                    members
                        .into_iter()
                        .map(read_geometry)
                        .collect::<std::result::Result<_, _>>()?,
                ),
            })
        }
        other => Err(format!("{other} geometries are not read")),
    }
}

fn push_coordinates(
    kml: &mut String,
    element: &str,
    coords: &[Coord],
) -> std::result::Result<(), String> {
    kml.push_str(&format!("<{element}><coordinates>"));
    for (index, coord) in coords.iter().enumerate() {
        if !(-180.0..=180.0).contains(&coord.x) || !(-90.0..=90.0).contains(&coord.y) {
            return Err(format!(
                "{} {} is not a longitude and latitude",
                coord.x, coord.y
            ));
        }
        if index > 0 {
            kml.push(' ');
        }
        kml.push_str(&format!("{},{}", coord.x, coord.y));
    }
    kml.push_str(&format!("</coordinates></{element}>"));
    Ok(())
}

fn push_polygon(kml: &mut String, polygon: &Polygon) -> std::result::Result<(), String> {
    kml.push_str("<Polygon><outerBoundaryIs>");
    push_coordinates(kml, "LinearRing", polygon.exterior().coords())?;
    kml.push_str("</outerBoundaryIs>");
    for ring in polygon.interiors() {
        kml.push_str("<innerBoundaryIs>");
        push_coordinates(kml, "LinearRing", ring.coords())?;
        kml.push_str("</innerBoundaryIs>");
    }
    kml.push_str("</Polygon>");
    Ok(())
}

fn push_geometry(kml: &mut String, geometry: &FeatureGeometry) -> std::result::Result<(), String> {
    match geometry {
        FeatureGeometry::Point(point) => push_coordinates(kml, "Point", &[point.0]),
        FeatureGeometry::LineString(line) => push_coordinates(kml, "LineString", line.coords()),
        FeatureGeometry::Polygon(polygon) => push_polygon(kml, polygon),
        FeatureGeometry::MultiPoint(points) => {
            kml.push_str("<MultiGeometry>");
            for point in points.points() {
                push_coordinates(kml, "Point", &[point.0])?;
            }
            kml.push_str("</MultiGeometry>");
            Ok(())
        }
        FeatureGeometry::MultiLineString(lines) => {
            kml.push_str("<MultiGeometry>");
            for line in lines.linestrings() {
                push_coordinates(kml, "LineString", line.coords())?;
            }
            kml.push_str("</MultiGeometry>");
            Ok(())
        }
        FeatureGeometry::MultiPolygon(polygons) => {
            kml.push_str("<MultiGeometry>");
            for polygon in polygons.polygons() {
                push_polygon(kml, polygon)?;
            }
            kml.push_str("</MultiGeometry>");
            Ok(())
        }
        FeatureGeometry::GeometryCollection(members) => {
            kml.push_str("<MultiGeometry>");
            for member in members {
                push_geometry(kml, member)?;
            }
            kml.push_str("</MultiGeometry>");
            Ok(())
        }
    }
}

fn value_text(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        // ogr writes booleans as 1 and 0
        Value::Bool(flag) => String::from(if *flag { "1" } else { "0" }),
        Value::Number(number) if number.is_f64() => number
            .as_f64()
            .expect("an f64 number reads as an f64")
            .to_string(),
        other => other.to_string(),
    }
}

fn property_named<'a>(
    field_types: &BTreeMap<&'a str, Option<OgrFieldType>>,
    element: &str,
) -> std::result::Result<Option<&'a str>, String> {
    let mut names = field_types
        .keys()
        .copied()
        .filter(|name| name.eq_ignore_ascii_case(element));
    match (names.next(), names.next()) {
        (Some(first), Some(second)) => Err(format!(
            "properties {first} and {second} both fill the kml <{element}>, rename one"
        )),
        (first, _) => Ok(first),
    }
}

pub fn write_kml(out: impl Write, layer: &str, features: &[VectorFeature]) -> Result<()> {
    let write_error = |message: String| Error::Write(format!("kml layer {layer}: {message}"));
    // gdal's KML driver puts underscores in place of the characters an xml element name cannot hold
    let folder: String = layer
        .chars()
        .map(|character| {
            if !character.is_ascii()
                || character.is_ascii_alphanumeric()
                || character == '_'
                || character == '.'
            {
                character
            } else {
                '_'
            }
        })
        .collect();
    let mut field_types: BTreeMap<&str, Option<OgrFieldType>> = BTreeMap::new();
    for feature in features {
        for (name, value) in &feature.properties {
            let seen = field_types.entry(name.as_str()).or_default();
            *seen = (*seen).max(OgrFieldType::of(value));
        }
    }
    let name_property = property_named(&field_types, "name").map_err(write_error)?;
    let description_property = property_named(&field_types, "description").map_err(write_error)?;
    // ogr types a field holding only nulls as a string
    let schema_fields: Vec<(&str, OgrFieldType)> = field_types
        .iter()
        .filter(|(name, _)| Some(**name) != name_property && Some(**name) != description_property)
        .map(|(name, field_type)| (*name, field_type.unwrap_or(OgrFieldType::String)))
        .collect();

    let mut header = String::from(
        "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n\
         <kml xmlns=\"http://www.opengis.net/kml/2.2\">\n\
         <Document id=\"root_doc\">\n",
    );
    if !features.is_empty() && !schema_fields.is_empty() {
        header.push_str(&format!("<Schema name=\"{folder}\" id=\"{folder}\">\n"));
        for (name, field_type) in &schema_fields {
            let kml_type = match field_type {
                OgrFieldType::Boolean | OgrFieldType::Integer => "int",
                OgrFieldType::Real => "float",
                // gdal's KML driver writes Integer64 fields as strings
                OgrFieldType::Integer64 | OgrFieldType::String => "string",
            };
            header.push_str(&format!(
                "\t<SimpleField name=\"{}\" type=\"{kml_type}\"></SimpleField>\n",
                escape(*name)
            ));
        }
        header.push_str("</Schema>\n");
    }
    header.push_str(&format!("<Folder><name>{folder}</name>\n"));

    let mut out = BufWriter::new(out);
    let io_error = |e: std::io::Error| write_error(e.to_string());
    out.write_all(header.as_bytes()).map_err(io_error)?;
    for (index, feature) in features.iter().enumerate() {
        let mut placemark = format!("  <Placemark id=\"{folder}.{}\">\n", index + 1);
        for (property, element) in [
            (name_property, "name"),
            (description_property, "description"),
        ] {
            let Some(value) = property
                .and_then(|property| feature.properties.get(property))
                .filter(|value| !value.is_null())
            else {
                continue;
            };
            placemark.push_str(&format!(
                "\t<{element}>{}</{element}>\n",
                escape(value_text(value).trim_start_matches(' '))
            ));
        }
        if matches!(
            feature.geometry,
            FeatureGeometry::LineString(_)
                | FeatureGeometry::MultiLineString(_)
                | FeatureGeometry::Polygon(_)
                | FeatureGeometry::MultiPolygon(_)
        ) {
            placemark.push_str(
                "\t<Style><LineStyle><color>ff0000ff</color></LineStyle>\
                 <PolyStyle><fill>0</fill></PolyStyle></Style>\n",
            );
        }
        let present: Vec<(&str, &Value)> = schema_fields
            .iter()
            .filter_map(|(name, _)| {
                feature
                    .properties
                    .get(*name)
                    .filter(|value| !value.is_null())
                    .map(|value| (*name, value))
            })
            .collect();
        if !present.is_empty() {
            placemark.push_str(&format!(
                "\t<ExtendedData><SchemaData schemaUrl=\"#{folder}\">\n"
            ));
            for (name, value) in present {
                placemark.push_str(&format!(
                    "\t\t<SimpleData name=\"{}\">{}</SimpleData>\n",
                    escape(name),
                    escape(value_text(value).trim_start_matches(' '))
                ));
            }
            placemark.push_str("\t</SchemaData></ExtendedData>\n");
        }
        placemark.push_str("      ");
        push_geometry(&mut placemark, &feature.geometry).map_err(write_error)?;
        placemark.push_str("\n  </Placemark>\n");
        out.write_all(placemark.as_bytes()).map_err(io_error)?;
    }
    out.write_all(b"</Folder>\n</Document></kml>\n")
        .map_err(io_error)?;
    out.flush().map_err(io_error)
}
