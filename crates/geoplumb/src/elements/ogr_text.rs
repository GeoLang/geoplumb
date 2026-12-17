use serde_json::{Number, Value};

use super::json_c::Json;

fn float_prefix_length(text: &str) -> usize {
    let bytes = text.as_bytes();
    let digits_from = |start: usize| {
        bytes[start..]
            .iter()
            .take_while(|byte| byte.is_ascii_digit())
            .count()
    };
    let mut end = usize::from(bytes.first() == Some(&b'-'));
    let integer_digits = digits_from(end);
    end += integer_digits;
    let mut fraction_digits = 0;
    if bytes.get(end) == Some(&b'.') {
        fraction_digits = digits_from(end + 1);
        end += 1 + fraction_digits;
    }
    if integer_digits + fraction_digits == 0 {
        return 0;
    }
    if matches!(bytes.get(end), Some(b'e' | b'E')) {
        let sign = usize::from(matches!(bytes.get(end + 1), Some(b'+' | b'-')));
        let exponent_digits = digits_from(end + 1 + sign);
        if exponent_digits > 0 {
            end += 1 + sign + exponent_digits;
        }
    }
    end
}

pub(crate) fn gdal_strtod(text: &str) -> (f64, &str) {
    // gdal's CPLStrtod with fast_float, which gdal 3.13 builds with
    let text = text.trim_start_matches([' ', '\r', '\n', '\t']);
    let text = text.strip_prefix('+').unwrap_or(text);
    let candidate_end = text
        .bytes()
        .take_while(|byte| byte.is_ascii_digit() || b".+-eE".contains(byte))
        .count();
    let length = float_prefix_length(&text[..candidate_end]);
    if length > 0 {
        let value = text[..length]
            .parse()
            .expect("the prefix follows rust's float grammar");
        return (value, &text[length..]);
    }
    let lowercase = text.get(..9).unwrap_or(text).to_ascii_lowercase();
    for (word, value) in [
        ("-infinity", f64::NEG_INFINITY),
        ("-inf", f64::NEG_INFINITY),
        ("infinity", f64::INFINITY),
        ("inf", f64::INFINITY),
        ("nan", f64::NAN),
    ] {
        if lowercase.starts_with(word) {
            return (value, &text[word.len()..]);
        }
    }
    (0.0, text)
}

pub(crate) fn gdal_atof(text: &str) -> f64 {
    gdal_strtod(text).0
}

const TEN_POWERS: [f64; 32] = [
    1e0, 1e1, 1e2, 1e3, 1e4, 1e5, 1e6, 1e7, 1e8, 1e9, 1e10, 1e11, 1e12, 1e13, 1e14, 1e15, 1e16,
    1e17, 1e18, 1e19, 1e20, 1e21, 1e22, 1e23, 1e24, 1e25, 1e26, 1e27, 1e28, 1e29, 1e30, 1e31,
];

pub(crate) fn ogr_fast_atof(text: &str) -> f64 {
    // gdal's OGRFastAtof rounds differently from a correct parse past 15 digits
    let exponent_form = || gdal_atof(text);
    let rest = text.trim_start_matches([' ', '\t']);
    let (sign, rest) = match rest.as_bytes().first() {
        Some(b'+') => (1.0, &rest[1..]),
        Some(b'-') => (-1.0, &rest[1..]),
        _ => (1.0, rest),
    };
    let mut value = 0.0;
    let mut fraction_digits: Option<usize> = None;
    for byte in rest.bytes() {
        match byte {
            b'0'..=b'9' => {
                value = value * 10.0 + f64::from(byte - b'0');
                fraction_digits = fraction_digits.map(|count| count + 1);
            }
            b'.' if fraction_digits.is_none() => fraction_digits = Some(0),
            b'e' | b'E' | b'd' | b'D' => return exponent_form(),
            _ => break,
        }
    }
    match fraction_digits {
        None => sign * value,
        Some(count) if count < TEN_POWERS.len() => sign * (value / TEN_POWERS[count]),
        Some(_) => exponent_form(),
    }
}

fn c_strtoll(text: &str) -> i64 {
    let text = text.trim_start_matches([' ', '\t', '\n', '\r', '\u{b}', '\u{c}']);
    let (negative, digits) = match text.as_bytes().first() {
        Some(b'-') => (true, &text[1..]),
        Some(b'+') => (false, &text[1..]),
        _ => (false, text),
    };
    let mut value: i64 = 0;
    for byte in digits.bytes().take_while(u8::is_ascii_digit) {
        let digit = i64::from(byte - b'0');
        // c's strtoll saturates where the digits leave the 64 bit range
        value = match value
            .checked_mul(10)
            .and_then(|tens| tens.checked_add(digit))
        {
            Some(next) => next,
            None => return if negative { i64::MIN } else { i64::MAX },
        };
    }
    if negative { -value } else { value }
}

pub(crate) fn ogr_integer(text: &str) -> i32 {
    // ogr's SetField from text on an Integer field
    c_strtoll(text).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}

pub(crate) fn gdal_atoll(text: &str) -> i64 {
    // gdal's CPLAtoGIntBig
    c_strtoll(text)
}

pub(crate) fn next_line<'a>(bytes: &'a [u8], at: &mut usize) -> Option<&'a [u8]> {
    // gdal's CPLReadLineL ends a line at \r\n, \n\r, \r or \n, and starts no empty line after a final line break
    let rest = bytes.get(*at..).filter(|rest| !rest.is_empty())?;
    let Some(length) = rest.iter().position(|byte| matches!(byte, b'\r' | b'\n')) else {
        *at = bytes.len();
        return Some(rest);
    };
    let pair = matches!(
        (rest[length], rest.get(length + 1)),
        (b'\r', Some(b'\n')) | (b'\n', Some(b'\r'))
    );
    *at += length + if pair { 2 } else { 1 };
    Some(&rest[..length])
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TextValueType {
    String,
    Integer,
    Real,
}

pub(crate) fn is_c_space(byte: u8) -> bool {
    matches!(byte, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c')
}

pub(crate) fn gdal_value_type(text: &str) -> TextValueType {
    // gdal's CPLGetValueType
    let bytes = text.as_bytes();
    let mut at = bytes.iter().take_while(|byte| is_c_space(**byte)).count();
    if at == bytes.len() {
        return TextValueType::String;
    }
    if matches!(bytes[at], b'+' | b'-') {
        at += 1;
    }
    if bytes.get(at) == Some(&b'0') && !matches!(bytes.get(at + 1), None | Some(b'.')) {
        return TextValueType::String;
    }
    let mut found_dot = false;
    let mut found_exponent = false;
    let mut last_is_exponent = false;
    let mut is_real = false;
    let mut after_exponent = None;
    let mut found_mantissa = false;
    while at < bytes.len() {
        let byte = bytes[at];
        match byte {
            b'0'..=b'9' => {
                last_is_exponent = false;
                found_mantissa = true;
            }
            _ if is_c_space(byte) => {
                if bytes[at..].iter().all(|byte| is_c_space(*byte)) {
                    break;
                }
                return TextValueType::String;
            }
            b'-' | b'+' => {
                if !last_is_exponent {
                    return TextValueType::String;
                }
                last_is_exponent = false;
            }
            b'.' => {
                is_real = true;
                if found_dot || last_is_exponent {
                    return TextValueType::String;
                }
                found_dot = true;
                last_is_exponent = false;
            }
            b'D' | b'd' | b'E' | b'e' => {
                let next_is_number = bytes
                    .get(at + 1)
                    .is_some_and(|next| matches!(next, b'+' | b'-') || next.is_ascii_digit());
                if !found_mantissa || !next_is_number || found_exponent {
                    return TextValueType::String;
                }
                is_real = true;
                found_exponent = true;
                after_exponent = Some(at + 1);
                last_is_exponent = true;
            }
            _ => return TextValueType::String,
        }
        at += 1;
    }
    if is_real
        && after_exponent.is_some_and(|start| bytes.len() - start > 3)
        && gdal_atof(text).is_infinite()
    {
        return TextValueType::String;
    }
    if is_real {
        TextValueType::Real
    } else {
        TextValueType::Integer
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct OgrDateTime {
    pub(crate) year: i32,
    pub(crate) month: u8,
    pub(crate) day: u8,
    pub(crate) hour: u8,
    pub(crate) minute: u8,
    pub(crate) second: f32,
    pub(crate) time_zone: u8,
}

fn digit(bytes: &[u8], at: usize) -> Option<u8> {
    bytes
        .get(at)
        .filter(|byte| byte.is_ascii_digit())
        .map(|byte| byte - b'0')
}

fn leading_atoi(text: &[u8]) -> i64 {
    c_strtoll(std::str::from_utf8(text).unwrap_or(""))
}

pub(crate) fn ogr_parse_date(text: &str) -> Option<OgrDateTime> {
    // ogr's OGRParseDate without its lax option, which is how SetField reads text into a date field
    let mut parsed = OgrDateTime {
        year: 0,
        month: 0,
        day: 0,
        hour: 0,
        minute: 0,
        second: 0.0,
        time_zone: 0,
    };
    let all = text.as_bytes();
    let mut at = all
        .iter()
        .take(256)
        .take_while(|byte| **byte == b' ')
        .count();
    let rest = |at: usize| &all[at.min(all.len())..];
    let byte = |at: usize| all.get(at).copied().unwrap_or(0);
    let mut got_something = false;
    let mut t_found = false;
    if rest(at).iter().any(|byte| matches!(byte, b'-' | b'/')) {
        if !(matches!(byte(at), b'-' | b'+') || byte(at).is_ascii_digit()) {
            return None;
        }
        let year = leading_atoi(rest(at));
        parsed.year = i32::try_from(year)
            .ok()
            .filter(|year| i16::try_from(*year).is_ok())?;
        if matches!(byte(at + 1), b'-' | b'/')
            || (byte(at + 1) != 0 && matches!(byte(at + 2), b'-' | b'/'))
        {
            if (30..100).contains(&parsed.year) {
                parsed.year += 1900;
            } else if (0..30).contains(&parsed.year) {
                parsed.year += 2000;
            }
        }
        if byte(at) == b'-' {
            at += 1;
        }
        at += rest(at)
            .iter()
            .take(5)
            .take_while(|byte| byte.is_ascii_digit())
            .count();
        for field in [&mut parsed.month, &mut parsed.day] {
            if !matches!(byte(at), b'-' | b'/') {
                return None;
            }
            at += 1;
            let value = digit(all, at)? * 10 + digit(all, at + 1)?;
            *field = value;
            at += 2;
        }
        if parsed.month == 0 || parsed.month > 12 || parsed.day == 0 || parsed.day > 31 {
            return None;
        }
        if byte(at) == 0 {
            return Some(parsed);
        }
        got_something = true;
        match byte(at) {
            b'T' => {
                t_found = true;
                at += 1;
            }
            b'Z' => return Some(parsed),
            b' ' => {}
            _ => return None,
        }
    }
    at += rest(at)
        .iter()
        .take(256)
        .take_while(|byte| **byte == b' ')
        .count();
    if byte(at) == b'T' {
        t_found = true;
        at += 1;
    }
    if t_found || rest(at).contains(&b':') {
        let hour = digit(all, at)? * 10 + digit(all, at + 1)?;
        if !(t_found || byte(at + 2) == b':') || hour > 23 {
            return None;
        }
        parsed.hour = hour;
        at += 2;
        if byte(at) == b':' {
            at += 1;
        }
        let minute = digit(all, at)? * 10 + digit(all, at + 1)?;
        if minute > 59 {
            return None;
        }
        parsed.minute = minute;
        at += 2;
        if (t_found && byte(at).is_ascii_digit()) || byte(at) == b':' {
            if byte(at) == b':' {
                at += 1;
            }
            digit(all, at)?;
            digit(all, at + 1)?;
            let seconds = gdal_atof(std::str::from_utf8(rest(at)).unwrap_or(""));
            // ogr takes 60 for leap seconds
            if seconds >= 61.0 {
                return None;
            }
            parsed.second = seconds as f32;
            if rest(at).starts_with(b"59.9") && parsed.second == 60.0 {
                parsed.second = 59.999;
            }
            at += 2;
            if byte(at) == b'.' {
                at += 1;
                at += rest(at)
                    .iter()
                    .take_while(|byte| byte.is_ascii_digit())
                    .count();
            }
            if byte(at) == b'Z' {
                parsed.time_zone = 100;
            }
        }
        got_something = true;
    } else if got_something && byte(at) != 0 {
        return None;
    }
    if !got_something {
        return None;
    }
    at += rest(at).iter().take_while(|byte| **byte == b' ').count();
    if !matches!(byte(at), b'-' | b'+') {
        return Some(parsed);
    }
    let zone = rest(at);
    let negative = zone[0] == b'-';
    let quarter_hours = |hours: i64, minutes: i64| {
        let flag = 100 + hours * 4 + minutes / 15;
        if negative { 200 - flag } else { flag }
    };
    let flag = if zone.len() <= 3 {
        Some(100 + leading_atoi(zone) * 4)
    } else if zone[3] == b':' && leading_atoi(&zone[4..]) % 15 == 0 {
        Some(quarter_hours(
            leading_atoi(&zone[1..]),
            leading_atoi(&zone[4..]),
        ))
    } else if zone[3].is_ascii_digit()
        && zone.get(4).is_some_and(u8::is_ascii_digit)
        && leading_atoi(&zone[3..]) % 15 == 0
    {
        Some(quarter_hours(
            leading_atoi(&zone[1..3]),
            leading_atoi(&zone[3..]),
        ))
    } else if zone[3].is_ascii_digit() && zone.len() == 4 && leading_atoi(&zone[2..]) % 15 == 0 {
        Some(quarter_hours(
            leading_atoi(&zone[1..2]),
            leading_atoi(&zone[2..]),
        ))
    } else {
        None
    };
    if let Some(flag) = flag {
        // ogr keeps the time zone in one byte
        parsed.time_zone = flag as u8;
    }
    Some(parsed)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DateKind {
    Date,
    Time,
    DateTime,
}

impl OgrDateTime {
    pub(crate) fn utc(
        year: i32,
        month: u8,
        day: u8,
        hour: u8,
        minute: u8,
        second: f32,
    ) -> OgrDateTime {
        OgrDateTime {
            year,
            month,
            day,
            hour,
            minute,
            second,
            // ogr's time zone flag 100 is utc
            time_zone: 100,
        }
    }

    pub(crate) fn iso_text(&self, kind: DateKind) -> String {
        let milliseconds = (f64::from(self.second) * 1000.0).round() as u32;
        let mut clock = format!(
            "{:02}:{:02}:{:02}",
            self.hour,
            self.minute,
            milliseconds / 1000
        );
        if !milliseconds.is_multiple_of(1000) {
            clock.push_str(&format!(".{:03}", milliseconds % 1000));
        }
        let date = format!("{:04}-{:02}-{:02}", self.year, self.month, self.day);
        let zone = match self.time_zone {
            0 | 1 => String::new(),
            100 => "Z".to_string(),
            flag => {
                let minutes = (i32::from(flag) - 100) * 15;
                let sign = if minutes < 0 { '-' } else { '+' };
                format!("{sign}{:02}:{:02}", minutes.abs() / 60, minutes.abs() % 60)
            }
        };
        match kind {
            DateKind::Date => date,
            DateKind::Time => clock,
            DateKind::DateTime => format!("{date}T{clock}{zone}"),
        }
    }
}

pub(crate) fn printf_g(value: f64, precision: usize) -> String {
    if value == 0.0 || !value.is_finite() {
        return match value {
            v if v.is_nan() => "nan".into(),
            v if v == f64::INFINITY => "inf".into(),
            v if v == f64::NEG_INFINITY => "-inf".into(),
            v if v.is_sign_negative() => "-0".into(),
            _ => "0".into(),
        };
    }
    let scientific = format!("{value:.*e}", precision - 1);
    let (mantissa, exponent) = scientific.split_once('e').expect("rust writes an exponent");
    let exponent: i32 = exponent.parse().expect("rust writes an integer exponent");
    let trim = |digits: String| match digits.contains('.') {
        true => digits
            .trim_end_matches('0')
            .trim_end_matches('.')
            .to_string(),
        false => digits,
    };
    let precision = i32::try_from(precision).expect("printf precisions are small");
    if !(-4..precision).contains(&exponent) {
        let sign = if exponent < 0 { '-' } else { '+' };
        return format!("{}e{sign}{:02}", trim(mantissa.to_string()), exponent.abs());
    }
    let decimals =
        usize::try_from(precision - 1 - exponent).expect("the exponent is below the precision");
    trim(format!("{value:.decimals$}"))
}

pub(crate) fn json_real(value: f64) -> Value {
    Number::from_f64(value).map_or(Value::Null, Value::Number)
}

fn json_list(text: &str) -> Option<Vec<Json>> {
    // ogr's SetField reads text in brackets that json-c parses as a json list
    if !(text.starts_with('[') && text.ends_with(']')) {
        return None;
    }
    serde_json::from_str::<Json>(text)
        .ok()?
        .items()
        .map(<[Json]>::to_vec)
}

fn counted_list(text: &str) -> Option<Vec<&str>> {
    // ogr's (count:item,item) form, split on its punctuation with empty pieces dropped, kept where the count matches
    let pieces: Vec<&str> = text
        .split([',', ':', '(', ')'])
        .filter(|piece| !piece.is_empty())
        .collect();
    let (count, items) = pieces.split_first()?;
    (usize::try_from(ogr_integer(count)).ok()? == items.len()).then(|| items.to_vec())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ListKind {
    Integer,
    Integer64,
    Real,
    String,
}

pub(crate) fn ogr_list_from_text(kind: ListKind, text: &str) -> Value {
    match kind {
        ListKind::String => string_list(text),
        _ => number_list(kind, text),
    }
}

fn number_list(kind: ListKind, text: &str) -> Value {
    // ogr's SetField from text on an integer, integer64 or real list field, which sets no empty list
    let numbers: Vec<Value> = match json_list(text) {
        Some(items) => items
            .iter()
            .map(|item| match kind {
                ListKind::Integer => Value::from(item.get_int()),
                ListKind::Integer64 => Value::from(item.get_int64()),
                _ => json_real(item.get_double()),
            })
            .collect(),
        None if text.starts_with('(') && text.contains(':') => counted_list(text)
            .unwrap_or_default()
            .into_iter()
            .map(|item| match kind {
                ListKind::Integer => Value::from(ogr_integer(item)),
                ListKind::Integer64 => Value::from(gdal_atoll(item)),
                _ => json_real(gdal_atof(item)),
            })
            .collect(),
        None => Vec::new(),
    };
    match numbers.is_empty() {
        true => Value::Null,
        false => Value::Array(numbers),
    }
}

fn string_list(text: &str) -> Value {
    // ogr's SetField from text on a string list field
    if text.is_empty() {
        return Value::Null;
    }
    let strings = |items: Vec<String>| Value::Array(items.into_iter().map(Value::String).collect());
    if text.starts_with('(') && text.contains(':') && text.ends_with(')') {
        return counted_list(text).map_or(Value::Null, |items| {
            strings(items.into_iter().map(str::to_string).collect())
        });
    }
    match json_list(text) {
        // json-c holds a json null as no item, which ogr reads as empty text
        Some(items) => strings(
            items
                .iter()
                .map(|item| match item {
                    Json::Null => String::new(),
                    item => item.get_string(),
                })
                .collect(),
        ),
        None => strings(vec![text.to_string()]),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn printf_g_matches_c() {
        assert_eq!(printf_g(0.1, 16), "0.1");
        assert_eq!(printf_g(1.0 / 3.0, 16), "0.3333333333333333");
        assert_eq!(printf_g(1e16, 16), "1e+16");
        assert_eq!(printf_g(123456789.5, 16), "123456789.5");
        assert_eq!(printf_g(0.00001234, 16), "1.234e-05");
        assert_eq!(printf_g(-2.5, 16), "-2.5");
        assert_eq!(printf_g(0.0001, 6), "0.0001");
        assert_eq!(printf_g(1.0 / 3.0, 6), "0.333333");
        assert_eq!(printf_g(1e-5, 6), "1e-05");
        assert_eq!(printf_g(1234567.0, 6), "1.23457e+06");
        assert_eq!(printf_g(999999.5, 6), "1e+06");
    }
}
