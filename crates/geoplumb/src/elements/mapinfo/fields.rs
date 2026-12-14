use encoding_rs::{DecoderResult, Encoding};
use oem_cp::code_table::{
    DECODING_TABLE_CP437, DECODING_TABLE_CP850, DECODING_TABLE_CP852, DECODING_TABLE_CP855,
    DECODING_TABLE_CP857, DECODING_TABLE_CP860, DECODING_TABLE_CP861, DECODING_TABLE_CP863,
    DECODING_TABLE_CP864, DECODING_TABLE_CP865, DECODING_TABLE_CP869,
};
use oem_cp::code_table_type::TableType;
use serde_json::Value;

use super::super::ogr_text::{DateKind, OgrDateTime};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum MapInfoFieldType {
    Char,
    Integer,
    SmallInt,
    LargeInt,
    Decimal,
    Float,
    Date,
    Time,
    DateTime,
    Logical,
}

// gdal's mitab field type keywords, each with the token count a field line needs to name it
const FIELD_TYPE_KEYWORDS: [(&str, usize, MapInfoFieldType); 10] = [
    ("char", 3, MapInfoFieldType::Char),
    ("integer", 2, MapInfoFieldType::Integer),
    ("smallint", 2, MapInfoFieldType::SmallInt),
    ("largeint", 2, MapInfoFieldType::LargeInt),
    ("decimal", 4, MapInfoFieldType::Decimal),
    ("float", 2, MapInfoFieldType::Float),
    ("date", 2, MapInfoFieldType::Date),
    ("time", 2, MapInfoFieldType::Time),
    ("datetime", 2, MapInfoFieldType::DateTime),
    ("logical", 2, MapInfoFieldType::Logical),
];

impl MapInfoFieldType {
    pub(super) fn from_tokens<T: AsRef<[u8]>>(tokens: &[T]) -> Option<MapInfoFieldType> {
        let keyword = tokens.get(1)?.as_ref();
        FIELD_TYPE_KEYWORDS
            .iter()
            .find(|(name, minimum_tokens, _)| {
                tokens.len() >= *minimum_tokens && keyword.eq_ignore_ascii_case(name.as_bytes())
            })
            .map(|(_, _, field_type)| *field_type)
    }

    pub(super) fn ogr_name(self) -> &'static str {
        match self {
            MapInfoFieldType::Char => "String",
            MapInfoFieldType::Integer | MapInfoFieldType::SmallInt => "Integer",
            MapInfoFieldType::LargeInt => "Integer64",
            MapInfoFieldType::Decimal | MapInfoFieldType::Float => "Real",
            MapInfoFieldType::Date => "Date",
            MapInfoFieldType::Time => "Time",
            MapInfoFieldType::DateTime => "DateTime",
            MapInfoFieldType::Logical => "Integer(Boolean)",
        }
    }
}

pub(super) struct MapInfoField {
    pub name: String,
    pub field_type: MapInfoFieldType,
}

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DateParts {
    pub year: i32,
    pub month: i32,
    pub day: i32,
    pub hour: i32,
    pub minute: i32,
    pub second: i32,
    pub millisecond: i32,
}

impl DateParts {
    pub(super) fn value(&self, kind: DateKind) -> Value {
        // ogr's SetField leaves a date field unset when its year does not fit 16 bits
        if i16::try_from(self.year).is_err() {
            return Value::Null;
        }
        // ogr keeps the other parts in one byte each
        let date = OgrDateTime {
            year: self.year,
            month: self.month as u8,
            day: self.day as u8,
            hour: self.hour as u8,
            minute: self.minute as u8,
            second: self.second as f32 + self.millisecond as f32 / 1000.0,
            // ogr's time zone flag 0 is an unknown zone, which prints no zone
            time_zone: 0,
        };
        Value::String(date.iso_text(kind))
    }
}

pub(super) enum TextEncoding {
    Undeclared,
    Latin1,
    Iso8859_9,
    Encoding(&'static Encoding),
    WindowsCodePage(&'static Encoding),
    DosCodePage(TableType),
}

// gdal's IMapInfoFile::CharsetToEncoding table, with the decoder for each iconv encoding it names
static CHARSET_ENCODINGS: [(&str, TextEncoding); 37] = [
    ("Neutral", TextEncoding::Undeclared),
    ("ISO8859_1", TextEncoding::Latin1),
    ("ISO8859_2", TextEncoding::Encoding(encoding_rs::ISO_8859_2)),
    ("ISO8859_3", TextEncoding::Encoding(encoding_rs::ISO_8859_3)),
    ("ISO8859_4", TextEncoding::Encoding(encoding_rs::ISO_8859_4)),
    ("ISO8859_5", TextEncoding::Encoding(encoding_rs::ISO_8859_5)),
    ("ISO8859_6", TextEncoding::Encoding(encoding_rs::ISO_8859_6)),
    ("ISO8859_7", TextEncoding::Encoding(encoding_rs::ISO_8859_7)),
    ("ISO8859_8", TextEncoding::Encoding(encoding_rs::ISO_8859_8)),
    ("ISO8859_9", TextEncoding::Iso8859_9),
    (
        "PackedEUCJapaese",
        TextEncoding::Encoding(encoding_rs::EUC_JP),
    ),
    (
        "WindowsLatin1",
        TextEncoding::WindowsCodePage(encoding_rs::WINDOWS_1252),
    ),
    (
        "WindowsLatin2",
        TextEncoding::WindowsCodePage(encoding_rs::WINDOWS_1250),
    ),
    (
        "WindowsArabic",
        TextEncoding::WindowsCodePage(encoding_rs::WINDOWS_1256),
    ),
    (
        "WindowsCyrillic",
        TextEncoding::WindowsCodePage(encoding_rs::WINDOWS_1251),
    ),
    (
        "WindowsBalticRim",
        TextEncoding::WindowsCodePage(encoding_rs::WINDOWS_1257),
    ),
    (
        "WindowsGreek",
        TextEncoding::WindowsCodePage(encoding_rs::WINDOWS_1253),
    ),
    (
        "WindowsHebrew",
        TextEncoding::WindowsCodePage(encoding_rs::WINDOWS_1255),
    ),
    (
        "WindowsTurkish",
        TextEncoding::WindowsCodePage(encoding_rs::WINDOWS_1254),
    ),
    (
        "WindowsTradChinese",
        TextEncoding::Encoding(encoding_rs::BIG5),
    ),
    (
        "WindowsSimpChinese",
        TextEncoding::Encoding(encoding_rs::GBK),
    ),
    (
        "WindowsJapanese",
        TextEncoding::Encoding(encoding_rs::SHIFT_JIS),
    ),
    ("WindowsKorean", TextEncoding::Encoding(encoding_rs::EUC_KR)),
    (
        "CodePage437",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP437)),
    ),
    (
        "CodePage850",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP850)),
    ),
    (
        "CodePage852",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP852)),
    ),
    (
        "CodePage855",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP855)),
    ),
    (
        "CodePage857",
        TextEncoding::DosCodePage(TableType::Incomplete(&DECODING_TABLE_CP857)),
    ),
    (
        "CodePage860",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP860)),
    ),
    (
        "CodePage861",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP861)),
    ),
    (
        "CodePage863",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP863)),
    ),
    (
        "CodePage864",
        TextEncoding::DosCodePage(TableType::Incomplete(&DECODING_TABLE_CP864)),
    ),
    (
        "CodePage865",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP865)),
    ),
    (
        "CodePage869",
        TextEncoding::DosCodePage(TableType::Complete(&DECODING_TABLE_CP869)),
    ),
    ("LICS", TextEncoding::Undeclared),
    ("LMBCS", TextEncoding::Undeclared),
    ("UTF-8", TextEncoding::Undeclared),
];

pub(super) fn charset_encoding(charset: &[u8]) -> &'static TextEncoding {
    // gdal's mitab recodes nothing for a charset its table lacks
    CHARSET_ENCODINGS
        .iter()
        .find(|(name, _)| charset.eq_ignore_ascii_case(name.as_bytes()))
        .map_or(&TextEncoding::Undeclared, |(_, encoding)| encoding)
}

// iso-8859-9 is latin-1 with six turkish letters in place of icelandic ones
const ISO_8859_9_LETTERS: [(u8, char); 6] = [
    (0xd0, 'Ğ'),
    (0xdd, 'İ'),
    (0xde, 'Ş'),
    (0xf0, 'ğ'),
    (0xfd, 'ı'),
    (0xfe, 'ş'),
];

impl TextEncoding {
    pub(super) fn decode(&self, bytes: &[u8]) -> String {
        match self {
            // gdal passes these bytes through unrecoded, here invalid utf-8 becomes U+FFFD
            TextEncoding::Undeclared => String::from_utf8_lossy(bytes).into_owned(),
            TextEncoding::Latin1 => bytes.iter().map(|&byte| char::from(byte)).collect(),
            TextEncoding::Iso8859_9 => bytes
                .iter()
                .map(|&byte| {
                    ISO_8859_9_LETTERS
                        .iter()
                        .find(|(code, _)| *code == byte)
                        .map_or(char::from(byte), |(_, letter)| *letter)
                })
                .collect(),
            TextEncoding::Encoding(encoding) => decode_skipping_malformed(encoding, bytes),
            // encoding_rs gives the bytes a windows code page leaves undefined as c1 controls, which iconv skips
            TextEncoding::WindowsCodePage(encoding) => decode_skipping_malformed(encoding, bytes)
                .chars()
                .filter(|letter| !('\u{80}'..='\u{9f}').contains(letter))
                .collect(),
            // oem_cp gives some bytes iconv leaves undefined as c1 controls, iconv skips them all
            TextEncoding::DosCodePage(table) => bytes
                .iter()
                .filter_map(|&byte| match byte {
                    0..0x80 => Some(char::from(byte)),
                    _ => table.decode_char_checked(byte),
                })
                .filter(|letter| !('\u{80}'..='\u{9f}').contains(letter))
                .collect(),
        }
    }
}

fn decode_skipping_malformed(encoding: &'static Encoding, bytes: &[u8]) -> String {
    // iconv skips the first byte of a malformed sequence and decodes on from the next byte
    let mut text = String::new();
    let mut rest = bytes;
    let mut decoder = encoding.new_decoder_without_bom_handling();
    loop {
        let needed = decoder
            .max_utf8_buffer_length_without_replacement(rest.len())
            .expect("a field value is far below usize::MAX bytes");
        text.reserve(needed);
        let (result, read) = decoder.decode_to_string_without_replacement(rest, &mut text, true);
        match result {
            DecoderResult::InputEmpty => return text,
            DecoderResult::OutputFull => rest = &rest[read..],
            DecoderResult::Malformed(malformed, unread) => {
                let start = read - usize::from(malformed) - usize::from(unread);
                rest = &rest[start + 1..];
                decoder = encoding.new_decoder_without_bom_handling();
            }
        }
    }
}
