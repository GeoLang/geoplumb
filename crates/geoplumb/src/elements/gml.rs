use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use projicio_core::iso19111;
use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection};

use super::gml_geometry::{
    GEOMETRY_ELEMENTS, Geometry, GeometryReader, GeometryType, merge_geometry_types,
};
use super::ogr_text::{
    DateKind, TextValueType, gdal_atof, gdal_atoll, gdal_value_type, ogr_integer, ogr_parse_date,
};
use super::vector::{OgrLayer, VecSrc, geometries_extent};
use super::xml::{Element, parse_xml};
use crate::caps::Crs;
use crate::error::{Error, Result};

impl VecSrc {
    pub fn from_gml(path: &Path, layer: Option<&str>, crs: Option<Crs>) -> Result<Self> {
        let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let file = read_gml(path)?;
        let layer = match layer {
            Some(layer) => layer.to_string(),
            None => match file.layer_names().as_slice() {
                [only] => only.clone(),
                [] => return Err(named("holds no feature".to_string())),
                names => {
                    return Err(named(format!(
                        "the file holds the layers {}, name one with layer",
                        names.join(", ")
                    )));
                }
            },
        };
        let read = file.read_layer(&layer)?;
        let crs = match (crs, read.crs) {
            (Some(crs), _) | (None, Some(crs)) => crs,
            (None, None) => {
                return Err(named(format!(
                    "layer {layer} names no srsName gdal reads as its crs, pass a crs"
                )));
            }
        };
        if read
            .collection
            .features
            .iter()
            .all(|feature| feature.geometry.is_none())
        {
            return Err(named(format!(
                "layer {layer} holds no feature with a geometry"
            )));
        }
        VecSrc::new(read.collection, crs)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PropertyType {
    Untyped,
    String,
    Integer,
    Integer64,
    Real,
    Boolean,
    Date,
    Time,
    DateTime,
    StringList,
    IntegerList,
    Integer64List,
    RealList,
    BooleanList,
}

impl PropertyType {
    fn ogr_name(self) -> &'static str {
        match self {
            PropertyType::Untyped | PropertyType::String => "String",
            PropertyType::Integer => "Integer",
            PropertyType::Integer64 => "Integer64",
            PropertyType::Real => "Real",
            PropertyType::Boolean => "Integer(Boolean)",
            PropertyType::Date => "Date",
            PropertyType::Time => "Time",
            PropertyType::DateTime => "DateTime",
            PropertyType::StringList => "StringList",
            PropertyType::IntegerList => "IntegerList",
            PropertyType::Integer64List => "Integer64List",
            PropertyType::RealList => "RealList",
            PropertyType::BooleanList => "IntegerList(Boolean)",
        }
    }

    fn as_list(self) -> PropertyType {
        match self {
            PropertyType::Integer => PropertyType::IntegerList,
            PropertyType::Integer64 => PropertyType::Integer64List,
            PropertyType::Real => PropertyType::RealList,
            PropertyType::String => PropertyType::StringList,
            PropertyType::Boolean => PropertyType::BooleanList,
            other => other,
        }
    }
}

fn digits_up_to(bytes: &[u8], positions: &[(usize, u8)]) -> bool {
    positions.iter().all(|&(at, max)| {
        bytes
            .get(at)
            .is_some_and(|byte| (b'0'..=b'0' + max).contains(byte))
    })
}

fn date_type(value: &str, current: PropertyType) -> PropertyType {
    let bytes = value.as_bytes();
    let byte = |at: usize| bytes.get(at).copied().unwrap_or(0);
    let is_date = digits_up_to(
        bytes,
        &[
            (0, 9),
            (1, 9),
            (2, 9),
            (3, 9),
            (5, 1),
            (6, 9),
            (8, 3),
            (9, 9),
        ],
    ) && byte(4) == b'-'
        && byte(7) == b'-';
    if matches!(
        current,
        PropertyType::Untyped | PropertyType::DateTime | PropertyType::Date
    ) && is_date
    {
        let is_date_time = byte(10) == b'T'
            && digits_up_to(
                bytes,
                &[(11, 2), (12, 9), (14, 5), (15, 9), (17, 6), (18, 9)],
            )
            && byte(13) == b':'
            && byte(16) == b':'
            && matches!(byte(19), 0 | b'.' | b'Z' | b'+' | b'-');
        return if is_date_time {
            PropertyType::DateTime
        } else if byte(10) == 0 {
            if current == PropertyType::DateTime {
                current
            } else {
                PropertyType::Date
            }
        } else {
            PropertyType::String
        };
    }
    let is_time = digits_up_to(bytes, &[(0, 2), (1, 9), (3, 5), (4, 9), (6, 6), (7, 9)])
        && byte(2) == b':'
        && byte(5) == b':'
        && matches!(byte(8), 0 | b'.');
    if matches!(current, PropertyType::Untyped | PropertyType::Time) && is_time {
        PropertyType::Time
    } else {
        PropertyType::String
    }
}

fn analyse_values(kind: &mut PropertyType, values: &[String]) {
    // gdal's GMLPropertyDefn::AnalysePropertyValue
    for (index, value) in values.iter().enumerate() {
        if index > 0 {
            *kind = kind.as_list();
        }
        if value.is_empty() {
            continue;
        }
        let value_type = gdal_value_type(value);
        let mut is_real = false;
        let is_boolean_word = value == "true" || value == "false";
        if value_type == TextValueType::String
            && !matches!(*kind, PropertyType::String | PropertyType::StringList)
        {
            *kind = match *kind {
                PropertyType::Untyped | PropertyType::Boolean if is_boolean_word => {
                    PropertyType::Boolean
                }
                PropertyType::BooleanList if is_boolean_word => PropertyType::BooleanList,
                PropertyType::BooleanList
                | PropertyType::IntegerList
                | PropertyType::Integer64List
                | PropertyType::RealList => PropertyType::StringList,
                current => date_type(value, current),
            };
        } else {
            is_real = value_type == TextValueType::Real;
        }
        match *kind {
            PropertyType::Untyped | PropertyType::Integer | PropertyType::Integer64 => {
                if is_real {
                    *kind = PropertyType::Real;
                } else if *kind != PropertyType::Integer64 {
                    *kind = if i32::try_from(gdal_atoll(value)).is_ok() {
                        PropertyType::Integer
                    } else {
                        PropertyType::Integer64
                    };
                }
            }
            PropertyType::IntegerList | PropertyType::Integer64List if is_real => {
                *kind = PropertyType::RealList;
            }
            PropertyType::IntegerList
                if value_type == TextValueType::Integer
                    && i32::try_from(gdal_atoll(value)).is_err() =>
            {
                *kind = PropertyType::Integer64List;
            }
            _ => {}
        }
    }
}

// gdal's OGR_GML_NULL, the value an element marked xsi:nil takes
const NULL_VALUE: &str = "___OGR_GML_NULL___";

struct Property {
    name: String,
    source: String,
    kind: PropertyType,
}

struct RawFeature {
    fid: Option<String>,
    values: Vec<Vec<String>>,
    geometry: Option<Element>,
}

struct FeatureClass {
    name: String,
    properties: Vec<Property>,
    // gdal's handler gives a class whose geometry sits in a <geometry> element a geometry column of unknown type
    geometry_in_geometry_element: bool,
    features: Vec<RawFeature>,
}

impl FeatureClass {
    fn has_property_named(&self, name: &str) -> bool {
        self.properties
            .iter()
            .any(|property| property.name.eq_ignore_ascii_case(name))
    }
}

struct FeatureReader<'c> {
    class: &'c mut FeatureClass,
    values: Vec<Vec<String>>,
    geometry: Option<Element>,
    found_geometry_element: bool,
    pending_uom: Option<String>,
    pending_value: Option<String>,
}

// gdal's GML handler refuses elements nested this deep
const MAX_DEPTH: usize = 63;

fn too_deep(depth: usize) -> std::result::Result<(), String> {
    match depth >= MAX_DEPTH {
        true => Err(format!("Too deep XML nesting level ({})", depth + 1)),
        false => Ok(()),
    }
}

impl FeatureReader<'_> {
    fn set(&mut self, source: &str, value: String) {
        // gdal's GMLReader::SetFeaturePropertyDirectly
        let index = match self
            .class
            .properties
            .iter()
            .position(|property| property.source == source)
        {
            Some(index) => index,
            None => {
                let mut name = match source.rsplit_once('|') {
                    None => source.to_string(),
                    Some((_, last)) if self.class.has_property_named(last) => source.to_string(),
                    Some((_, last)) => last.to_string(),
                };
                if let Some(at) = name.find('@') {
                    name.replace_range(at..=at, "_");
                }
                for attempt in 0..=10 {
                    if !self.class.has_property_named(&name) {
                        break;
                    }
                    name.push('_');
                    if attempt == 10 {
                        return;
                    }
                }
                self.class.properties.push(Property {
                    name,
                    source: source.to_string(),
                    kind: PropertyType::Untyped,
                });
                self.class.properties.len() - 1
            }
        };
        if self.values.len() <= index {
            self.values.resize(index + 1, Vec::new());
        }
        let is_null = value == NULL_VALUE;
        self.values[index].push(value);
        if !is_null {
            analyse_values(&mut self.class.properties[index].kind, &self.values[index]);
        }
    }

    fn read_attributes(&mut self, element: &Element) {
        for (key, value) in &element.attributes {
            match key.as_str() {
                "uom" => self.pending_uom = Some(value.clone()),
                "value" => self.pending_value = Some(value.clone()),
                _ => {}
            }
        }
    }

    fn walk(
        &mut self,
        element: &mut Element,
        path: &mut Vec<String>,
        depth: usize,
    ) -> std::result::Result<(), String> {
        for child in &mut element.children {
            too_deep(depth + 1)?;
            if GEOMETRY_ELEMENTS.contains(&child.name.as_str()) {
                let read = if self.found_geometry_element {
                    false
                } else {
                    if path.len() == 1 && path[0] == "geometry" {
                        self.found_geometry_element = true;
                        self.class.geometry_in_geometry_element = true;
                    }
                    true
                };
                if read {
                    self.geometry = Some(std::mem::take(child));
                } else {
                    path.push(child.name.clone());
                    self.walk(child, path, depth + 1)?;
                    path.pop();
                }
                continue;
            }
            match child.qualified_attribute("xsi:nil") {
                Some(nil) if nil.eq_ignore_ascii_case("true") => {
                    self.set(&child.name.clone(), NULL_VALUE.to_string())
                }
                Some(_) => {}
                None => self.read_attributes(child),
            }
            path.push(child.name.clone());
            if child.children.is_empty() {
                let source = path.join("|");
                if child.text.is_empty() {
                    if let Some(value) = self.pending_value.take() {
                        self.set(&source, value);
                    }
                } else {
                    let text = child.text.trim_start_matches([' ', '\n', '\r', '\t']);
                    self.set(&source, text.to_string());
                }
                if let Some(uom) = self.pending_uom.take() {
                    self.set(&format!("{source}_uom"), uom);
                }
                self.pending_value = None;
            } else {
                self.walk(child, path, depth + 1)?;
            }
            path.pop();
        }
        Ok(())
    }
}

fn is_member(parent: &str) -> bool {
    let lowercase = parent.to_ascii_lowercase();
    lowercase.ends_with("member") || lowercase.ends_with("members")
}

fn read_feature(
    element: &mut Element,
    depth: usize,
    classes: &mut Vec<FeatureClass>,
) -> std::result::Result<(), String> {
    let index = match classes
        .iter()
        .position(|class| class.name.eq_ignore_ascii_case(&element.name))
    {
        Some(index) => index,
        None => {
            classes.push(FeatureClass {
                name: element.name.clone(),
                properties: Vec::new(),
                geometry_in_geometry_element: false,
                features: Vec::new(),
            });
            classes.len() - 1
        }
    };
    let fid = element
        .attributes
        .iter()
        .find(|(key, _)| key == "fid" || key == "gml:id")
        .map(|(_, value)| value.clone());
    let mut reader = FeatureReader {
        class: &mut classes[index],
        values: Vec::new(),
        geometry: None,
        found_geometry_element: false,
        pending_uom: None,
        pending_value: None,
    };
    reader.walk(element, &mut Vec::new(), depth)?;
    let (values, geometry) = (reader.values, reader.geometry);
    classes[index].features.push(RawFeature {
        fid,
        values,
        geometry,
    });
    Ok(())
}

fn find_features(
    node: &mut Element,
    parent: &str,
    depth: usize,
    classes: &mut Vec<FeatureClass>,
) -> std::result::Result<(), String> {
    for child in &mut node.children {
        too_deep(depth + 1)?;
        if child.name == "boundedBy" {
            continue;
        }
        if child.name != "FeatureCollection" && is_member(parent) {
            read_feature(child, depth + 1, classes)?;
        } else {
            let name = child.name.clone();
            find_features(child, &name, depth + 1, classes)?;
        }
    }
    Ok(())
}

fn looks_like_gml(header: &str) -> bool {
    // gdal's OGRGMLDataSource::CheckHeader
    if header.contains("<wfs:FeatureCollection ") {
        return true;
    }
    if !header.contains("opengis.net/gml") && !header.contains("<csw:GetRecordsResponse") {
        return false;
    }
    let other_formats = [
        "<kml",
        "<schema",
        "<xs:schema",
        "<xsd:schema",
        "<JCSDataFile",
        "<OGRWFSDataSource>",
        "<wfs:WFS_Capabilities",
        "http://www.opengis.net/wmts/1.0",
    ];
    let georss = header.contains("<rss") && header.contains("xmlns:georss");
    !georss && !other_formats.iter().any(|marker| header.contains(marker))
}

fn quoted_srs_name(text: &str) -> Option<&str> {
    let start = text.find("srsName=\"")? + "srsName=\"".len();
    let length = text[start..].find('"')?;
    (length < 128).then(|| &text[start..start + length])
}

fn header_srs_name(top: &str, is_wfs: bool) -> Option<String> {
    // gdal's FindAndParseTopElements reads a global srsName from the <boundedBy> in the first 8192 bytes
    let (end, closing) = match top.find("</wfs:boundedBy>") {
        Some(end) => (end, "wfs:boundedBy"),
        None => (top.find("</gml:boundedBy>")?, "gml:boundedBy"),
    };
    let tag_start = top
        .match_indices('<')
        .map(|(at, _)| at + 1)
        .find(|at| !top[*at..].starts_with('?'))?;
    let tag_length = top[tag_start..]
        .find(|character: char| character.is_ascii_whitespace() || character == '>')?;
    if tag_length >= 128 {
        return None;
    }
    let tag = &top[tag_start..tag_start + tag_length];
    let truncated = format!("{}</{tag}>", &top[..end + "</gml:boundedBy>".len()]);
    let document = parse_xml(&truncated).ok()?;
    let envelope = document
        .children
        .iter()
        .find_map(|root| {
            root.children
                .iter()
                .find(|child| child.qualified_name == closing)
        })?
        .children
        .iter()
        .find(|child| child.qualified_name == "gml:Envelope")?;
    let corner = |name: &str| {
        envelope
            .children
            .iter()
            .find(|child| child.qualified_name == name)
            .map(|corner| {
                corner
                    .text
                    .split(' ')
                    .filter(|token| !token.is_empty())
                    .count()
            })
    };
    let srs_name = envelope
        .qualified_attribute("srsName")
        .or_else(|| is_wfs.then(|| quoted_srs_name(top)).flatten())?;
    if corner("gml:lowerCorner")? < 2 || corner("gml:upperCorner")? < 2 {
        return None;
    }
    Some(
        match srs_name.strip_prefix("http://www.opengis.net/gml/srs/epsg.xml#") {
            Some(code) => format!("EPSG:{code}"),
            None => srs_name.to_string(),
        },
    )
}

fn global_srs_name(name: &str, consider_epsg_as_urn: bool) -> String {
    // gdal's GMLReader::SetGlobalSRSName
    if let Some(rest) = name.strip_prefix("EPSG:") {
        if let Some((_, vertical)) = rest.split_once(", EPSG:") {
            return format!("EPSG:{}+{}", gdal_atoll(rest), gdal_atoll(vertical));
        }
        if consider_epsg_as_urn {
            return format!("urn:ogc:def:crs:EPSG::{rest}");
        }
    }
    name.to_string()
}

fn geometry_srs_name(geometry: &Element, consider_epsg_as_urn: bool) -> Option<String> {
    // gdal's GML_ExtractSrsNameFromGeometry
    // gdal's handler renames the crs attribute of an ows:BoundingBox to srsName
    let attribute = match geometry.name.as_str() {
        "BoundingBox" => "crs",
        _ => "srsName",
    };
    let name = geometry.qualified_attribute(attribute)?;
    Some(match name.strip_prefix("EPSG:") {
        Some(code) if consider_epsg_as_urn => format!("urn:ogc:def:crs:EPSG::{code}"),
        _ => match name.strip_prefix("http://www.opengis.net/gml/srs/epsg.xml#") {
            Some(code) => format!("EPSG:{code}"),
            None => name.to_string(),
        },
    })
}

fn is_legit_srs_name(name: &str) -> bool {
    // gdal's GML_IsLegitSRSName
    let lowercase = name.to_ascii_lowercase();
    !lowercase.starts_with("http")
        || lowercase.starts_with("http://opengis.net/def/crs")
        || lowercase.starts_with("http://www.opengis.net/def/crs")
}

#[derive(Clone)]
struct SrsName {
    crs: Crs,
    swapped_axes: bool,
    axis_count: usize,
}

enum NamedCrs {
    Epsg { code: u32, vertical: Option<u32> },
    Crs84,
}

fn named_crs(name: &str) -> Option<NamedCrs> {
    let code = |text: &str| text.parse::<u32>().ok();
    let epsg = |text: &str| {
        let (horizontal, vertical) = match text.split_once('+') {
            Some((horizontal, vertical)) => (horizontal, Some(code(vertical)?)),
            None => (text, None),
        };
        Some(NamedCrs::Epsg {
            code: code(horizontal)?,
            vertical,
        })
    };
    let lowercase = name.to_ascii_lowercase();
    if lowercase.starts_with("epsg:") {
        return epsg(&name[5..]);
    }
    if lowercase == "crs:84" || lowercase == "ogc:crs84" {
        return Some(NamedCrs::Crs84);
    }
    // gdal's SetFromUserInput reads ordnance survey's name for the british national grid
    if lowercase == "osgb:bng" {
        return Some(NamedCrs::Epsg {
            code: 27700,
            vertical: None,
        });
    }
    if let Some(code) = name.strip_prefix("http://www.opengis.net/gml/srs/epsg.xml#") {
        return epsg(code);
    }
    let urn = ["urn:ogc:def:crs:", "urn:x-ogc:def:crs:"]
        .iter()
        .find_map(|prefix| lowercase.starts_with(prefix).then(|| &name[prefix.len()..]));
    let http = [
        "http://www.opengis.net/def/crs/",
        "http://opengis.net/def/crs/",
    ]
    .iter()
    .find_map(|prefix| lowercase.starts_with(prefix).then(|| &name[prefix.len()..]));
    let parts: Vec<&str> = match (urn, http) {
        (Some(rest), _) => rest.split(':').collect(),
        (None, Some(rest)) => rest.split('/').collect(),
        (None, None) => return None,
    };
    match (parts.first(), parts.last()) {
        (Some(authority), Some(code))
            if authority.eq_ignore_ascii_case("EPSG") && parts.len() >= 2 =>
        {
            epsg(code)
        }
        (Some(authority), Some(code))
            if authority.eq_ignore_ascii_case("OGC") && code.eq_ignore_ascii_case("CRS84") =>
        {
            Some(NamedCrs::Crs84)
        }
        _ => None,
    }
}

fn axis_count(crs: &iso19111::Crs) -> Option<usize> {
    match crs {
        iso19111::Crs::Geographic(geographic) => Some(geographic.coordinate_system.axes.len()),
        iso19111::Crs::Projected(projected) => Some(projected.coordinate_system.axes.len()),
        iso19111::Crs::Vertical(vertical) => Some(vertical.coordinate_system.axes.len()),
        iso19111::Crs::Compound(compound) => compound.components.iter().map(axis_count).sum(),
        _ => None,
    }
}

fn resolve_srs_name(name: &str) -> std::result::Result<Option<SrsName>, String> {
    // gdal gives no crs and swaps no axes for an srsName its SetFromUserInput does not read
    let Some(named) = named_crs(name) else {
        return Ok(None);
    };
    let NamedCrs::Epsg { code, vertical } = named else {
        return Ok(Some(SrsName {
            crs: Crs::wgs84(),
            swapped_axes: false,
            axis_count: 2,
        }));
    };
    let full = create_coordinate_reference_system(code).map_err(|e| format!("EPSG:{code}: {e}"))?;
    let crs = Crs::from_projicio(&full).map_err(|e| e.to_string())?;
    // gdal swaps the axes of every srsName but the EPSG:<code> form whose crs lists latitude or northing first
    let swapped_axes =
        !name.starts_with("EPSG:") && crs.lists_northing_first().map_err(|e| e.to_string())?;
    let axis_count = axis_count(&full)
        .ok_or_else(|| format!("EPSG:{code} has a coordinate system whose axes are not counted"))?
        + usize::from(vertical.is_some());
    Ok(Some(SrsName {
        crs,
        swapped_axes,
        axis_count,
    }))
}

pub struct GmlFile {
    path: PathBuf,
    classes: Vec<FeatureClass>,
    id_field: Option<&'static str>,
    global_srs_name: Option<String>,
    uses_global_srs_name: bool,
    consider_epsg_as_urn: bool,
    srs_dimension_if_missing: Option<i64>,
}

fn utf8_prefix(bytes: &[u8], length: usize) -> String {
    String::from_utf8_lossy(&bytes[..length.min(bytes.len())]).into_owned()
}

pub fn read_gml(path: &Path) -> Result<GmlFile> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let bytes = std::fs::read(path).map_err(|e| named(e.to_string()))?;
    let without_bom = bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(&bytes);
    // gdal's GML driver tests the first 4095 bytes after a byte order mark
    let header = utf8_prefix(without_bom, 4095);
    if !header.starts_with('<') || !looks_like_gml(&header) {
        return Err(named(
            "does not start as gdal's GML driver expects a GML file to".to_string(),
        ));
    }
    let is_wfs = header.contains("wfs:FeatureCollection")
        || header.contains("gml:FeatureCollection")
        || (header.contains("<FeatureCollection")
            && header.contains("xmlns:wfs=\"http://www.opengis.net/wfs\""));
    if is_wfs && header.contains("<wfs:Tuple>") {
        return Err(named(
            "is a WFS join response of <wfs:Tuple> elements, which are not read".to_string(),
        ));
    }
    let id_field = if is_wfs || header.contains(" gml:id=\"") || header.contains(" gml:id='") {
        Some("gml_id")
    } else if header.contains(" fid=\"") || header.contains(" fid='") {
        Some("fid")
    } else {
        None
    };
    // gdal reads EPSG codes in GML that FME writes as if they were urns
    let consider_epsg_as_urn = header.contains("xmlns:fme=\"http://www.safe.com/gml/fme\"");
    let top = utf8_prefix(&bytes, 8192);
    let text =
        std::str::from_utf8(without_bom).map_err(|_| named("is not utf-8 text".to_string()))?;
    let mut document = parse_xml(text).map_err(named)?;
    let root = document
        .children
        .first_mut()
        .ok_or_else(|| named("holds no element".to_string()))?;
    let root_envelope = root
        .children
        .iter()
        .find(|child| child.name == "boundedBy")
        .and_then(|bounded_by| {
            bounded_by
                .children
                .iter()
                .find(|child| child.name == "Envelope")
        });
    let global_srs_name = header_srs_name(&top, is_wfs)
        .or_else(|| {
            root_envelope
                .and_then(|envelope| envelope.qualified_attribute("srsName"))
                .map(str::to_string)
        })
        .map(|name| global_srs_name(&name, consider_epsg_as_urn));
    let srs_dimension_if_missing = root_envelope
        .and_then(|envelope| envelope.qualified_attribute("srsDimension"))
        .map(gdal_atoll)
        .filter(|dimension| *dimension != 0);
    let mut classes = Vec::new();
    find_features(root, "", 0, &mut classes).map_err(named)?;
    if let [class] = classes.as_mut_slice() {
        add_gml_elements(class, &top);
    }
    let can_use_global_srs_name = classes
        .iter()
        .flat_map(|class| &class.features)
        .filter_map(|feature| geometry_srs_name(feature.geometry.as_ref()?, consider_epsg_as_urn))
        .all(|name| {
            global_srs_name
                .as_ref()
                .is_none_or(|global| name.eq_ignore_ascii_case(global))
        });
    Ok(GmlFile {
        path: path.to_path_buf(),
        uses_global_srs_name: can_use_global_srs_name || (is_wfs && classes.len() == 1),
        classes,
        id_field,
        global_srs_name,
        consider_epsg_as_urn,
        srs_dimension_if_missing,
    })
}

fn add_gml_elements(class: &mut FeatureClass, top: &str) {
    // gdal's FindAndParseTopElements adds these as text fields when its first 8192 bytes show one in a feature
    let Some(member) = ["<gml:featureMember", ":featureMember>", "<wfs:member>"]
        .iter()
        .find_map(|marker| top.find(marker))
    else {
        return;
    };
    let after = &top[member..];
    let found = [
        ("description", after.contains("<gml:description>")),
        (
            "identifier",
            after.contains("<gml:identifier>") || after.contains("<gml:identifier "),
        ),
        (
            "name",
            after.contains("<gml:name>") || after.contains("<gml:name "),
        ),
    ];
    let mut position = 0;
    for (name, present) in found {
        if !present || class.has_property_named(name) {
            continue;
        }
        class.properties.insert(
            position,
            Property {
                name: name.to_string(),
                source: name.to_string(),
                kind: PropertyType::String,
            },
        );
        for feature in &mut class.features {
            if feature.values.len() >= position {
                feature.values.insert(position, Vec::new());
            }
        }
        position += 1;
    }
}

fn boolean_value(value: &str) -> bool {
    // ogr's SetField from text on a boolean field
    match value.to_ascii_lowercase().as_str() {
        "1" | "true" | "on" | "yes" => true,
        "0" | "false" | "off" | "no" => false,
        _ => gdal_value_type(value) != TextValueType::String,
    }
}

fn field_value(kind: PropertyType, values: &[String]) -> Value {
    let Some(first) = values.first() else {
        return Value::Null;
    };
    if first.eq_ignore_ascii_case(NULL_VALUE) {
        return Value::Null;
    }
    let list = |convert: &dyn Fn(&str) -> Value| {
        Value::Array(values.iter().map(|value| convert(value)).collect())
    };
    let date = |kind: DateKind| match ogr_parse_date(first) {
        Some(moment) => Value::String(moment.iso_text(kind)),
        None => Value::Null,
    };
    match kind {
        PropertyType::Untyped | PropertyType::String => Value::String(first.clone()),
        PropertyType::Integer => Value::from(ogr_integer(first)),
        PropertyType::Integer64 => Value::from(gdal_atoll(first)),
        PropertyType::Real => Value::from(gdal_atof(first)),
        PropertyType::Boolean => Value::Bool(match first.as_str() {
            "true" | "1" => true,
            "false" | "0" => false,
            other => boolean_value(other),
        }),
        PropertyType::Date => date(DateKind::Date),
        PropertyType::Time => date(DateKind::Time),
        PropertyType::DateTime => date(DateKind::DateTime),
        PropertyType::StringList => list(&|value| Value::String(value.to_string())),
        PropertyType::IntegerList => list(&|value| Value::from(ogr_integer(value))),
        PropertyType::Integer64List => list(&|value| Value::from(gdal_atoll(value))),
        PropertyType::RealList => list(&|value| Value::from(gdal_atof(value))),
        PropertyType::BooleanList => list(&|value| Value::Bool(value == "true" || value == "1")),
    }
}

struct ParsedGeometry {
    geometry: Geometry,
    has_z: bool,
    srs_name: Option<String>,
}

impl GmlFile {
    pub fn layer_names(&self) -> Vec<String> {
        self.classes
            .iter()
            .map(|class| class.name.clone())
            .collect()
    }

    pub fn read_layer(&self, name: &str) -> Result<OgrLayer> {
        let in_layer = |message: String| {
            Error::Source(format!("{} layer {name}: {message}", self.path.display()))
        };
        let class = self
            .classes
            .iter()
            .find(|class| class.name == name)
            .ok_or_else(|| {
                Error::Source(format!(
                    "{}: no layer is named {name}, the layers are {}",
                    self.path.display(),
                    self.layer_names().join(", ")
                ))
            })?;
        let resolved: RefCell<HashMap<String, std::result::Result<Option<SrsName>, String>>> =
            RefCell::default();
        let resolve = |srs_name: &str| {
            resolved
                .borrow_mut()
                .entry(srs_name.to_string())
                .or_insert_with(|| resolve_srs_name(srs_name))
                .clone()
        };
        let axis_count =
            |srs_name: &str| resolve(srs_name).ok().flatten().map(|srs| srs.axis_count);
        let mut parsed = Vec::with_capacity(class.features.len());
        for (index, feature) in class.features.iter().enumerate() {
            let Some(element) = &feature.geometry else {
                parsed.push(None);
                continue;
            };
            let mut reader = GeometryReader {
                srs_dimension_if_missing: self.srs_dimension_if_missing,
                axis_count: &axis_count,
                has_z: false,
            };
            let geometry = reader.read(element).map_err(|message| {
                in_layer(format!(
                    "geometry of feature {}{} cannot be parsed: {message}",
                    index + 1,
                    feature
                        .fid
                        .as_deref()
                        .map(|fid| format!(" ({fid})"))
                        .unwrap_or_default()
                ))
            })?;
            parsed.push(Some(ParsedGeometry {
                geometry,
                has_z: reader.has_z,
                srs_name: geometry_srs_name(element, self.consider_epsg_as_urn),
            }));
        }
        let global = self.global_srs_name.as_deref();
        let legit_global = global.filter(|name| is_legit_srs_name(name));
        let mut class_srs_name = legit_global.map(str::to_string);
        let mut srs_name_consistent = true;
        let mut layer_type: Option<Option<GeometryType>> = None;
        let mut layer_has_z = false;
        for found in parsed.iter().flatten() {
            if (global.is_none() || found.srs_name.is_some()) && srs_name_consistent {
                match (&class_srs_name, &found.srs_name) {
                    (None, Some(name)) => class_srs_name = Some(name.clone()),
                    (None, None) => {}
                    (Some(class_name), found_name) => {
                        srs_name_consistent = found_name.as_ref() == Some(class_name);
                        if !srs_name_consistent {
                            class_srs_name = None;
                        }
                    }
                }
            }
            let kind = found.geometry.geometry_type();
            layer_type = Some(match layer_type {
                None if class.geometry_in_geometry_element => None,
                None => Some(kind),
                Some(merged) => merge_geometry_types(merged, kind),
            });
            layer_has_z |= found.has_z;
        }
        let default_srs_name = global.filter(|_| self.uses_global_srs_name);
        let layer_srs_name = class_srs_name
            .as_deref()
            .or(legit_global.filter(|_| self.uses_global_srs_name));
        let crs = layer_srs_name
            .map(resolve)
            .transpose()
            .map_err(in_layer)?
            .flatten()
            .map(|srs| srs.crs);
        let mut features = Vec::with_capacity(class.features.len());
        let ids = feature_ids(&class.features);
        for ((feature, found), id) in class.features.iter().zip(parsed).zip(ids) {
            let geometry = match found {
                Some(found) => {
                    let mut geometry = found.geometry;
                    if let Some(srs_name) = found.srs_name.as_deref().or(default_srs_name)
                        && resolve(srs_name)
                            .map_err(in_layer)?
                            .is_some_and(|srs| srs.swapped_axes)
                    {
                        geometry.swap_xy();
                    }
                    geometry
                        .force_to(layer_type.flatten())
                        .into_feature_geometry()
                }
                None => None,
            };
            let mut properties = HashMap::new();
            if let Some(id_field) = self.id_field {
                let fid = feature.fid.clone().map_or(Value::Null, Value::String);
                properties.insert(id_field.to_string(), fid);
            }
            for (index, property) in class.properties.iter().enumerate() {
                let values = feature.values.get(index).map_or(&[][..], Vec::as_slice);
                properties.insert(property.name.clone(), field_value(property.kind, values));
            }
            features.push(Feature {
                id: Some(id.into()),
                geometry,
                properties,
            });
        }
        let ogr_geometry_type = match layer_type {
            None => "None",
            Some(kind) => {
                let name = kind.map_or("Geometry", GeometryType::ogr_name);
                match layer_has_z {
                    true => z_name(name),
                    false => name,
                }
            }
        };
        let mut ogr_field_types: Vec<(String, &'static str)> = self
            .id_field
            .map(|field| (field.to_string(), "String"))
            .into_iter()
            .collect();
        ogr_field_types.extend(
            class
                .properties
                .iter()
                .map(|property| (property.name.clone(), property.kind.ogr_name())),
        );
        Ok(OgrLayer {
            extent: geometries_extent(
                features
                    .iter()
                    .filter_map(|feature| feature.geometry.as_ref()),
            ),
            collection: FeatureCollection { features },
            crs,
            ogr_geometry_type,
            ogr_field_types,
        })
    }
}

fn feature_ids(features: &[RawFeature]) -> Vec<u64> {
    // gdal's OGRGMLLayer::GetNextFeature reads fids from ids like the first one, and counts on after one that gives none
    let mut prefix = None;
    let mut used = HashSet::new();
    let mut next_id = 0;
    let mut counting = false;
    features
        .iter()
        .map(|feature| {
            let gml_id = feature.fid.as_deref().filter(|id| !id.is_empty());
            let numbered = gml_id.filter(|_| !counting).and_then(|id| {
                let prefix = *prefix
                    .get_or_insert_with(|| id.trim_end_matches(|c: char| c.is_ascii_digit()));
                fid_digits(id.strip_prefix(prefix)?)
            });
            if let Some(id) = numbered
                && used.insert(id)
            {
                next_id = next_id.max(id + 1);
                return id;
            }
            counting = true;
            next_id += 1;
            next_id - 1
        })
        .collect()
}

fn fid_digits(text: &str) -> Option<u64> {
    // gdal gives up on 20 digits, and c's strtoll reads no digits as 0
    const MAX_DIGITS: usize = 20;
    match text.is_empty() {
        true => Some(0),
        false if text.len() < MAX_DIGITS => text.parse().ok(),
        false => None,
    }
}

fn z_name(name: &'static str) -> &'static str {
    match name {
        "Point" => "PointZ",
        "LineString" => "LineStringZ",
        "Polygon" => "PolygonZ",
        "MultiPoint" => "MultiPointZ",
        "MultiLineString" => "MultiLineStringZ",
        "MultiPolygon" => "MultiPolygonZ",
        "GeometryCollection" => "GeometryCollectionZ",
        _ => "GeometryZ",
    }
}
