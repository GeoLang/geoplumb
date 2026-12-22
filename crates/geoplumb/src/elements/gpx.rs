use std::path::Path;

use quick_xml::Reader;
use quick_xml::escape::resolve_predefined_entity;
use quick_xml::events::{BytesStart, Event};
use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{Coord, LineString, MultiLineString, Point};

use super::ogr_text::{DateKind, gdal_atof, gdal_strtod, ogr_integer, ogr_parse_date};
use super::vector::{OgrLayer, VecSrc, geometries_extent};
use crate::caps::Crs;
use crate::error::{Error, Result};

pub const GPX_LAYERS: [&str; 5] = [
    "waypoints",
    "routes",
    "tracks",
    "route_points",
    "track_points",
];

impl VecSrc {
    pub fn from_gpx(path: &Path, layer: &str) -> Result<Self> {
        let read = read_gpx_layer(path, layer)?;
        if read
            .collection
            .features
            .iter()
            .all(|feature| feature.geometry.is_none())
        {
            return Err(Error::Source(format!(
                "{}: layer {layer} holds no feature with a geometry",
                path.display()
            )));
        }
        VecSrc::new(read.collection, Crs::wgs84())
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LayerKind {
    Waypoints,
    Routes,
    Tracks,
    RoutePoints,
    TrackPoints,
}

impl LayerKind {
    fn feature_element(self) -> &'static str {
        match self {
            LayerKind::Waypoints => "wpt",
            LayerKind::Routes => "rte",
            LayerKind::Tracks => "trk",
            LayerKind::RoutePoints => "rtept",
            LayerKind::TrackPoints => "trkpt",
        }
    }

    fn has_points(self) -> bool {
        matches!(
            self,
            LayerKind::Waypoints | LayerKind::RoutePoints | LayerKind::TrackPoints
        )
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FieldType {
    Integer,
    Real,
    String,
    DateTime,
}

impl FieldType {
    fn ogr_name(self) -> &'static str {
        match self {
            FieldType::Integer => "Integer",
            FieldType::Real => "Real",
            FieldType::String => "String",
            FieldType::DateTime => "DateTime",
        }
    }
}

// gdal's GPX_N_MAX_LINKS default
const MAX_LINKS: usize = 2;

struct Header {
    version_1_0: bool,
    uses_extensions: bool,
}

// gdal's GPX driver stops looking for <extensions> after the 8192 byte buffer that takes it past 1 MiB
const EXTENSIONS_SCAN_BYTES: u64 = 129 * 8192;

fn read_header(xml: &str) -> std::result::Result<Header, String> {
    let mut reader = Reader::from_str(xml);
    let mut depth = 0usize;
    let mut header: Option<Header> = None;
    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("xml at byte {}: {e}", reader.error_position()))?;
        let (start, empty) = match &event {
            Event::Start(start) => (start, false),
            Event::Empty(start) => (start, true),
            Event::End(_) => {
                depth -= 1;
                continue;
            }
            Event::Eof => break,
            _ => continue,
        };
        match &mut header {
            None => {
                if start.name().as_ref() != "gpx" {
                    return Err("the root element is not <gpx>".to_string());
                }
                let attributes = attributes(start)?;
                let attribute = |name: &str| {
                    attributes
                        .iter()
                        .find(|(key, _)| key == name)
                        .map(|(_, value)| value.as_str())
                };
                header = Some(Header {
                    version_1_0: attribute("version") == Some("1.0"),
                    uses_extensions: attribute("xmlns:ogr").is_some(),
                });
            }
            Some(header) => {
                // gdal 3.13's GPX driver looks for <extensions> two levels under <gpx> only
                if depth == 2 && start.name().as_ref() == "extensions" {
                    header.uses_extensions = true;
                }
            }
        }
        let read_enough = header.as_ref().is_some_and(|header| header.uses_extensions)
            || reader.buffer_position() > EXTENSIONS_SCAN_BYTES;
        if read_enough {
            break;
        }
        if !empty {
            depth += 1;
        }
    }
    header.ok_or_else(|| "the file has no <gpx> element".to_string())
}

fn attributes(start: &BytesStart<'_>) -> std::result::Result<Vec<(String, String)>, String> {
    start
        .attributes()
        .map(|attribute| {
            let attribute = attribute.map_err(|e| e.to_string())?;
            let value = attribute
                .normalized_value(quick_xml::XmlVersion::Implicit1_0)
                .map_err(|e| e.to_string())?;
            Ok((attribute.key.as_ref().to_string(), value.into_owned()))
        })
        .collect()
}

enum XmlEvent {
    Start(String, Vec<(String, String)>),
    End(String),
    Text(String),
}

fn split_newlines(text: &str, events: &mut Vec<XmlEvent>) {
    // expat hands each newline to the text callback on its own, and gdal's GPX driver tests the first character
    for (index, line) in text.split('\n').enumerate() {
        if index > 0 {
            events.push(XmlEvent::Text("\n".to_string()));
        }
        if !line.is_empty() {
            events.push(XmlEvent::Text(line.to_string()));
        }
    }
}

fn xml_events(xml: &str) -> std::result::Result<Vec<XmlEvent>, String> {
    let mut reader = Reader::from_str(xml);
    let mut events = Vec::new();
    loop {
        let event = reader
            .read_event()
            .map_err(|e| format!("xml at byte {}: {e}", reader.error_position()))?;
        match event {
            Event::Start(start) => events.push(XmlEvent::Start(
                start.name().as_ref().to_string(),
                attributes(&start)?,
            )),
            Event::Empty(start) => {
                let name = start.name().as_ref().to_string();
                events.push(XmlEvent::Start(name.clone(), attributes(&start)?));
                events.push(XmlEvent::End(name));
            }
            Event::End(end) => events.push(XmlEvent::End(end.name().as_ref().to_string())),
            Event::Text(text) => split_newlines(&text.xml10_content(), &mut events),
            Event::CData(data) => split_newlines(&data.xml10_content(), &mut events),
            Event::GeneralRef(reference) => {
                let text = match reference.resolve_char_ref().map_err(|e| e.to_string())? {
                    Some(character) => character.to_string(),
                    None => resolve_predefined_entity(&reference)
                        .ok_or_else(|| format!("unknown entity &{};", &*reference))?
                        .to_string(),
                };
                events.push(XmlEvent::Text(text));
            }
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => {}
        }
    }
    Ok(events)
}

fn standard_fields(kind: LayerKind, version_1_0: bool) -> Vec<(String, FieldType)> {
    use FieldType::{DateTime, Integer, Real, String as Text};
    let mut fields: Vec<(String, FieldType)> = Vec::new();
    let mut add = |names: &[&str], field_type: FieldType| {
        fields.extend(names.iter().map(|name| (name.to_string(), field_type)));
    };
    let links: Vec<String> = (1..=MAX_LINKS)
        .flat_map(|link| ["href", "text", "type"].map(|part| format!("link{link}_{part}")))
        .collect();
    let links: Vec<&str> = links.iter().map(String::as_str).collect();
    match kind {
        LayerKind::TrackPoints => add(
            &["track_fid", "track_seg_id", "track_seg_point_id"],
            Integer,
        ),
        LayerKind::RoutePoints => add(&["route_fid", "route_point_id"], Integer),
        _ => {}
    }
    if !kind.has_points() {
        add(&["name", "cmt", "desc", "src"], Text);
        add(&links, Text);
        add(&["number"], Integer);
        add(&["type"], Text);
        return fields;
    }
    add(&["ele"], Real);
    add(&["time"], DateTime);
    if kind == LayerKind::TrackPoints && version_1_0 {
        add(&["course", "speed"], Real);
    }
    add(&["magvar", "geoidheight"], Real);
    add(&["name", "cmt", "desc", "src"], Text);
    if version_1_0 {
        add(&["url", "urlname"], Text);
    } else {
        add(&links, Text);
    }
    add(&["sym", "type", "fix"], Text);
    add(&["sat"], Integer);
    add(&["hdop", "vdop", "pdop", "ageofdgpsdata"], Real);
    add(&["dgpsid"], Integer);
    fields
}

struct Fields {
    fields: Vec<(String, FieldType)>,
    standard_count: usize,
}

impl Fields {
    fn index_of_element(&self, element: &str) -> Option<usize> {
        // gdal's GPX driver names extension fields with the element's ':' turned into '_'
        let extension_name = element.replace(':', "_");
        self.fields
            .iter()
            .enumerate()
            .position(|(index, (name, _))| {
                if index >= self.standard_count {
                    *name == extension_name
                } else {
                    name == element
                }
            })
    }

    fn index(&self, name: &str) -> usize {
        self.fields
            .iter()
            .position(|(field, _)| field == name)
            .expect("gdal's GPX driver declares the link fields it fills")
    }
}

// gdal's GPX driver stops a file it reads as holding more than 100 fields, as corrupted
const MAX_FIELDS: usize = 100;

fn gpx_int(text: &str) -> bool {
    let text = text.trim_start_matches(' ');
    text.bytes()
        .enumerate()
        .all(|(index, byte)| byte.is_ascii_digit() || (index == 0 && matches!(byte, b'+' | b'-')))
}

fn add_extension_fields(
    events: &[XmlEvent],
    kind: LayerKind,
    fields: &mut Fields,
) -> std::result::Result<(), String> {
    let feature_element = kind.feature_element();
    let mut depth = 0usize;
    let mut feature_depth = 0usize;
    let mut extensions_depth = 0usize;
    let mut in_feature = false;
    let mut in_extensions = false;
    let mut element: Option<String> = None;
    let mut value = String::new();
    let mut field: Option<usize> = None;
    for event in events {
        match event {
            XmlEvent::Start(name, _) => {
                if name == feature_element {
                    in_feature = true;
                    in_extensions = false;
                    feature_depth = depth;
                } else if in_feature {
                    if depth == feature_depth + 1 && name == "extensions" {
                        in_extensions = true;
                        extensions_depth = depth;
                    } else if in_extensions && depth == extensions_depth + 1 {
                        element = Some(name.clone());
                        field = fields.index_of_element(name);
                        if field.is_none() {
                            fields
                                .fields
                                .push((name.replace(':', "_"), FieldType::Integer));
                            if fields.fields.len() >= MAX_FIELDS {
                                return Err(format!(
                                    "the {feature_element} elements hold {MAX_FIELDS} or more fields, which gdal's \
                                     GPX driver reads as a corrupted file"
                                ));
                            }
                            field = Some(fields.fields.len() - 1);
                        }
                    }
                }
                depth += 1;
            }
            XmlEvent::End(name) => {
                depth -= 1;
                if !in_feature {
                    continue;
                }
                if name == feature_element {
                    in_feature = false;
                    in_extensions = false;
                } else if depth == feature_depth + 1 && name == "extensions" {
                    in_extensions = false;
                } else if in_extensions
                    && depth == extensions_depth + 1
                    && element.as_deref() == Some(name.as_str())
                {
                    if let Some(index) = field.filter(|_| !value.is_empty()) {
                        let field_type = &mut fields.fields[index].1;
                        if matches!(field_type, FieldType::Integer | FieldType::Real) {
                            let (_, rest) = gdal_strtod(&value);
                            if !(rest.is_empty() || rest.starts_with(' ')) {
                                *field_type = FieldType::String;
                            } else if *field_type == FieldType::Integer && !gpx_int(&value) {
                                *field_type = FieldType::Real;
                            }
                        }
                    }
                    element = None;
                    value.clear();
                    field = None;
                }
            }
            XmlEvent::Text(text) => {
                if element.is_some() {
                    value.push_str(text);
                }
            }
        }
    }
    Ok(())
}

struct LayerReader<'a> {
    kind: LayerKind,
    fields: &'a Fields,
    uses_extensions: bool,
    depth: usize,
    feature_depth: usize,
    in_feature: bool,
    opened_features: u64,
    values: Vec<Option<Value>>,
    position: Option<Coord>,
    in_extensions: bool,
    in_link: bool,
    link_count: usize,
    element: Option<String>,
    element_value: String,
    field: Option<usize>,
    line: Option<Vec<Coord>>,
    lines: Option<Vec<LineString>>,
    track: i32,
    segment: i32,
    track_point: i32,
    route: i32,
    route_point: i32,
    features: Vec<Feature>,
}

fn lat_lon(attributes: &[(String, String)]) -> Option<Coord> {
    let value = |name: &str| {
        attributes
            .iter()
            .rev()
            .find(|(key, value)| key == name && !value.is_empty())
            .map(|(_, value)| gdal_atof(value))
    };
    Some(Coord::new(value("lon")?, value("lat")?))
}

impl LayerReader<'_> {
    fn set_text(&mut self, index: usize, text: &str) {
        let value = match self.fields.fields[index].1 {
            FieldType::String => Value::String(text.to_string()),
            FieldType::Integer => Value::from(ogr_integer(text)),
            FieldType::Real => Value::from(gdal_atof(text)),
            FieldType::DateTime => match ogr_parse_date(text) {
                Some(moment) => Value::String(moment.iso_text(DateKind::DateTime)),
                None => return,
            },
        };
        self.values[index] = Some(value);
    }

    fn open_feature(&mut self) {
        // gdal's GPX driver counts a point without lat or lon in its fids and skips it
        self.opened_features += 1;
        self.feature_depth = self.depth;
        self.in_feature = true;
        self.values = vec![None; self.fields.fields.len()];
        self.in_extensions = false;
        self.in_link = false;
        self.link_count = 0;
    }

    fn push_feature(&mut self, geometry: Option<FeatureGeometry>) {
        let properties = self
            .fields
            .fields
            .iter()
            .zip(std::mem::take(&mut self.values))
            .map(|((name, _), value)| (name.clone(), value.unwrap_or(Value::Null)))
            .collect();
        self.features.push(Feature {
            id: Some((self.opened_features - 1).into()),
            geometry,
            properties,
        });
    }

    fn start(&mut self, name: &str, attributes: &[(String, String)]) {
        let kind = self.kind;
        if kind.has_points() && name == kind.feature_element() {
            self.open_feature();
            self.position = lat_lon(attributes);
            let ids = match kind {
                LayerKind::RoutePoints => {
                    self.route_point += 1;
                    vec![self.route - 1, self.route_point - 1]
                }
                LayerKind::TrackPoints => {
                    self.track_point += 1;
                    vec![self.track - 1, self.segment - 1, self.track_point - 1]
                }
                _ => Vec::new(),
            };
            for (index, id) in ids.into_iter().enumerate() {
                self.values[index] = Some(Value::from(id));
            }
        } else if kind == LayerKind::Tracks && name == "trk" {
            self.open_feature();
            self.lines = Some(Vec::new());
            self.line = None;
        } else if kind == LayerKind::TrackPoints && name == "trk" {
            self.track += 1;
            self.segment = 0;
        } else if kind == LayerKind::TrackPoints && name == "trkseg" {
            self.segment += 1;
            self.track_point = 0;
        } else if kind == LayerKind::Routes && name == "rte" {
            self.open_feature();
            self.line = Some(Vec::new());
        } else if kind == LayerKind::RoutePoints && name == "rte" {
            self.route += 1;
            self.route_point = 0;
        } else if self.in_feature {
            self.start_inside_feature(name, attributes);
        }
        self.depth += 1;
    }

    fn start_inside_feature(&mut self, name: &str, attributes: &[(String, String)]) {
        let level = self.depth - self.feature_depth;
        let kind = self.kind;
        if kind == LayerKind::Tracks && name == "trkseg" && level == 1 {
            if self.lines.is_some() {
                self.line = Some(Vec::new());
            }
        } else if (kind == LayerKind::Tracks && name == "trkpt" && level == 2)
            || (kind == LayerKind::Routes && name == "rtept" && level == 1)
        {
            if let (Some(line), Some(coord)) = (&mut self.line, lat_lon(attributes)) {
                line.push(coord);
            }
        } else if level == 1 && name == "extensions" {
            if self.uses_extensions {
                self.in_extensions = true;
            }
        } else if level == 1 || (self.in_extensions && level == 2) {
            self.element = None;
            self.field = None;
            if name == "link" {
                self.link_count += 1;
                if self.link_count <= MAX_LINKS
                    && let Some((key, href)) = attributes.first()
                    && key == "href"
                {
                    let index = self.fields.index(&format!("link{}_href", self.link_count));
                    self.set_text(index, href);
                }
                self.in_link = true;
            } else if let Some(index) = self.fields.index_of_element(name) {
                self.field = Some(index);
                self.element = Some(name.to_string());
            }
        } else if level == 2 && self.in_link {
            self.element = None;
            self.field = None;
            if self.link_count <= MAX_LINKS && matches!(name, "type" | "text") {
                self.field = Some(
                    self.fields
                        .index(&format!("link{}_{name}", self.link_count)),
                );
                self.element = Some(name.to_string());
            }
        } else if self.in_extensions && level > 2 {
            // gdal's GPX driver keeps the markup inside an extension element as the field's text
            self.element_value.push('<');
            self.element_value.push_str(name);
            if !attributes.is_empty() {
                self.element_value.push(' ');
                for (key, value) in attributes {
                    self.element_value.push_str(&format!("{key}=\"{value}\" "));
                }
            }
            self.element_value.push('>');
        }
    }

    fn end(&mut self, name: &str) {
        self.depth -= 1;
        if !self.in_feature {
            return;
        }
        let level = self.depth - self.feature_depth;
        let kind = self.kind;
        if kind.has_points() && name == kind.feature_element() {
            self.in_feature = false;
            match self.position.take() {
                Some(coord) => self.push_feature(Some(FeatureGeometry::Point(Point(coord)))),
                None => self.values.clear(),
            }
        } else if kind == LayerKind::Tracks && name == "trk" {
            self.line = None;
            self.in_feature = false;
            let lines = self.lines.take().unwrap_or_default();
            let geometry = (!lines.is_empty())
                .then(|| FeatureGeometry::MultiLineString(MultiLineString::new(lines)));
            self.push_feature(geometry);
        } else if kind == LayerKind::Tracks && name == "trkseg" && level == 1 {
            if let (Some(lines), Some(line)) = (&mut self.lines, self.line.take()) {
                // topoi has no empty line, and an empty segment adds no vertex to the track
                if !line.is_empty() {
                    lines.push(LineString::new(line));
                }
            }
        } else if kind == LayerKind::Routes && name == "rte" {
            self.in_feature = false;
            let line = self.line.take().unwrap_or_default();
            let geometry =
                (!line.is_empty()).then(|| FeatureGeometry::LineString(LineString::new(line)));
            self.push_feature(geometry);
        } else if level == 1 && name == "extensions" {
            self.in_extensions = false;
        } else if (level == 1 || (self.in_extensions && level == 2))
            && self.element.as_deref() == Some(name)
        {
            let text = std::mem::take(&mut self.element_value);
            if let Some(index) = self.field.filter(|_| !text.is_empty()) {
                self.set_text(index, &text);
            }
            self.element = None;
        } else if self.in_link && level == 2 {
            let text = std::mem::take(&mut self.element_value);
            if let Some(index) = self.field
                && self.element.as_deref() == Some(name)
                && !text.is_empty()
            {
                self.set_text(index, &text);
            }
            self.element = None;
        } else if self.in_extensions && level > 2 {
            self.element_value.push_str(&format!("</{name}>"));
        }
    }

    fn text(&mut self, text: &str) {
        if self.element.is_none() {
            return;
        }
        // gdal 3.13 drops every text piece that starts with a newline inside an extension's markup
        if self.in_extensions && self.depth > self.feature_depth + 2 && text.starts_with('\n') {
            return;
        }
        self.element_value.push_str(text);
    }
}

pub fn read_gpx_layer(path: &Path, layer: &str) -> Result<OgrLayer> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let kind = match layer {
        "waypoints" => LayerKind::Waypoints,
        "routes" => LayerKind::Routes,
        "tracks" => LayerKind::Tracks,
        "route_points" => LayerKind::RoutePoints,
        "track_points" => LayerKind::TrackPoints,
        other => {
            return Err(named(format!(
                "no layer is named {other}, the layers are {}",
                GPX_LAYERS.join(", ")
            )));
        }
    };
    let bytes = std::fs::read(path).map_err(|e| named(e.to_string()))?;
    let xml = String::from_utf8(bytes).map_err(|_| named("is not utf-8 text".to_string()))?;
    let header = read_header(&xml).map_err(named)?;
    let events = xml_events(&xml).map_err(named)?;
    let standard = standard_fields(kind, header.version_1_0);
    let mut fields = Fields {
        standard_count: standard.len(),
        fields: standard,
    };
    if header.uses_extensions {
        add_extension_fields(&events, kind, &mut fields).map_err(named)?;
    }
    let mut reader = LayerReader {
        kind,
        fields: &fields,
        uses_extensions: header.uses_extensions,
        depth: 0,
        feature_depth: 0,
        in_feature: false,
        opened_features: 0,
        values: Vec::new(),
        position: None,
        in_extensions: false,
        in_link: false,
        link_count: 0,
        element: None,
        element_value: String::new(),
        field: None,
        line: None,
        lines: None,
        track: 0,
        segment: 0,
        track_point: 0,
        route: 0,
        route_point: 0,
        features: Vec::new(),
    };
    for event in &events {
        match event {
            XmlEvent::Start(name, attributes) => reader.start(name, attributes),
            XmlEvent::End(name) => reader.end(name),
            XmlEvent::Text(text) => reader.text(text),
        }
    }
    let features = reader.features;
    let ogr_geometry_type = match kind {
        LayerKind::Routes => "LineString",
        LayerKind::Tracks => "MultiLineString",
        _ => "Point",
    };
    Ok(OgrLayer {
        extent: geometries_extent(
            features
                .iter()
                .filter_map(|feature| feature.geometry.as_ref()),
        ),
        collection: FeatureCollection { features },
        crs: Some(Crs::wgs84()),
        ogr_geometry_type,
        ogr_field_types: fields
            .fields
            .iter()
            .map(|(name, kind)| (name.clone(), kind.ogr_name()))
            .collect(),
    })
}
