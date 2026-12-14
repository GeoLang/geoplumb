use std::collections::HashMap;

use serde_json::Value;

use super::super::super::ogr_text::{DateKind, gdal_atof, json_real};
use super::super::fields::{DateParts, MapInfoField, MapInfoFieldType, TextEncoding};

struct DatField {
    code: u8,
    length: u8,
    decimals: u8,
}

pub(super) struct DatFile {
    bytes: Vec<u8>,
    name: String,
    pub(super) record_count: i32,
    first_record: usize,
    record_size: usize,
    block_size: usize,
    fields: Vec<DatField>,
}

impl DatFile {
    pub(super) fn parse(bytes: Vec<u8>, name: String) -> Result<DatFile, String> {
        // gdal's TABDATFile::Open
        let header = bytes
            .get(..32)
            .ok_or_else(|| format!("{name}: the 32 byte header is truncated"))?;
        let record_count = i32::from_le_bytes(header[4..8].try_into().expect("four bytes"));
        let first_record = i16::from_le_bytes([header[8], header[9]]);
        let record_size = i16::from_le_bytes([header[10], header[11]]);
        let (Ok(first_record @ 32..), Ok(record_size @ 1..), true) = (
            usize::try_from(first_record),
            usize::try_from(record_size),
            record_count >= 0,
        ) else {
            return Err(format!(
                "{name}: the header has an invalid record count, first record offset or record size"
            ));
        };
        let mut fields = Vec::new();
        for offset in (32..first_record - 31).step_by(32) {
            let descriptor = bytes.get(offset..offset + 32).ok_or_else(|| {
                format!("{name}: the field descriptor at offset {offset} is truncated")
            })?;
            // dbase ends the field descriptors with a carriage return
            if descriptor[0] == 0x0d {
                break;
            }
            fields.push(DatField {
                code: descriptor[11],
                length: descriptor[16],
                decimals: descriptor[17],
            });
        }
        // gdal's TABDATFile::Open reads records through blocks of whole records just over 1 kilobyte
        let block_size =
            ((1024 / record_size + 1) * record_size).min(record_count as usize * record_size);
        Ok(DatFile {
            bytes,
            name,
            record_count,
            first_record,
            record_size,
            block_size,
            fields,
        })
    }

    pub(super) fn check_field(
        &self,
        index: usize,
        field_type: MapInfoFieldType,
        width: i32,
        precision: i32,
    ) -> Result<(), String> {
        // gdal's TABDATFile::ValidateFieldInfoFromTAB, native tables keep binary values in fixed width fields
        let field = self
            .fields
            .get(index)
            .ok_or_else(|| format!("{} holds only {} fields", self.name, self.fields.len()))?;
        let (code, length) = match field_type {
            MapInfoFieldType::Char => (b'C', width),
            MapInfoFieldType::Decimal => (b'N', width),
            MapInfoFieldType::SmallInt => (b'C', 2),
            MapInfoFieldType::Integer | MapInfoFieldType::Date | MapInfoFieldType::Time => {
                (b'C', 4)
            }
            MapInfoFieldType::LargeInt | MapInfoFieldType::Float | MapInfoFieldType::DateTime => {
                (b'C', 8)
            }
            MapInfoFieldType::Logical => (b'L', 1),
        };
        let decimals_match =
            field_type != MapInfoFieldType::Decimal || i32::from(field.decimals) == precision;
        if field.code != code || i32::from(field.length) != length || !decimals_match {
            return Err(format!(
                "{} has type {}, width {} and precision {} for it",
                self.name,
                char::from(field.code),
                field.length,
                field.decimals
            ));
        }
        Ok(())
    }

    pub(super) fn record(&self, feature_id: i32) -> Result<DatRecord<'_>, String> {
        let index = (feature_id - 1) as usize;
        let offset = self.first_record + index * self.record_size;
        let block_start =
            self.first_record + (index * self.record_size) / self.block_size * self.block_size;
        let block_end = (block_start + self.block_size).min(self.bytes.len());
        let bytes = self
            .bytes
            .get(offset..block_end)
            .filter(|bytes| !bytes.is_empty())
            .ok_or_else(|| {
                format!(
                    "{}: record {feature_id} at offset {offset} is past the end of the file",
                    self.name
                )
            })?;
        Ok(DatRecord {
            dat: self,
            // mapinfo marks a live record with a space and a deleted one with '*'
            deleted: bytes[0] != b' ',
            offset: offset + 1,
            bytes: &bytes[1..],
        })
    }
}

pub(super) struct DatRecord<'a> {
    dat: &'a DatFile,
    pub(super) deleted: bool,
    offset: usize,
    bytes: &'a [u8],
}

impl DatRecord<'_> {
    fn take(&mut self, count: usize) -> Result<&[u8], String> {
        if count > self.bytes.len() {
            return Err(format!(
                "{}: a {count} byte field at offset {} runs past the end of its record block",
                self.dat.name, self.offset
            ));
        }
        let (taken, rest) = self.bytes.split_at(count);
        self.bytes = rest;
        self.offset += count;
        Ok(taken)
    }

    fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        Ok(self.take(N)?.try_into().expect("take returns N bytes"))
    }

    pub(super) fn properties(
        mut self,
        fields: &[MapInfoField],
        encoding: &TextEncoding,
    ) -> Result<HashMap<String, Value>, String> {
        let mut properties = HashMap::new();
        for (field, definition) in fields.iter().zip(&self.dat.fields) {
            let value = self.value(field.field_type, usize::from(definition.length), encoding)?;
            properties.insert(field.name.clone(), value);
        }
        Ok(properties)
    }

    fn value(
        &mut self,
        field_type: MapInfoFieldType,
        width: usize,
        encoding: &TextEncoding,
    ) -> Result<Value, String> {
        // gdal's TABFeature::ReadRecordFromDATFile through the TABDATFile field readers
        let text_before_nul = |bytes: &[u8]| -> Vec<u8> {
            bytes
                .iter()
                .copied()
                .take_while(|&byte| byte != 0)
                .collect()
        };
        Ok(match field_type {
            MapInfoFieldType::Char => {
                Value::String(encoding.decode(&text_before_nul(self.take(width)?)))
            }
            MapInfoFieldType::Decimal => {
                let text = text_before_nul(self.take(width)?);
                json_real(gdal_atof(&String::from_utf8_lossy(&text)))
            }
            MapInfoFieldType::Integer => Value::from(i32::from_le_bytes(self.array()?)),
            MapInfoFieldType::SmallInt => Value::from(i16::from_le_bytes(self.array()?)),
            MapInfoFieldType::LargeInt => Value::from(i64::from_le_bytes(self.array()?)),
            MapInfoFieldType::Float => json_real(f64::from_le_bytes(self.array()?)),
            MapInfoFieldType::Logical => Value::Bool(self.array::<1>()?[0] != 0),
            MapInfoFieldType::Date => match self.date()? {
                Some(parts) => parts.value(DateKind::Date),
                None => Value::Null,
            },
            MapInfoFieldType::Time => {
                let milliseconds = i32::from_le_bytes(self.array()?);
                // mapinfo writes -1 for a time that is not set
                match (0..=86_400_000).contains(&milliseconds) {
                    true => with_time(DateParts::default(), milliseconds).value(DateKind::Time),
                    false => Value::Null,
                }
            }
            MapInfoFieldType::DateTime => {
                let date = self.date()?;
                let milliseconds = i32::from_le_bytes(self.array()?);
                match date {
                    Some(parts) if milliseconds <= 86_400_000 => {
                        with_time(parts, milliseconds).value(DateKind::DateTime)
                    }
                    _ => Value::Null,
                }
            }
        })
    }

    fn date(&mut self) -> Result<Option<DateParts>, String> {
        let [year_low, year_high, month, day] = self.array()?;
        let parts = DateParts {
            year: i32::from(i16::from_le_bytes([year_low, year_high])),
            month: i32::from(month),
            day: i32::from(day),
            ..DateParts::default()
        };
        // gdal's TABDATFile::ReadDateField reads an all zero date as unset
        Ok((parts.year != 0 || parts.month != 0 || parts.day != 0).then_some(parts))
    }
}

fn with_time(parts: DateParts, milliseconds: i32) -> DateParts {
    // gdal's TABDATFile::ReadTimeField splits the milliseconds since midnight with c's truncating division
    let hour = milliseconds / 3_600_000;
    let minute = (milliseconds / 1000 - hour * 3600) / 60;
    let second = milliseconds / 1000 - hour * 3600 - minute * 60;
    DateParts {
        hour,
        minute,
        second,
        millisecond: milliseconds - hour * 3_600_000 - minute * 60_000 - second * 1000,
        ..parts
    }
}
