use std::fmt;

use serde::de::{Deserialize, Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Number;

use super::ogr_text::gdal_atoll;

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Json {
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
    pub(crate) fn member(&self, name: &str) -> Option<&Json> {
        // gdal's OGRGeoJSONFindMemberByName takes the first member whose name matches in any case
        let Json::Object(members) = self else {
            return None;
        };
        members
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value)
    }

    pub(crate) fn members(&self) -> &[(String, Json)] {
        match self {
            Json::Object(members) => members,
            _ => &[],
        }
    }

    pub(crate) fn items(&self) -> Option<&[Json]> {
        match self {
            Json::Array(items) => Some(items),
            _ => None,
        }
    }

    pub(crate) fn get_int64(&self) -> i64 {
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

    pub(crate) fn get_int(&self) -> i32 {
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

    pub(crate) fn get_double(&self) -> f64 {
        // json-c's json_object_get_double reads a string only when strtod takes all of it
        match self {
            Json::Bool(value) => f64::from(u8::from(*value)),
            Json::Number(number) => number.as_f64().expect("a json number converts to a double"),
            Json::String(text) => text.trim_start().parse().unwrap_or(0.0),
            Json::Null | Json::Array(_) | Json::Object(_) => 0.0,
        }
    }

    pub(crate) fn get_string(&self) -> String {
        // json-c's json_object_get_string, which writes anything but a string as spaced json text
        match self {
            Json::String(text) => text.clone(),
            other => {
                let mut text = String::new();
                other.write_spaced(&mut text);
                text
            }
        }
    }

    fn write_spaced(&self, out: &mut String) {
        // json-c's JSON_C_TO_STRING_SPACED form, with each double written shortest where json-c keeps its source text
        match self {
            Json::Null => out.push_str("null"),
            Json::Bool(value) => out.push_str(if *value { "true" } else { "false" }),
            Json::Number(number) => out.push_str(&number.to_string()),
            Json::String(text) => write_escaped(text, out),
            Json::Array(items) if items.is_empty() => out.push_str("[ ]"),
            Json::Array(items) => {
                out.push('[');
                for (index, item) in items.iter().enumerate() {
                    out.push_str(if index == 0 { " " } else { ", " });
                    item.write_spaced(out);
                }
                out.push_str(" ]");
            }
            Json::Object(members) if members.is_empty() => out.push_str("{ }"),
            Json::Object(members) => {
                out.push('{');
                for (index, (key, value)) in members.iter().enumerate() {
                    out.push_str(if index == 0 { " " } else { ", " });
                    write_escaped(key, out);
                    out.push_str(": ");
                    value.write_spaced(out);
                }
                out.push_str(" }");
            }
        }
    }
}

fn write_escaped(text: &str, out: &mut String) {
    // json-c's json_escape_str, which also escapes a slash
    out.push('"');
    for character in text.chars() {
        match character {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '/' => out.push_str("\\/"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            control if u32::from(control) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", u32::from(control)))
            }
            other => out.push(other),
        }
    }
    out.push('"');
}
