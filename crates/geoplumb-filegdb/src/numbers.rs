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

pub fn gdal_strtod(text: &str) -> (f64, &str) {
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

pub fn gdal_atof(text: &str) -> f64 {
    gdal_strtod(text).0
}

pub fn c_strtoll(text: &str) -> i64 {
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

pub fn gdal_atoll(text: &str) -> i64 {
    // gdal's CPLAtoGIntBig
    c_strtoll(text)
}
