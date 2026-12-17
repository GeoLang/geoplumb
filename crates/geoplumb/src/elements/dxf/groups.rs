use std::borrow::Cow;
use std::fmt;

use super::super::ogr_text::{gdal_atoll, gdal_strtod, next_line};

const BINARY_SENTINEL: &[u8] = b"AutoCAD Binary DXF\r\n\x1a\0";
const COMMENT: i32 = 999;
const EMBEDDED_OBJECT: i32 = 101;

#[derive(Debug, Clone, Copy)]
pub(super) enum Position {
    Line(usize),
    Byte(usize),
}

impl fmt::Display for Position {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Position::Line(line) => write!(formatter, "line {line}"),
            Position::Byte(byte) => write!(formatter, "byte {byte}"),
        }
    }
}

#[derive(Debug, Clone)]
pub(super) struct Group<'a> {
    pub code: i32,
    pub value: Cow<'a, [u8]>,
    pub position: Position,
}

impl Group<'_> {
    pub(super) fn error(&self, problem: &str) -> String {
        format!(
            "{}: group {} value {:?} {problem}",
            self.position,
            self.code,
            String::from_utf8_lossy(&self.value)
        )
    }

    pub(super) fn real(&self) -> Result<f64, String> {
        let text = std::str::from_utf8(&self.value).map_err(|_| self.error("is not a number"))?;
        let (value, rest) = gdal_strtod(text);
        if text.trim().is_empty() || !rest.trim().is_empty() || !value.is_finite() {
            return Err(self.error("is not a number"));
        }
        Ok(value)
    }

    pub(super) fn integer(&self) -> Result<i64, String> {
        let text = std::str::from_utf8(&self.value).map_err(|_| self.error("is not an integer"))?;
        let digits = text.trim().trim_start_matches(['+', '-']);
        if !digits.starts_with(|first: char| first.is_ascii_digit()) {
            return Err(self.error("is not an integer"));
        }
        Ok(gdal_atoll(text))
    }

    pub(super) fn count(&self) -> Result<usize, String> {
        usize::try_from(self.integer()?).map_err(|_| self.error("is not a count"))
    }

    pub(super) fn keyword(&self) -> String {
        String::from_utf8_lossy(self.value.trim_ascii()).to_ascii_uppercase()
    }

    pub(super) fn set_axis(&self, point: &mut [f64; 3]) -> Result<(), String> {
        point[axis_of(self.code)] = self.real()?;
        Ok(())
    }
}

fn axis_of(coordinate_code: i32) -> usize {
    // dxf writes a point's x, y and z ten codes apart, such as 11, 21 and 31
    (coordinate_code / 10 % 10 - 1) as usize
}

#[derive(Debug)]
pub(super) struct Entity<'a> {
    pub kind: String,
    pub position: Position,
    pub groups: Vec<Group<'a>>,
    pub children: Vec<Entity<'a>>,
}

impl Entity<'_> {
    pub(super) fn error(&self, problem: impl fmt::Display) -> String {
        format!("{}: {} {problem}", self.position, self.kind)
    }
}

pub(super) struct GroupCursor<'e, 'a> {
    entity: &'e Entity<'a>,
    at: usize,
}

impl<'e, 'a> GroupCursor<'e, 'a> {
    pub(super) fn new(entity: &'e Entity<'a>) -> Self {
        GroupCursor { entity, at: 0 }
    }

    pub(super) fn peek_code(&self) -> Option<i32> {
        self.entity.groups.get(self.at).map(|group| group.code)
    }

    pub(super) fn code_after_next(&self) -> Option<i32> {
        self.entity.groups.get(self.at + 1).map(|group| group.code)
    }

    pub(super) fn next(&mut self) -> Option<&'e Group<'a>> {
        let group = self.entity.groups.get(self.at)?;
        self.at += 1;
        Some(group)
    }

    pub(super) fn next_if(&mut self, code: i32) -> Option<&'e Group<'a>> {
        if self.peek_code() != Some(code) {
            return None;
        }
        self.next()
    }

    pub(super) fn next_unless(&mut self, code: i32) -> Option<&'e Group<'a>> {
        if self.peek_code() == Some(code) {
            return None;
        }
        self.next()
    }

    pub(super) fn expect(&mut self, code: i32) -> Result<&'e Group<'a>, String> {
        match self.next() {
            Some(group) if group.code == code => Ok(group),
            Some(group) => Err(group.error(&format!(
                "stands where {} needs group {code}",
                self.entity.kind
            ))),
            None => Err(self
                .entity
                .error(format_args!("ends where it needs group {code}"))),
        }
    }

    pub(super) fn next_any(&mut self) -> Result<&'e Group<'a>, String> {
        self.next()
            .ok_or_else(|| self.entity.error("ends inside a list"))
    }
}

enum GroupReader<'a> {
    Text {
        bytes: &'a [u8],
        at: usize,
        lines_read: usize,
    },
    Binary {
        bytes: &'a [u8],
        at: usize,
        one_byte_codes: bool,
    },
}

impl<'a> GroupReader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        if let Some(groups) = bytes.strip_prefix(BINARY_SENTINEL) {
            return GroupReader::Binary {
                bytes,
                at: BINARY_SENTINEL.len(),
                // autocad r12 writes a binary dxf's group codes in one byte, later releases in two
                one_byte_codes: groups.starts_with(b"\0SECTION"),
            };
        }
        GroupReader::Text {
            bytes: bytes.strip_prefix(b"\xef\xbb\xbf").unwrap_or(bytes),
            at: 0,
            lines_read: 0,
        }
    }

    fn next_group(&mut self) -> Result<Option<Group<'a>>, String> {
        loop {
            let group = match self {
                GroupReader::Text {
                    bytes,
                    at,
                    lines_read,
                } => next_text_group(bytes, at, lines_read)?,
                GroupReader::Binary {
                    bytes,
                    at,
                    one_byte_codes,
                } => next_binary_group(bytes, at, *one_byte_codes)?,
            };
            if group.as_ref().is_none_or(|group| group.code != COMMENT) {
                return Ok(group);
            }
        }
    }
}

fn next_text_group<'a>(
    bytes: &'a [u8],
    at: &mut usize,
    lines_read: &mut usize,
) -> Result<Option<Group<'a>>, String> {
    let Some(code_line) = next_line(bytes, at) else {
        return Ok(None);
    };
    *lines_read += 1;
    let position = Position::Line(*lines_read);
    if code_line.trim_ascii().is_empty() && bytes[*at..].trim_ascii().is_empty() {
        return Ok(None);
    }
    let code = std::str::from_utf8(code_line)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .ok_or_else(|| {
            format!(
                "{position}: {:?} is not a group code",
                String::from_utf8_lossy(code_line)
            )
        })?;
    let value = next_line(bytes, at)
        .ok_or_else(|| format!("{position}: the file ends at group code {code}"))?;
    *lines_read += 1;
    Ok(Some(Group {
        code,
        value: Cow::Borrowed(value),
        position,
    }))
}

fn next_binary_group<'a>(
    bytes: &'a [u8],
    at: &mut usize,
    one_byte_codes: bool,
) -> Result<Option<Group<'a>>, String> {
    let start = *at;
    if start == bytes.len() {
        return Ok(None);
    }
    let mut take = |count: usize| {
        let taken = bytes
            .get(*at..*at + count)
            .ok_or_else(|| format!("byte {start}: the file ends inside a group"))?;
        *at += count;
        Ok::<&'a [u8], String>(taken)
    };
    // autocad r12 writes 255 before a group code of two bytes
    let code = match one_byte_codes {
        true => match take(1)?[0] {
            255 => little_endian(take(2)?),
            code => i64::from(code),
        },
        false => little_endian(take(2)?),
    } as i32;
    // the value types by group code are the ones gdal's OGRDXFReaderBinary reads
    let value = match code {
        290..300 => take(1)?[0].to_string().into_bytes(),
        60..80 | 170..180 | 270..290 | 370..390 | 400..410 | 1060..1071 => {
            little_endian(take(2)?).to_string().into_bytes()
        }
        90..100 | 420..430 | 440..460 | 1071 => little_endian(take(4)?).to_string().into_bytes(),
        160..170 => little_endian(take(8)?).to_string().into_bytes(),
        10..60 | 110..150 | 210..240 | 460..470 | 1010..1060 => {
            let value = f64::from_bits(little_endian(take(8)?) as u64);
            value.to_string().into_bytes()
        }
        310..320 | 1004 => {
            let length = take(1)?[0];
            take(usize::from(length))?;
            Vec::new()
        }
        _ => {
            let length = bytes[*at..]
                .iter()
                .position(|&byte| byte == 0)
                .ok_or_else(|| format!("byte {start}: the file ends inside a text"))?;
            let text = &bytes[*at..*at + length];
            *at += length + 1;
            return Ok(Some(Group {
                code,
                value: Cow::Borrowed(text),
                position: Position::Byte(start),
            }));
        }
    };
    Ok(Some(Group {
        code,
        value: Cow::Owned(value),
        position: Position::Byte(start),
    }))
}

fn little_endian(bytes: &[u8]) -> i64 {
    let (&last, rest) = bytes
        .split_last()
        .expect("a binary dxf number has at least one byte");
    rest.iter()
        .rev()
        .fold(i64::from(last as i8), |value, &byte| {
            value << 8 | i64::from(byte)
        })
}

pub(super) struct EntityReader<'a> {
    groups: GroupReader<'a>,
    next_start: Option<Group<'a>>,
}

impl<'a> EntityReader<'a> {
    pub(super) fn new(bytes: &'a [u8]) -> Result<Self, String> {
        let mut groups = GroupReader::new(bytes);
        let next_start = groups.next_group()?;
        match &next_start {
            Some(start) if start.code == 0 && start.keyword() == "SECTION" => {
                Ok(EntityReader { groups, next_start })
            }
            _ => Err("the file does not start with a dxf SECTION".to_string()),
        }
    }

    pub(super) fn next_entity(&mut self) -> Result<Option<Entity<'a>>, String> {
        let Some(mut entity) = self.next_without_children()? else {
            return Ok(None);
        };
        let child_kind = match entity.kind.as_str() {
            "POLYLINE" => "VERTEX",
            "INSERT" => "ATTRIB",
            _ => return Ok(Some(entity)),
        };
        while self.next_is(child_kind) {
            entity.children.extend(self.next_without_children()?);
        }
        if self.next_is("SEQEND") {
            self.next_without_children()?;
        }
        Ok(Some(entity))
    }

    fn next_is(&self, kind: &str) -> bool {
        self.next_start
            .as_ref()
            .is_some_and(|start| start.keyword() == kind)
    }

    fn next_without_children(&mut self) -> Result<Option<Entity<'a>>, String> {
        let Some(start) = self.next_start.take() else {
            return Ok(None);
        };
        let mut groups = Vec::new();
        let mut in_embedded_object = false;
        while let Some(group) = self.groups.next_group()? {
            if group.code == 0 {
                self.next_start = Some(group);
                break;
            }
            // an embedded object's groups reuse the codes of the entity before it
            in_embedded_object |= group.code == EMBEDDED_OBJECT;
            if !in_embedded_object {
                groups.push(group);
            }
        }
        Ok(Some(Entity {
            kind: start.keyword(),
            position: start.position,
            groups,
            children: Vec::new(),
        }))
    }
}
