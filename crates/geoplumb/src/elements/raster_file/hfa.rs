use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::path::Path;

use terrano_core::{Complex, Nodata, SampleFormat, TypedBand};

use super::{DecodedFile, cell_count, cell_sides, decoded_sample, reserved_values, typed_band};
use crate::bands::Cell;
use crate::caps::{Crs, gdal_type_name};
use crate::elements::square_grid::served_grid;

pub(super) const HEADER_TAG: &[u8] = b"EHFA_HEADER_TAG";

// gdal's HFADictionary::FindType falls back to these when a file's dictionary lacks the type
const DEFAULT_DEFINITIONS: [&str; 7] = [
    "{1:dwidth,1:dheight,}Eprj_Size,",
    "{1:dx,1:dy,}Eprj_Coordinate,",
    "{0:pcproName,1:*oEprj_Coordinate,upperLeftCenter,1:*oEprj_Coordinate,lowerRightCenter,1:*oEprj_Size,pixelSize,0:pcunits,}Eprj_MapInfo,",
    "{1:*bvalueBD,}Eimg_NonInitializedValue,",
    "{1:e2:EPRJ_INTERNAL,EPRJ_EXTERNAL,proType,1:lproNumber,0:pcproExeName,0:pcproName,1:lproZone,0:pdproParams,1:*oEprj_Spheroid,proSpheroid,}Eprj_ProParameters,",
    "{0:pcdatumname,1:e3:EPRJ_DATUM_PARAMETRIC,EPRJ_DATUM_GRID,EPRJ_DATUM_REGRESSION,type,0:pdparams,0:pcgridname,}Eprj_Datum,",
    "{0:pcsphereName,1:da,1:db,1:deSquared,1:dradius,}Eprj_Spheroid,",
];

// a dictionary type that contains itself recurses without end, so nesting stops here
const MAX_NESTING: usize = 50;

fn le_bytes<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], String> {
    bytes
        .get(at..at + N)
        .map(|slice| slice.try_into().expect("the slice is N bytes"))
        .ok_or_else(|| format!("the data ends before byte {}", at + N))
}

fn u32_at(bytes: &[u8], at: usize) -> Result<u32, String> {
    le_bytes(bytes, at).map(u32::from_le_bytes)
}

fn text_until_nul(bytes: &[u8]) -> String {
    let end = bytes
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(bytes.len());
    String::from_utf8_lossy(&bytes[..end]).into_owned()
}

fn pixel_format(pixel_type: f64) -> Result<SampleFormat, String> {
    // hfa's EPTType numbers
    match pixel_type as i64 {
        3 => Ok(SampleFormat::U8),
        4 => Ok(SampleFormat::I8),
        5 => Ok(SampleFormat::U16),
        6 => Ok(SampleFormat::I16),
        7 => Ok(SampleFormat::U32),
        8 => Ok(SampleFormat::I32),
        9 => Ok(SampleFormat::F32),
        10 => Ok(SampleFormat::F64),
        0 => Err("1-bit values are not read".into()),
        1 => Err("2-bit values are not read".into()),
        2 => Err("4-bit values are not read".into()),
        11 => Ok(SampleFormat::CF32),
        12 => Ok(SampleFormat::CF64),
        other => Err(format!("pixel type {other} is not an Imagine pixel type")),
    }
}

fn base_value_bytes(base_type: i16) -> Result<usize, String> {
    // gdal's HFAField::GetInstBytes rounds each value of the EPTType to whole bytes
    const BITS: [usize; 13] = [1, 2, 4, 8, 8, 16, 16, 32, 32, 32, 64, 64, 128];
    usize::try_from(base_type)
        .ok()
        .and_then(|base_type| BITS.get(base_type))
        .map(|bits| bits.div_ceil(8))
        .ok_or_else(|| format!("base data type {base_type} is not an Imagine pixel type"))
}

fn item_bytes(item_type: u8) -> usize {
    match item_type {
        b'e' | b's' | b'S' => 2,
        b't' | b'l' | b'L' | b'f' => 4,
        b'd' | b'm' => 8,
        b'M' => 16,
        _ => 1,
    }
}

struct Field {
    count: usize,
    pointer: bool,
    item_type: u8,
    object_type: Option<String>,
    name: String,
}

fn split_at_char(text: &str, delimiter: char) -> Result<(&str, &str), String> {
    text.split_once(delimiter).ok_or_else(|| {
        let start: String = text.chars().take(40).collect();
        format!("dictionary text {start:?} has no {delimiter:?}")
    })
}

fn after_braces(text: &str) -> Result<&str, String> {
    if !text.starts_with('{') {
        return Err("an inline dictionary definition has no opening brace".into());
    }
    let mut depth = 0;
    for (at, character) in text.char_indices() {
        match character {
            '{' => depth += 1,
            '}' if depth == 1 => return Ok(&text[at + 1..]),
            '}' => depth -= 1,
            _ => {}
        }
    }
    Err("an inline dictionary definition has no closing brace".into())
}

fn parse_field(text: &str) -> Result<(Field, &str), String> {
    let (count, rest) = split_at_char(text, ':')?;
    let count = count
        .parse()
        .map_err(|_| format!("dictionary item count {count:?} is not a number"))?;
    let (pointer, rest) = match rest.strip_prefix(['p', '*']) {
        Some(rest) => (true, rest),
        None => (false, rest),
    };
    let item_type = *rest
        .as_bytes()
        .first()
        .ok_or("a dictionary field ends early")?;
    if !b"124cCesStlLfdmMbox".contains(&item_type) {
        return Err(format!(
            "dictionary item type {:?} is unknown",
            item_type as char
        ));
    }
    let mut rest = &rest[1..];
    // gdal's HFAField::Initialize skips an inline definition and takes the type name after it
    let item_type = match item_type {
        b'x' => {
            rest = after_braces(rest)?;
            b'o'
        }
        other => other,
    };
    let mut object_type = None;
    if item_type == b'o' {
        let (name, after) = split_at_char(rest, ',')?;
        object_type = Some(name.to_string());
        rest = after;
    }
    if item_type == b'e' {
        let (names, after) = split_at_char(rest, ':')?;
        let names: usize = names
            .parse()
            .map_err(|_| format!("dictionary enum count {names:?} is not a number"))?;
        rest = after;
        for _ in 0..names {
            rest = split_at_char(rest, ',')?.1;
        }
    }
    let (name, rest) = split_at_char(rest, ',')?;
    let field = Field {
        count,
        pointer,
        item_type,
        object_type,
        name: name.to_string(),
    };
    Ok((field, rest))
}

fn parse_type(text: &str) -> Result<(String, Vec<Field>, &str), String> {
    let start = text
        .find('{')
        .ok_or("a dictionary type has no opening brace")?;
    let mut rest = &text[start + 1..];
    let mut fields = Vec::new();
    while !rest.starts_with('}') {
        let (field, after) = parse_field(rest)?;
        fields.push(field);
        rest = after;
    }
    let (name, rest) = split_at_char(&rest[1..], ',')?;
    Ok((name.to_string(), fields, rest))
}

struct Dictionary {
    types: HashMap<String, Vec<Field>>,
    fixed_sizes: RefCell<HashMap<String, Option<usize>>>,
}

impl Dictionary {
    fn parse(text: &str) -> Result<Dictionary, String> {
        let mut types = HashMap::new();
        for definition in DEFAULT_DEFINITIONS {
            let (name, fields, _) = parse_type(definition)?;
            types.insert(name, fields);
        }
        let mut rest = text.trim_start();
        while !rest.is_empty() && !rest.starts_with('.') {
            let (name, fields, after) = parse_type(rest)?;
            types.insert(name, fields);
            rest = after.trim_start();
        }
        Ok(Dictionary {
            types,
            fixed_sizes: RefCell::default(),
        })
    }

    fn fields(&self, type_name: &str) -> Result<&[Field], String> {
        self.types
            .get(type_name)
            .map(Vec::as_slice)
            .ok_or_else(|| format!("the dictionary has no type {type_name}"))
    }

    fn object_type<'f>(&self, field: &'f Field) -> &'f str {
        field
            .object_type
            .as_deref()
            .expect("parse_field names the type of every object field")
    }

    fn fixed_bytes(&self, type_name: &str, depth: usize) -> Result<Option<usize>, String> {
        if let Some(bytes) = self.fixed_sizes.borrow().get(type_name) {
            return Ok(*bytes);
        }
        if depth > MAX_NESTING {
            return Err(format!(
                "type {type_name} nests more than {MAX_NESTING} deep"
            ));
        }
        let mut total = 0usize;
        let mut fixed = true;
        for field in self.fields(type_name)? {
            let Some(bytes) = self.fixed_field_bytes(field, depth)? else {
                fixed = false;
                break;
            };
            total = total
                .checked_add(bytes)
                .ok_or_else(|| format!("type {type_name} overflows the address space"))?;
        }
        let bytes = fixed.then_some(total);
        self.fixed_sizes
            .borrow_mut()
            .insert(type_name.to_string(), bytes);
        Ok(bytes)
    }

    fn fixed_field_bytes(&self, field: &Field, depth: usize) -> Result<Option<usize>, String> {
        if field.pointer {
            return Ok(None);
        }
        let one = match field.item_type {
            b'b' => return Ok(None),
            b'o' => match self.fixed_bytes(self.object_type(field), depth + 1)? {
                Some(bytes) => bytes,
                None => return Ok(None),
            },
            item_type => item_bytes(item_type),
        };
        one.checked_mul(field.count)
            .map(Some)
            .ok_or_else(|| format!("field {} overflows the address space", field.name))
    }

    fn field_bytes(&self, field: &Field, data: &[u8], depth: usize) -> Result<usize, String> {
        if let Some(bytes) = self.fixed_field_bytes(field, depth)? {
            return Ok(bytes);
        }
        // gdal's HFAField::GetInstBytes counts one instance of a variable field without a pointer
        let (count, header) = match field.pointer {
            true => (u32_at(data, 0)? as usize, 8),
            false => (1, 0),
        };
        let body = data.get(header..).unwrap_or(&[]);
        match field.item_type {
            b'b' if count == 0 => Ok(header),
            b'b' => {
                let rows = i32::from_le_bytes(le_bytes(body, 0)?);
                let columns = i32::from_le_bytes(le_bytes(body, 4)?);
                let base_type = i16::from_le_bytes(le_bytes(body, 8)?);
                let cells = usize::try_from(i64::from(rows) * i64::from(columns))
                    .map_err(|_| format!("base data of {rows} by {columns} values"))?;
                base_value_bytes(base_type)?
                    .checked_mul(cells)
                    .and_then(|bytes| bytes.checked_add(header + 12))
                    .ok_or_else(|| format!("base data of {rows} by {columns} values"))
            }
            b'o' => {
                let mut total = 0;
                for _ in 0..count {
                    if total >= body.len() {
                        break;
                    }
                    let object = self.object_type(field);
                    let instance = self.type_bytes(object, &body[total..], depth + 1)?;
                    if instance == 0 {
                        return Err(format!(
                            "{} holds {object} instances of zero bytes",
                            field.name
                        ));
                    }
                    total += instance;
                }
                Ok(header + total)
            }
            item_type => Ok(header + count * item_bytes(item_type)),
        }
    }

    fn type_bytes(&self, type_name: &str, data: &[u8], depth: usize) -> Result<usize, String> {
        if let Some(bytes) = self.fixed_bytes(type_name, depth)? {
            return Ok(bytes);
        }
        let mut total = 0;
        for field in self.fields(type_name)? {
            if total >= data.len() {
                break;
            }
            total += self.field_bytes(field, &data[total..], depth)?;
        }
        Ok(total)
    }

    fn locate<'d>(
        &self,
        type_name: &str,
        data: &'d [u8],
        path: &str,
        depth: usize,
    ) -> Result<(&Field, &'d [u8], usize), String> {
        let (head, rest) = match path.split_once('.') {
            Some((head, rest)) => (head, Some(rest)),
            None => (path, None),
        };
        let (name, index) = match head.split_once('[') {
            Some((name, index)) => {
                let index = index.trim_end_matches(']');
                let index = index
                    .parse::<usize>()
                    .map_err(|_| format!("{path}: {index} is not an index"))?;
                (name, index)
            }
            None => (head, 0),
        };
        let mut offset = 0;
        for field in self.fields(type_name)? {
            let at = data
                .get(offset..)
                .ok_or_else(|| format!("{type_name} data ends before {name}"))?;
            if field.name != name {
                offset += self.field_bytes(field, at, depth)?;
                continue;
            }
            let at = match field.pointer {
                true => at
                    .get(8..)
                    .ok_or_else(|| format!("{type_name} data ends in {name}"))?,
                false => at,
            };
            if field.item_type != b'o' {
                return match rest {
                    None => Ok((field, at, index)),
                    Some(rest) => Err(format!("{type_name}.{name} holds no field {rest}")),
                };
            }
            let object = self.object_type(field);
            let element = match self.fixed_bytes(object, depth + 1)? {
                Some(bytes) => bytes * index,
                None => {
                    let mut element = 0;
                    for _ in 0..index {
                        let instance = at.get(element..).unwrap_or(&[]);
                        element += self.type_bytes(object, instance, depth + 1)?;
                    }
                    element
                }
            };
            let instance = at
                .get(element..)
                .ok_or_else(|| format!("{type_name} data ends before {head}"))?;
            let rest = rest.ok_or_else(|| {
                format!("{type_name}.{name} is an object, name one of its fields")
            })?;
            return self.locate(object, instance, rest, depth + 1);
        }
        Err(format!("type {type_name} has no field {name}"))
    }

    fn number(&self, type_name: &str, data: &[u8], path: &str) -> Result<f64, String> {
        let (field, data, index) = self.locate(type_name, data, path, 0)?;
        let item = |bytes: usize| {
            data.get(index * bytes..(index + 1) * bytes)
                .ok_or_else(|| format!("{type_name} data ends in {path}"))
        };
        let little = |bytes: usize, format: SampleFormat| -> Result<f64, String> {
            decoded_sample(item(bytes)?, format, false)
        };
        match field.item_type {
            b'c' | b'C' => Ok(f64::from(item(1)?[0])),
            b'e' | b's' => little(2, SampleFormat::U16),
            b'S' => little(2, SampleFormat::I16),
            // gdal's HFAField::ExtractInstValue returns t and l items through a signed int
            b't' | b'l' | b'L' => little(4, SampleFormat::I32),
            b'f' => little(4, SampleFormat::F32),
            b'd' => little(8, SampleFormat::F64),
            b'b' => {
                let base_type = i16::from_le_bytes(le_bytes(data, 8)?);
                let format =
                    pixel_format(f64::from(base_type)).map_err(|e| format!("{path}: {e}"))?;
                let bytes = format.bytes() as usize;
                let at = 12 + index * bytes;
                let sample = data
                    .get(at..at + bytes)
                    .ok_or_else(|| format!("{type_name} data ends in {path}"))?;
                decoded_sample(sample, format, false)
            }
            other => Err(format!(
                "{type_name}.{path} is of item type {:?}, not a number",
                other as char
            )),
        }
    }

    fn text(&self, type_name: &str, data: &[u8], path: &str) -> Result<String, String> {
        let (field, data, _) = self.locate(type_name, data, path, 0)?;
        match field.item_type {
            b'c' | b'C' => Ok(text_until_nul(data)),
            other => Err(format!(
                "{type_name}.{path} is of item type {:?}, not text",
                other as char
            )),
        }
    }
}

struct Entry {
    next: u32,
    child: u32,
    data_position: u32,
    data_size: u32,
    name: String,
    type_name: String,
}

struct PackedValues<'a> {
    bytes: &'a [u8],
    bit: usize,
    bits: u8,
}

impl PackedValues<'_> {
    fn new(bytes: &[u8], bits: u8) -> Result<PackedValues<'_>, String> {
        if !matches!(bits, 0 | 1 | 2 | 4 | 8 | 16 | 32) {
            return Err(format!(
                "{bits}-bit packed values are not read, gdal refuses them too"
            ));
        }
        Ok(PackedValues {
            bytes,
            bit: 0,
            bits,
        })
    }

    fn next_value(&mut self) -> Result<i32, String> {
        let at = self.bit / 8;
        let ends = || "the packed values end early".to_string();
        let byte = |at: usize| self.bytes.get(at).copied().ok_or_else(ends);
        // gdal's UncompressBlock reads sub-byte values from the low bits up and wider values big-endian
        let value = match self.bits {
            0 => 0,
            1 | 2 | 4 => i32::from((byte(at)? >> (self.bit % 8)) & ((1u8 << self.bits) - 1)),
            8 => i32::from(byte(at)?),
            16 => i32::from(u16::from_be_bytes([byte(at)?, byte(at + 1)?])),
            _ => i32::from_be_bytes([byte(at)?, byte(at + 1)?, byte(at + 2)?, byte(at + 3)?]),
        };
        self.bit += usize::from(self.bits);
        Ok(value)
    }
}

fn stored_value(value: i32, format: SampleFormat) -> Result<f64, String> {
    match format {
        SampleFormat::U8 => Ok(f64::from(value as u8)),
        SampleFormat::I8 => Ok(f64::from(value as i8)),
        SampleFormat::U16 => Ok(f64::from(value as u16)),
        SampleFormat::I16 => Ok(f64::from(value as i16)),
        SampleFormat::U32 => Ok(f64::from(value as u32)),
        SampleFormat::I32 => Ok(f64::from(value)),
        // gdal's UncompressBlock stores float32 values as their bits in a 32-bit integer
        SampleFormat::F32 => Ok(f64::from(f32::from_bits(value as u32))),
        SampleFormat::F64 => {
            Err("run-length compressed float64 blocks are not read, gdal refuses them too".into())
        }
        other @ (SampleFormat::I64
        | SampleFormat::U64
        | SampleFormat::CI16
        | SampleFormat::CI32
        | SampleFormat::CF32
        | SampleFormat::CF64) => Err(format!(
            "run-length compressed {} blocks are not read, gdal refuses them too",
            gdal_type_name(other)
        )),
    }
}

fn repeat_count(bytes: &[u8], at: usize) -> Result<(usize, usize), String> {
    let ends = || "the run counts end early".to_string();
    let first = *bytes.get(at).ok_or_else(ends)?;
    // gdal's UncompressBlock: the top two bits of a count's first byte give how many bytes follow it
    let following = usize::from(first >> 6);
    let rest = bytes.get(at + 1..at + 1 + following).ok_or_else(ends)?;
    let count = rest.iter().fold(usize::from(first & 0x3f), |count, byte| {
        count * 256 + usize::from(*byte)
    });
    Ok((count, 1 + following))
}

fn run_length_block(
    stored: &[u8],
    format: SampleFormat,
    pixels: usize,
) -> Result<Vec<f64>, String> {
    let minimum = u32_at(stored, 0)? as i32;
    let runs = u32_at(stored, 4)? as i32;
    let values_offset = u32_at(stored, 8)? as usize;
    let bits = *stored.get(12).ok_or("the block header ends early")?;
    let value = |packed: i32| stored_value(packed.wrapping_add(minimum), format);
    // gdal's UncompressBlock reads a run count of -1 as one packed value per pixel
    if runs == -1 {
        let mut packed = PackedValues::new(&stored[13..], bits)?;
        return (0..pixels).map(|_| value(packed.next_value()?)).collect();
    }
    let runs = usize::try_from(runs).map_err(|_| format!("{runs} runs"))?;
    let packed_bytes = stored
        .get(values_offset..)
        .ok_or("the run values lie past the block")?;
    let mut packed = PackedValues::new(packed_bytes, bits)?;
    let mut counts_at = 13;
    let mut values = reserved_values(pixels)?;
    for _ in 0..runs {
        let (repeat, used) = repeat_count(stored, counts_at)?;
        counts_at += used;
        let run_value = value(packed.next_value()?)?;
        let repeat = repeat.min(pixels - values.len());
        values.extend(std::iter::repeat_n(run_value, repeat));
    }
    if values.len() < pixels {
        return Err(format!(
            "the runs cover {} of {pixels} pixels",
            values.len()
        ));
    }
    Ok(values)
}

fn raw_samples(
    stored: &[u8],
    format: SampleFormat,
    pixels: usize,
) -> Result<impl Iterator<Item = &[u8]>, String> {
    let bytes = format.bytes() as usize;
    if stored.len() / bytes < pixels {
        return Err(format!(
            "{} bytes hold fewer than {pixels} values",
            stored.len()
        ));
    }
    Ok(stored.chunks_exact(bytes).take(pixels))
}

struct Georeference {
    geotransform: [f64; 6],
    map_units: String,
}

struct ImagineFile {
    bytes: Vec<u8>,
    dictionary: Dictionary,
}

impl ImagineFile {
    fn entry(&self, position: u32) -> Result<Entry, String> {
        let at = position as usize;
        let record = self
            .bytes
            .get(at..at + 120)
            .ok_or_else(|| format!("the entry at byte {at} lies past the end of the file"))?;
        let word = |offset: usize| u32_at(record, offset);
        Ok(Entry {
            next: word(0)?,
            child: word(12)?,
            data_position: word(16)?,
            data_size: word(20)?,
            name: text_until_nul(&record[24..88]),
            type_name: text_until_nul(&record[88..120]),
        })
    }

    fn children(&self, parent: &Entry) -> Result<Vec<Entry>, String> {
        let mut children = Vec::new();
        let mut seen = HashSet::new();
        let mut position = parent.child;
        while position != 0 {
            if !seen.insert(position) {
                return Err(format!("the entries under {} loop", parent.name));
            }
            let entry = self.entry(position)?;
            position = entry.next;
            children.push(entry);
        }
        Ok(children)
    }

    fn named_child(&self, parent: &Entry, name: &str) -> Result<Option<Entry>, String> {
        let children = self.children(parent)?;
        Ok(children
            .into_iter()
            .find(|child| child.name.eq_ignore_ascii_case(name)))
    }

    fn data(&self, entry: &Entry) -> Result<&[u8], String> {
        let start = entry.data_position as usize;
        self.bytes
            .get(start..start + entry.data_size as usize)
            .ok_or_else(|| format!("the data of {} lies past the end of the file", entry.name))
    }

    fn number(&self, entry: &Entry, path: &str) -> Result<f64, String> {
        self.dictionary
            .number(&entry.type_name, self.data(entry)?, path)
    }

    fn text(&self, entry: &Entry, path: &str) -> Result<String, String> {
        self.dictionary
            .text(&entry.type_name, self.data(entry)?, path)
    }

    fn georeference(&self, layer: &Entry) -> Result<Georeference, String> {
        let children = self.children(layer)?;
        let map_info = children
            .iter()
            .find(|child| child.name.eq_ignore_ascii_case("Map_Info"))
            .or_else(|| {
                children
                    .iter()
                    .find(|child| child.type_name.eq_ignore_ascii_case("Eprj_MapInfo"))
            })
            .ok_or("no Eprj_MapInfo, so the image has no north-up georeferencing")?;
        let number = |path: &str| self.number(map_info, path);
        let (left, top) = (number("upperLeftCenter.x")?, number("upperLeftCenter.y")?);
        if top < number("lowerRightCenter.y")? {
            return Err("rows run south to north, the engine takes north-up grids".into());
        }
        let (cell_width, cell_height) =
            cell_sides(number("pixelSize.width")?, number("pixelSize.height")?)?;
        let map_units = self.text(map_info, "units")?;
        // gdal's HFAGetGeoTransform reads map units of ds as seconds of arc
        let scale = match map_units.eq_ignore_ascii_case("ds") {
            true => 3600.0,
            false => 1.0,
        };
        Ok(Georeference {
            geotransform: [
                (left - cell_width / 2.0) / scale,
                cell_width / scale,
                0.0,
                (top + cell_height / 2.0) / scale,
                0.0,
                -cell_height / scale,
            ],
            map_units,
        })
    }

    fn crs(&self, layer: &Entry, map_units: &str) -> Result<Option<Crs>, String> {
        if let Some(projection) = self.named_child(layer, "ProjectionX")? {
            let data = self.data(&projection)?;
            let tag = data
                .windows(13)
                .position(|window| window.eq_ignore_ascii_case(b"PE_COORDSYS,."));
            // gdal's HFAGetPEString takes the ESRI WKT 30 bytes past the PE_COORDSYS,. tag
            let wkt = tag.map(|tag| text_until_nul(data.get(tag + 30..).unwrap_or(&[])));
            if let Some(wkt) = wkt.filter(|wkt| !wkt.is_empty()) {
                return Crs::from_esri_wkt(&wkt)
                    .map(Some)
                    .map_err(|e| format!("ProjectionX: {e}"));
            }
        }
        let Some(projection) = self.named_child(layer, "Projection")? else {
            return Ok(None);
        };
        let datum = match self.named_child(&projection, "Datum")? {
            Some(datum) => self.text(&datum, "datumname")?,
            None => String::new(),
        };
        if datum != "WGS 84" {
            return Ok(None);
        }
        let units_in = |names: &[&str]| {
            names
                .iter()
                .any(|name| map_units.eq_ignore_ascii_case(name))
        };
        // gdal's HFAGetUnitMap names meters three ways, and HFAGetGeoTransform converts ds to degrees
        let meters = units_in(&["meters", "meter", "m"]);
        let degrees = units_in(&["dd", "degrees", "ds"]);
        // erdas projection numbers: 0 is geographic, 1 is UTM with a negative fourth parameter south of the equator
        let code = match self.number(&projection, "proNumber")? as i64 {
            0 if degrees => 4326,
            1 if meters => {
                let zone = self.number(&projection, "proZone")?;
                if !(1.0..=60.0).contains(&zone) {
                    return Ok(None);
                }
                let zone = zone as u32;
                match self.number(&projection, "proParams[3]")? < 0.0 {
                    true => 32700 + zone,
                    false => 32600 + zone,
                }
            }
            _ => return Ok(None),
        };
        Crs::from_epsg(code).map(Some).map_err(|e| e.to_string())
    }

    fn layer_band(
        &self,
        layer: &Entry,
        size: (usize, usize),
        cell_size: f64,
    ) -> Result<(TypedBand, Option<Nodata>), String> {
        let named = |detail: String| format!("layer {}: {detail}", layer.name);
        let format = pixel_format(self.number(layer, "pixelType")?).map_err(named)?;
        let nodata = match self.named_child(layer, "Eimg_NonInitializedValue")? {
            Some(entry) => Some(self.number(&entry, "valueBD")?),
            None => None,
        };
        let band = match format {
            SampleFormat::CF32 => {
                self.complex_band::<Complex<f32>>(layer, size, cell_size, nodata)?
            }
            SampleFormat::CF64 => {
                self.complex_band::<Complex<f64>>(layer, size, cell_size, nodata)?
            }
            _ => {
                let absent = nodata.unwrap_or(0.0);
                let decoded = |stored: &[u8], compressed: bool, pixels: usize| match compressed {
                    true => run_length_block(stored, format, pixels),
                    false => raw_samples(stored, format, pixels)?
                        .map(|sample| decoded_sample(sample, format, false))
                        .collect(),
                };
                let values = self.layer_cells(layer, size, absent, decoded)?;
                typed_band(format, nodata, size, cell_size, values).map_err(named)?
            }
        };
        Ok((band, nodata.map(Nodata::F64)))
    }

    fn complex_band<T: Cell<Nodata = f64>>(
        &self,
        layer: &Entry,
        size: (usize, usize),
        cell_size: f64,
        nodata: Option<f64>,
    ) -> Result<TypedBand, String> {
        let decoded = |stored: &[u8], compressed: bool, pixels: usize| match compressed {
            true => Err(format!(
                "run-length compressed {} blocks are not read, gdal refuses them too",
                gdal_type_name(T::FORMAT)
            )),
            false => Ok(raw_samples(stored, T::FORMAT, pixels)?
                .map(T::from_le_slice)
                .collect()),
        };
        let values = self.layer_cells(layer, size, T::fill(nodata), decoded)?;
        Ok(T::build(size.0, size.1, cell_size, values, nodata))
    }

    fn layer_cells<T: Copy>(
        &self,
        layer: &Entry,
        (width, height): (usize, usize),
        absent: T,
        decoded: impl Fn(&[u8], bool, usize) -> Result<Vec<T>, String>,
    ) -> Result<Vec<T>, String> {
        let named = |detail: String| format!("layer {}: {detail}", layer.name);
        let block_width = self.number(layer, "blockWidth")? as usize;
        let block_height = self.number(layer, "blockHeight")? as usize;
        if block_width == 0 || block_height == 0 {
            return Err(named(format!("blocks of {block_width} by {block_height}")));
        }
        let block_pixels = cell_count(block_width, block_height).map_err(named)?;
        let cells = cell_count(width, height).map_err(named)?;
        let children = self.children(layer)?;
        let Some(directory) = children
            .iter()
            .find(|child| child.name.eq_ignore_ascii_case("RasterDMS"))
        else {
            let external = children
                .iter()
                .any(|child| child.name.eq_ignore_ascii_case("ExternalRasterDMS"));
            return Err(named(match external {
                true => "the blocks are in an external .ige file, which is not read".into(),
                false => "no RasterDMS lists the blocks".into(),
            }));
        };
        let directory_data = self.data(directory)?;
        let blocks_across = width.div_ceil(block_width);
        let mut values = reserved_values(cells).map_err(named)?;
        values.resize(cells, absent);
        for block in 0..blocks_across * height.div_ceil(block_height) {
            let info = |field: &str| {
                let path = format!("blockinfo[{block}].{field}");
                self.dictionary
                    .number(&directory.type_name, directory_data, &path)
            };
            let block_values = match info("logvalid")? == 0.0 {
                true => {
                    let mut fill = reserved_values(block_pixels).map_err(named)?;
                    fill.resize(block_pixels, absent);
                    fill
                }
                false => {
                    // gdal's HFABand::LoadBlockInfo reads block offsets as unsigned 32-bit
                    let offset = info("offset")? as i64 as u32 as usize;
                    let size = info("size")? as usize;
                    let stored = offset
                        .checked_add(size)
                        .and_then(|end| self.bytes.get(offset..end));
                    let stored = stored.ok_or_else(|| {
                        named(format!("block {block} lies past the end of the file"))
                    })?;
                    let compressed = info("compressionType")? != 0.0;
                    decoded(stored, compressed, block_pixels)
                        .map_err(|e| named(format!("block {block}: {e}")))?
                }
            };
            let first_column = (block % blocks_across) * block_width;
            let first_row = (block / blocks_across) * block_height;
            let columns = block_width.min(width - first_column);
            for row in 0..block_height.min(height - first_row) {
                let target = (first_row + row) * width + first_column;
                values[target..target + columns]
                    .copy_from_slice(&block_values[row * block_width..row * block_width + columns]);
            }
        }
        Ok(values)
    }
}

fn dictionary_text(bytes: &[u8], position: usize) -> Result<&str, String> {
    let rest = bytes
        .get(position..)
        .ok_or("the dictionary lies past the end of the file")?;
    let mut end = rest
        .iter()
        .position(|byte| *byte == 0)
        .unwrap_or(rest.len());
    // gdal's HFAGetDictionary stops after the ",." that ends the dictionary
    if let Some(close) = rest[..end].windows(2).position(|pair| pair == b",.") {
        end = close + 2;
    }
    std::str::from_utf8(&rest[..end]).map_err(|e| format!("the dictionary: {e}"))
}

pub(super) fn read(path: &Path, configured_crs: Option<Crs>) -> Result<DecodedFile, String> {
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    if !bytes.starts_with(HEADER_TAG) {
        return Err("the file does not start with EHFA_HEADER_TAG".into());
    }
    // hfa's Ehfa_File record holds the version, free list, root entry, entry header length and dictionary positions
    let header = u32_at(&bytes, 16)? as usize;
    let root_position = u32_at(&bytes, header + 8)?;
    let dictionary = Dictionary::parse(dictionary_text(
        &bytes,
        u32_at(&bytes, header + 14)? as usize,
    )?)?;
    let file = ImagineFile { bytes, dictionary };
    let root = file.entry(root_position)?;
    let mut layers = Vec::new();
    for child in file.children(&root)? {
        let layer = child.type_name.eq_ignore_ascii_case("Eimg_Layer")
            && file.number(&child, "width")? > 0.0
            && file.number(&child, "height")? > 0.0;
        if layer {
            layers.push(child);
        }
    }
    let first = layers.first().ok_or("no Eimg_Layer holds raster data")?;
    let size = |layer: &Entry| -> Result<(usize, usize), String> {
        Ok((
            file.number(layer, "width")? as usize,
            file.number(layer, "height")? as usize,
        ))
    };
    let first_size = size(first)?;
    for layer in &layers[1..] {
        if size(layer)? != first_size {
            return Err(format!(
                "layer {} is {:?} pixels, layer {} is {first_size:?}",
                layer.name,
                size(layer)?,
                first.name
            ));
        }
    }
    let georeference = file.georeference(first)?;
    let cell_size = served_grid(georeference.geotransform).pixel_size;
    let (bands, nodata): (Vec<TypedBand>, Vec<Option<Nodata>>) = layers
        .iter()
        .map(|layer| file.layer_band(layer, first_size, cell_size))
        .collect::<Result<Vec<_>, String>>()?
        .into_iter()
        .unzip();
    Ok(DecodedFile {
        bands,
        nodata,
        geotransform: georeference.geotransform,
        crs: match configured_crs {
            Some(crs) => Some(crs),
            None => file.crs(first, &georeference.map_units)?,
        },
    })
}
