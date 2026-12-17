use encoding_rs::Encoding;

pub(super) struct TextDecoder {
    utf8_release: bool,
    code_page: String,
    encoding: Option<&'static Encoding>,
}

impl TextDecoder {
    pub(super) fn new(release: &str, code_page: &str) -> TextDecoder {
        let label = match code_page.strip_prefix("ANSI_") {
            Some("932") => "shift_jis".to_string(),
            Some("936") => "gbk".to_string(),
            Some("949") => "euc-kr".to_string(),
            Some("950") => "big5".to_string(),
            Some(number) => format!("windows-{number}"),
            None => code_page.to_string(),
        };
        TextDecoder {
            // autocad writes utf-8 from release AC1021 on, and leaves $DWGCODEPAGE at the windows code page
            utf8_release: release
                .strip_prefix("AC")
                .and_then(|number| number.parse::<u32>().ok())
                .is_some_and(|number| number >= 1021),
            code_page: code_page.to_string(),
            encoding: Encoding::for_label(label.as_bytes()),
        }
    }

    pub(super) fn decode(&self, bytes: &[u8]) -> Result<String, String> {
        if (self.utf8_release || bytes.is_ascii())
            && let Ok(text) = std::str::from_utf8(bytes)
        {
            return Ok(decode_unicode_escapes(text));
        }
        let encoding = self.encoding.ok_or_else(|| {
            format!(
                "$DWGCODEPAGE is {}, which geoplumb does not decode",
                self.code_page
            )
        })?;
        Ok(decode_unicode_escapes(
            &encoding.decode_without_bom_handling(bytes).0,
        ))
    }
}

fn decode_unicode_escapes(text: &str) -> String {
    // autocad writes a character its code page lacks as \U+ and four hex digits, in any text value
    let mut parts = text.split("\\U+");
    let mut decoded = parts.next().unwrap_or_default().to_string();
    let mut units = Vec::new();
    for part in parts {
        let unit = part
            .get(..4)
            .filter(|hex| hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .and_then(|hex| u16::from_str_radix(hex, 16).ok());
        units.extend(unit);
        let rest = match unit {
            Some(_) => &part[4..],
            None => part,
        };
        if unit.is_none() || !rest.is_empty() {
            decoded += &String::from_utf16_lossy(&std::mem::take(&mut units));
        }
        if unit.is_none() {
            decoded += "\\U+";
        }
        decoded += rest;
    }
    decoded + &String::from_utf16_lossy(&units)
}

pub(super) fn plain_text(text: &str) -> String {
    // dxf TEXT marks underlined, overlined and struck out runs with these
    unescape(text, &["%%u", "%%o", "%%k"])
}

pub(super) fn plain_mtext(text: &str) -> String {
    without_formatting(&unescape(text, &[]))
}

const SYMBOLS: [(&str, char); 3] = [("%%c", '\u{2300}'), ("%%d", '°'), ("%%p", '±')];

fn strip_prefix_ignoring_case<'t>(text: &'t str, prefix: &str) -> Option<&'t str> {
    text.get(..prefix.len())
        .filter(|start| start.eq_ignore_ascii_case(prefix))
        .map(|start| &text[start.len()..])
}

fn unescape(text: &str, dropped_markers: &[&str]) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let symbol = SYMBOLS.iter().find_map(|(escape, symbol)| {
            strip_prefix_ignoring_case(rest, escape).map(|after| (*symbol, after))
        });
        let marker = dropped_markers
            .iter()
            .find_map(|marker| strip_prefix_ignoring_case(rest, marker));
        if let Some((symbol, after)) = symbol {
            plain.push(symbol);
            rest = after;
        } else if let Some(after) = marker {
            rest = after;
        } else if let Some((character, after)) = caret_escape(rest) {
            plain.push(character);
            rest = after;
        } else {
            plain.push(first);
            rest = &rest[first.len_utf8()..];
        }
    }
    plain
}

fn caret_escape(text: &str) -> Option<(char, &str)> {
    let escaped = text.strip_prefix('^')?.bytes().next()?;
    let character = match escaped.to_ascii_uppercase() {
        b' ' => '^',
        control @ 0x40..0x60 => char::from(control ^ 0x40),
        _ => return None,
    };
    Some((character, &text[2..]))
}

fn without_formatting(text: &str) -> String {
    let mut plain = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        rest = &rest[first.len_utf8()..];
        match first {
            '{' | '}' => continue,
            '\\' => {}
            _ => {
                plain.push(first);
                continue;
            }
        }
        let Some(code) = rest.chars().next() else {
            break;
        };
        let after_code = &rest[code.len_utf8()..];
        match code {
            'P' => plain.push('\n'),
            '~' => plain.push(' '),
            '\\' | '{' | '}' => plain.push(code),
            'K' | 'k' | 'L' | 'l' | 'O' | 'o' => {}
            // these take an argument that ends at a semicolon
            'W' | 'T' | 'A' | 'H' | 'F' | 'f' | 'C' | 'c' | 'Q' | 'p' => {
                rest = after_code.split_once(';').map_or("", |(_, after)| after);
                continue;
            }
            'S' => {
                rest = push_stacked_text(after_code, &mut plain);
                continue;
            }
            _ => {
                plain.push('\\');
                continue;
            }
        }
        rest = after_code;
    }
    plain
}

fn push_stacked_text<'t>(text: &'t str, plain: &mut String) -> &'t str {
    let mut characters = text.char_indices();
    while let Some((at, character)) = characters.next() {
        match character {
            ';' => return &text[at + 1..],
            '\\' => match characters.next() {
                Some((_, escaped @ ('^' | '/' | '#' | '~' | ';'))) => plain.push(escaped),
                Some((_, other)) => plain.extend(['\\', other]),
                None => plain.push('\\'),
            },
            // gdal drops the fraction bar, which turns 3/4 into 34
            '/' | '#' => plain.push('/'),
            '^' | '~' => {}
            _ => plain.push(character),
        }
    }
    ""
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn text_before_release_ac1021_decodes_by_its_code_page() {
        let decoder = TextDecoder::new("AC1015", "ANSI_1251");
        assert_eq!(decoder.decode(b"\xc4\xee\xec").unwrap(), "Дом");
        let decoder = TextDecoder::new("AC2.10", "ANSI_1252");
        assert_eq!(decoder.decode(b"\x80 100").unwrap(), "€ 100");
        assert_eq!(decoder.decode(b"\xc3\xa9").unwrap(), "Ã©");
    }

    #[test]
    fn text_from_release_ac1021_on_decodes_as_utf8() {
        let decoder = TextDecoder::new("AC1032", "ANSI_1252");
        assert_eq!(decoder.decode("éven".as_bytes()).unwrap(), "éven");
        assert_eq!(decoder.decode(b"\xe9ven").unwrap(), "éven");
    }

    #[test]
    fn an_unknown_code_page_fails_on_text_outside_ascii() {
        let decoder = TextDecoder::new("AC1015", "dos850");
        assert_eq!(decoder.decode(b"walls").unwrap(), "walls");
        assert!(decoder.decode(b"\x82").unwrap_err().contains("dos850"));
    }

    #[test]
    fn unicode_escapes_decode_with_their_surrogate_pairs() {
        let decoder = TextDecoder::new("AC1015", "ANSI_1252");
        assert_eq!(
            decoder.decode(b"a\\U+00e9\\U+D83D\\U+DE00b\\U+12").unwrap(),
            "aé\u{1f600}b\\U+12"
        );
    }

    #[test]
    fn text_symbols_and_carets_unescape() {
        assert_eq!(
            plain_text("%%uCorps%%U 45%%d %%C12"),
            "Corps 45° \u{2300}12"
        );
        assert_eq!(plain_text("a^Ib^ c x^2"), "a\tb^c x^2");
    }

    #[test]
    fn mtext_keeps_its_text_without_the_formatting() {
        assert_eq!(
            plain_mtext("\\A1;{\\fArial|b0;Pump}\\Pno\\~4 \\Lup\\l \\{a\\}"),
            "Pump\nno 4 up {a}"
        );
        assert_eq!(plain_mtext("\\S3/4; inch"), "3/4 inch");
        assert_eq!(plain_mtext("+\\S0.1^ -0.2;mm"), "+0.1-0.2mm");
    }
}
