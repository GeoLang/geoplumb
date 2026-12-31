use std::collections::BTreeMap;
use std::fmt;

use super::numbers::{gdal_atof, gdal_atoll, gdal_strtod};
use super::xml::{Element, parse_xml};
use super::{Geodatabase, GeodatabaseFiles};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainFieldType {
    Int16,
    Int32,
    Float32,
    Float64,
    String,
    DateTime,
    Binary,
}

impl DomainFieldType {
    pub fn ogr_type(self) -> &'static str {
        match self {
            DomainFieldType::Int16 | DomainFieldType::Int32 => "Integer",
            DomainFieldType::Float32 | DomainFieldType::Float64 => "Real",
            DomainFieldType::String => "String",
            DomainFieldType::DateTime => "DateTime",
            DomainFieldType::Binary => "Binary",
        }
    }

    pub fn ogr_subtype(self) -> &'static str {
        match self {
            DomainFieldType::Int16 => "Int16",
            DomainFieldType::Float32 => "Float32",
            _ => "None",
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct CodedValue {
    pub code: String,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RangeDateTime {
    pub year: i16,
    pub month: u8,
    pub day: u8,
    pub hour: u8,
    pub minute: u8,
    pub second: f32,
    pub time_zone: u8,
}

impl fmt::Display for RangeDateTime {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        // gdal's GetMinAsString rounds the seconds and leaves out the time zone
        write!(
            formatter,
            "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            (f64::from(self.second) + 0.5) as i32
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum RangeBound {
    Integer(i32),
    Real(f64),
    DateTime(RangeDateTime),
}

#[derive(Debug, Clone, PartialEq)]
pub enum DomainKind {
    Coded(Vec<CodedValue>),
    Range {
        minimum: RangeBound,
        maximum: RangeBound,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SplitPolicy {
    DefaultValue,
    Duplicate,
    GeometryRatio,
}

impl fmt::Display for SplitPolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            SplitPolicy::DefaultValue => "default value",
            SplitPolicy::Duplicate => "duplicate",
            SplitPolicy::GeometryRatio => "geometry ratio",
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MergePolicy {
    DefaultValue,
    Sum,
    GeometryWeighted,
}

impl fmt::Display for MergePolicy {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            MergePolicy::DefaultValue => "default value",
            MergePolicy::Sum => "sum",
            MergePolicy::GeometryWeighted => "geometry weighted",
        })
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldDomain {
    pub name: String,
    pub description: String,
    pub field_type: DomainFieldType,
    pub kind: DomainKind,
    pub split_policy: SplitPolicy,
    pub merge_policy: MergePolicy,
}

impl<Files: GeodatabaseFiles> Geodatabase<Files> {
    pub fn domains(&self) -> Vec<FieldDomain> {
        // gdal keeps the domains in a std::map, which sorts them by name and keeps the first of two with one name
        let mut domains = BTreeMap::new();
        for item in &self.items {
            let Some(definition) = &item.definition else {
                continue;
            };
            let is_table =
                definition.contains("DEFeatureClassInfo") || definition.contains("DETableInfo");
            let is_domain =
                definition.contains("GPCodedValueDomain2") || definition.contains("GPRangeDomain2");
            if is_table || !is_domain {
                continue;
            }
            // gdal's OpenFileGDB leaves out a domain ParseXMLFieldDomainDef fails on
            if let Some(domain) = field_domain(definition) {
                domains.entry(domain.name.clone()).or_insert(domain);
            }
        }
        domains.into_values().collect()
    }
}

fn is_c_space(character: char) -> bool {
    matches!(character, ' ' | '\t' | '\n' | '\u{b}' | '\u{c}' | '\r')
}

pub(super) fn cpl_node<'a>(element: &'a Element, name: &str) -> Option<&'a Element> {
    // gdal's CPLGetXMLNode compares the prefixed name without regard to case
    element
        .children
        .iter()
        .find(|child| child.qualified_name.eq_ignore_ascii_case(name))
}

pub(super) fn cpl_value<'a>(element: &'a Element, path: &str) -> Option<&'a str> {
    let (parents, name) = path.rsplit_once('.').unwrap_or(("", path));
    let mut node = element;
    for parent in parents.split('.').filter(|parent| !parent.is_empty()) {
        node = cpl_node(node, parent)?;
    }
    // gdal's minixml lists attributes before child elements
    if let Some((_, value)) = node
        .attributes
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case(name))
    {
        return Some(value);
    }
    let child = cpl_node(node, name)?;
    // gdal's minixml drops the white space before a text, and CPLGetXMLValue gives no value to an element holding elements
    let text = child.text.trim_start_matches(is_c_space);
    (child.children.is_empty() && !text.is_empty()).then_some(text)
}

#[derive(Clone, Copy)]
enum DomainType {
    Coded,
    Range,
}

fn field_domain(definition: &str) -> Option<FieldDomain> {
    let document = parse_xml(definition).ok()?;
    let (domain, root_type) = [
        ("esri:Domain", None),
        ("Domain", None),
        ("esri:CodedValueDomain", Some(DomainType::Coded)),
        ("typens:GPCodedValueDomain2", Some(DomainType::Coded)),
        ("GPCodedValueDomain2", Some(DomainType::Coded)),
        ("esri:RangeDomain", Some(DomainType::Range)),
        ("typens:GPRangeDomain2", Some(DomainType::Range)),
        ("GPRangeDomain2", Some(DomainType::Range)),
    ]
    .into_iter()
    .find_map(|(name, root_type)| Some((cpl_node(&document, name)?, root_type)))?;
    // gdal's ParseXMLFieldDomainDef reads a missing element as an empty text
    let value = |path: &str| cpl_value(domain, path).unwrap_or("");
    // gdal's GDBToOGRFieldType refuses the object id, geometry and raster types
    let field_type = match value("FieldType") {
        "esriFieldTypeSmallInteger" => DomainFieldType::Int16,
        "esriFieldTypeInteger" => DomainFieldType::Int32,
        "esriFieldTypeSingle" => DomainFieldType::Float32,
        "esriFieldTypeDouble" => DomainFieldType::Float64,
        "esriFieldTypeGUID"
        | "esriFieldTypeGlobalID"
        | "esriFieldTypeXML"
        | "esriFieldTypeString" => DomainFieldType::String,
        "esriFieldTypeDate" => DomainFieldType::DateTime,
        "esriFieldTypeBlob" => DomainFieldType::Binary,
        _ => return None,
    };
    let domain_type = match (root_type, value("xsi:type")) {
        (Some(root_type), _) => root_type,
        (None, "esri:CodedValueDomain") => DomainType::Coded,
        (None, "esri:RangeDomain") => DomainType::Range,
        (None, _) => return None,
    };
    let kind = match domain_type {
        DomainType::Coded => DomainKind::Coded(
            cpl_node(domain, "CodedValues")?
                .children
                .iter()
                .filter(|coded_value| coded_value.qualified_name == "CodedValue")
                .map(|coded_value| CodedValue {
                    code: cpl_value(coded_value, "Code").unwrap_or("").to_string(),
                    label: cpl_value(coded_value, "Name").unwrap_or("").to_string(),
                })
                .collect(),
        ),
        DomainType::Range => {
            let bound = |text: &str| match field_type {
                // glibc's atoi is strtol cast to int
                DomainFieldType::Int16 | DomainFieldType::Int32 => {
                    Some(RangeBound::Integer(gdal_atoll(text) as i32))
                }
                DomainFieldType::Float32 | DomainFieldType::Float64 => {
                    Some(RangeBound::Real(gdal_atof(text)))
                }
                DomainFieldType::DateTime => {
                    ogr_parse_xml_date_time(text).map(RangeBound::DateTime)
                }
                DomainFieldType::String | DomainFieldType::Binary => None,
            };
            DomainKind::Range {
                minimum: bound(value("MinValue"))?,
                maximum: bound(value("MaxValue"))?,
            }
        }
    };
    // gdal's ParseXMLFieldDomainDef leaves a missing or unknown policy at the default value
    let merge_policy = match cpl_value(domain, "MergePolicy")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("esrimptsumvalues") => MergePolicy::Sum,
        Some("esrimptareaweighted") => MergePolicy::GeometryWeighted,
        _ => MergePolicy::DefaultValue,
    };
    let split_policy = match cpl_value(domain, "SplitPolicy")
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("esrisptduplicate") => SplitPolicy::Duplicate,
        Some("esrisptgeometryratio") => SplitPolicy::GeometryRatio,
        _ => SplitPolicy::DefaultValue,
    };
    Some(FieldDomain {
        name: value("DomainName").to_string(),
        description: value("Description").to_string(),
        field_type,
        kind,
        split_policy,
        merge_policy,
    })
}

struct Scanner<'a> {
    rest: &'a str,
}

impl Scanner<'_> {
    fn integer(&mut self, width: usize) -> Option<i32> {
        // c's scanf counts the sign within the field width and skips white space before it
        let text = self.rest.trim_start_matches(is_c_space);
        let sign = usize::from(text.starts_with(['-', '+']));
        let digits = text[sign..]
            .bytes()
            .take(width - sign)
            .take_while(u8::is_ascii_digit)
            .count();
        if digits == 0 {
            return None;
        }
        let value = text[..sign + digits].parse().ok()?;
        self.rest = &text[sign + digits..];
        Some(value)
    }

    fn float(&mut self) -> Option<f32> {
        let text = self.rest.trim_start_matches(is_c_space);
        let (value, rest) = gdal_strtod(text);
        let consumed = &text[..text.len() - rest.len()];
        if consumed.is_empty() || consumed == "+" {
            return None;
        }
        self.rest = rest;
        Some(value as f32)
    }

    fn literal(&mut self, expected: char) -> Option<()> {
        self.rest = self.rest.strip_prefix(expected)?;
        Some(())
    }

    fn character(&mut self) -> Option<char> {
        let character = self.rest.chars().next()?;
        self.rest = &self.rest[character.len_utf8()..];
        Some(character)
    }
}

fn ogr_parse_xml_date_time(text: &str) -> Option<RangeDateTime> {
    // ogr's OGRParseXMLDateTime tries these sscanf patterns in turn, each one a prefix of the one before
    let mut scanner = Scanner { rest: text };
    let year = scanner.integer(4)?;
    scanner.literal('-')?;
    let month = scanner.integer(2)?;
    let mut parsed = RangeDateTime {
        year: year as i16,
        month: month as u8,
        day: 1,
        hour: 0,
        minute: 0,
        second: 0.0,
        time_zone: 0,
    };
    let Some(day) = scanner.literal('-').and_then(|()| scanner.integer(2)) else {
        return Some(parsed);
    };
    parsed.day = day as u8;
    // c's sscanf keeps the values a failed pattern read before it stopped
    let mut clock = || -> Option<()> {
        scanner.literal('T')?;
        parsed.hour = scanner.integer(2)? as u8;
        scanner.literal(':')?;
        parsed.minute = scanner.integer(2)? as u8;
        scanner.literal(':')?;
        parsed.second = scanner.float()?;
        Some(())
    };
    if clock().is_none() {
        return Some(parsed);
    }
    let mut zone = || -> Option<i32> {
        match scanner.character()? {
            'Z' => Some(100),
            sign @ ('+' | '-') => {
                let hours = scanner.integer(2)?;
                scanner.literal(':')?;
                let minutes = scanner.integer(2)?;
                let direction = if sign == '+' { 1 } else { -1 };
                Some(100 + direction * ((hours * 60 + minutes) / 15))
            }
            _ => None,
        }
    };
    parsed.time_zone = zone().unwrap_or(0) as u8;
    Some(parsed)
}
