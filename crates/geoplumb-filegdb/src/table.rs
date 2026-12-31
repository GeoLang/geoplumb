use super::GeodatabaseFiles;

pub(super) fn table_file_name(table_number: u64, extension: &str) -> String {
    format!("a{table_number:08x}.{extension}")
}

pub(super) struct ByteCursor<'a> {
    pub(super) bytes: &'a [u8],
    pub(super) at: usize,
}

impl<'a> ByteCursor<'a> {
    pub(super) fn new(bytes: &'a [u8], at: usize) -> ByteCursor<'a> {
        ByteCursor { bytes, at }
    }

    pub(super) fn remaining(&self) -> usize {
        self.bytes.len().saturating_sub(self.at)
    }

    pub(super) fn take(&mut self, count: usize) -> Result<&'a [u8], String> {
        let end = self
            .at
            .checked_add(count)
            .filter(|&end| end <= self.bytes.len())
            .ok_or_else(|| {
                format!(
                    "{count} bytes at offset {} run past the {} bytes there are",
                    self.at,
                    self.bytes.len()
                )
            })?;
        let taken = &self.bytes[self.at..end];
        self.at = end;
        Ok(taken)
    }

    pub(super) fn array<const N: usize>(&mut self) -> Result<[u8; N], String> {
        Ok(self.take(N)?.try_into().expect("take returns N bytes"))
    }

    pub(super) fn u8(&mut self) -> Result<u8, String> {
        Ok(self.array::<1>()?[0])
    }

    pub(super) fn u16(&mut self) -> Result<u16, String> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    pub(super) fn u32(&mut self) -> Result<u32, String> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    pub(super) fn u64(&mut self) -> Result<u64, String> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    pub(super) fn f64(&mut self) -> Result<f64, String> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    pub(super) fn varuint(&mut self) -> Result<u64, String> {
        let mut value = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = self.u8()?;
            value |= u64::from(byte & 0x7f) << shift;
            if byte & 0x80 == 0 {
                return Ok(value);
            }
        }
        Err(format!(
            "a varuint ending at offset {} runs past 64 bits",
            self.at
        ))
    }

    pub(super) fn varint(&mut self) -> Result<i64, String> {
        // filegdb varints keep the sign in bit 6 of the first byte and 6 value bits beside it
        let first = self.u8()?;
        let mut magnitude = u64::from(first & 0x3f);
        let mut more = first & 0x80 != 0;
        let mut shift = 6;
        while more {
            if shift >= 64 {
                return Err(format!(
                    "a varint ending at offset {} runs past 64 bits",
                    self.at
                ));
            }
            let byte = self.u8()?;
            magnitude |= u64::from(byte & 0x7f) << shift;
            more = byte & 0x80 != 0;
            shift += 7;
        }
        let magnitude = magnitude as i64;
        Ok(match first & 0x40 != 0 {
            true => -magnitude,
            false => magnitude,
        })
    }

    pub(super) fn utf16(&mut self, characters: usize) -> Result<String, String> {
        let units: Vec<u16> = self
            .take(characters * 2)?
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        String::from_utf16(&units).map_err(|e| e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterStorage {
    External,
    Managed,
    Inline,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FieldKind {
    Int16,
    Int32,
    Float32,
    Float64,
    String,
    DateTime,
    ObjectId,
    Geometry,
    Binary,
    Raster(RasterStorage),
    Guid,
    GlobalId,
    Xml,
    Int64,
    Date,
    Time,
    DateTimeWithOffset,
}

impl FieldKind {
    pub fn ogr_type(self) -> Option<&'static str> {
        // gdal's OpenFileGDB BuildLayerDefinition gives these field types, and none to the object id and geometry
        Some(match self {
            FieldKind::ObjectId | FieldKind::Geometry => return None,
            FieldKind::Int16 => "Integer(Int16)",
            FieldKind::Int32 | FieldKind::Raster(RasterStorage::Managed) => "Integer",
            FieldKind::Int64 => "Integer64",
            FieldKind::Float32 => "Real(Float32)",
            FieldKind::Float64 => "Real",
            FieldKind::String
            | FieldKind::Guid
            | FieldKind::GlobalId
            | FieldKind::Xml
            | FieldKind::Raster(RasterStorage::External) => "String",
            FieldKind::DateTime | FieldKind::DateTimeWithOffset => "DateTime",
            FieldKind::Date => "Date",
            FieldKind::Time => "Time",
            FieldKind::Binary | FieldKind::Raster(RasterStorage::Inline) => "Binary",
        })
    }
}

pub(super) struct Field {
    pub(super) name: String,
    pub(super) alias: String,
    pub(super) kind: FieldKind,
    pub(super) nullable: bool,
    pub(super) width: u32,
}

pub(super) struct GeometryField {
    pub(super) wkt: String,
    pub(super) x_origin: f64,
    pub(super) y_origin: f64,
    pub(super) xy_scale: f64,
    pub(super) z_origin: f64,
    pub(super) z_scale: f64,
    pub(super) m_origin: f64,
    pub(super) m_scale: f64,
    pub(super) extent: [f64; 4],
}

const FIELD_NULLABLE: u8 = 1;
const FIELD_EDITABLE: u8 = 4;

pub(super) struct Table {
    bytes: Vec<u8>,
    pub(super) fields: Vec<Field>,
    pub(super) geometry: Option<GeometryField>,
    pub(super) layer_geometry_type: u8,
    pub(super) layer_has_z: bool,
    pub(super) layer_has_m: bool,
    strings_are_utf8: bool,
    nullable_count: usize,
    pub(super) rows: Vec<(u64, u64)>,
}

fn field_kind(code: u8) -> Result<FieldKind, String> {
    Ok(match code {
        0 => FieldKind::Int16,
        1 => FieldKind::Int32,
        2 => FieldKind::Float32,
        3 => FieldKind::Float64,
        4 => FieldKind::String,
        5 => FieldKind::DateTime,
        6 => FieldKind::ObjectId,
        7 => FieldKind::Geometry,
        8 => FieldKind::Binary,
        9 => FieldKind::Raster(RasterStorage::External),
        10 => FieldKind::Guid,
        11 => FieldKind::GlobalId,
        12 => FieldKind::Xml,
        13 => FieldKind::Int64,
        14 => FieldKind::Date,
        15 => FieldKind::Time,
        16 => FieldKind::DateTimeWithOffset,
        other => return Err(format!("field type {other} is not a filegdb field type")),
    })
}

fn spatial_field(
    cursor: &mut ByteCursor,
    kind: FieldKind,
    layer_has_z: bool,
    layer_has_m: bool,
) -> Result<(FieldKind, Option<GeometryField>), String> {
    let wkt_bytes = usize::from(cursor.u16()?);
    let wkt = cursor.utf16(wkt_bytes / 2)?;
    let flags = cursor.u8()?;
    let (has_m_scale, has_z_scale) = (flags & 2 != 0, flags & 4 != 0);
    let geometry = kind == FieldKind::Geometry;
    let mut grid = None;
    if geometry || flags > 0 {
        let x_origin = cursor.f64()?;
        let y_origin = cursor.f64()?;
        let xy_scale = cursor.f64()?;
        if xy_scale == 0.0 {
            return Err("the geometry field has an xy scale of 0".into());
        }
        let (m_origin, m_scale) = match has_m_scale {
            true => (cursor.f64()?, cursor.f64()?),
            false => (0.0, 0.0),
        };
        let (z_origin, z_scale) = match has_z_scale {
            true => (cursor.f64()?, cursor.f64()?),
            false => (0.0, 0.0),
        };
        // filegdb stores the xy tolerance, then the m and z tolerances here
        cursor.take(8 * (1 + usize::from(has_m_scale) + usize::from(has_z_scale)))?;
        if geometry {
            let extent = [cursor.f64()?, cursor.f64()?, cursor.f64()?, cursor.f64()?];
            grid = Some(GeometryField {
                wkt,
                x_origin,
                y_origin,
                xy_scale,
                z_origin,
                z_scale,
                m_origin,
                m_scale,
                extent,
            });
        }
    }
    if !geometry {
        let storage = match cursor.u8()? {
            0 => RasterStorage::External,
            1 => RasterStorage::Managed,
            2 => RasterStorage::Inline,
            other => return Err(format!("raster field storage {other} is not known")),
        };
        return Ok((FieldKind::Raster(storage), None));
    }
    // filegdb stores the z and m extents, a zero byte, then 1 to 3 spatial index grid sizes here
    cursor.take(8 * (2 * usize::from(layer_has_z) + 2 * usize::from(layer_has_m)))?;
    cursor.u8()?;
    let grid_sizes = cursor.u32()?;
    if !(1..=3).contains(&grid_sizes) {
        return Err(format!(
            "the geometry field has {grid_sizes} spatial index grid sizes"
        ));
    }
    cursor.take(8 * grid_sizes as usize)?;
    Ok((kind, grid))
}

pub(super) enum RowValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Bytes(Vec<u8>),
}

impl Table {
    pub(super) fn open(files: &impl GeodatabaseFiles, table_number: u64) -> Result<Table, String> {
        let table_file = table_file_name(table_number, "gdbtable");
        let bytes = files
            .read(&table_file)
            .map_err(|e| format!("{table_file}: {e}"))?;
        let mut header = ByteCursor::new(&bytes, 0);
        let version = header.u32()?;
        if !matches!(version, 3 | 4) {
            return Err(format!("table version {version} is not 3 or 4"));
        }
        let field_section = ByteCursor::new(&bytes, 32).u64()?;
        let mut cursor = ByteCursor::new(
            &bytes,
            usize::try_from(field_section).map_err(|e| e.to_string())?,
        );
        cursor.u32()?;
        cursor.u32()?;
        let layer_flags = cursor.array::<4>()?;
        let layer_geometry_type = layer_flags[0];
        let strings_are_utf8 = layer_flags[1] & 1 != 0;
        let (layer_has_m, layer_has_z) = (layer_flags[3] & 0x40 != 0, layer_flags[3] & 0x80 != 0);
        let field_count = cursor.u16()?;
        let mut fields = Vec::new();
        let mut geometry = None;
        for _ in 0..field_count {
            let name_length = usize::from(cursor.u8()?);
            let name = cursor.utf16(name_length)?;
            let alias_length = usize::from(cursor.u8()?);
            let alias = cursor.utf16(alias_length)?;
            let kind = field_kind(cursor.u8()?)?;
            let mut width = 0;
            let nullable = match kind {
                FieldKind::Geometry | FieldKind::Raster(_) => {
                    let flags = cursor.array::<2>()?[1];
                    if let FieldKind::Raster(_) = kind {
                        let column_name_length = usize::from(cursor.u8()?);
                        cursor.utf16(column_name_length)?;
                    }
                    let (spatial_kind, grid) =
                        spatial_field(&mut cursor, kind, layer_has_z, layer_has_m)?;
                    if grid.is_some() {
                        geometry = grid;
                    }
                    fields.push(Field {
                        name,
                        alias,
                        kind: spatial_kind,
                        nullable: flags & FIELD_NULLABLE != 0,
                        width,
                    });
                    continue;
                }
                FieldKind::String => {
                    width = cursor.u32()?;
                    let flags = cursor.u8()?;
                    let default_length = cursor.varuint()?;
                    if flags & FIELD_EDITABLE != 0 {
                        cursor.take(usize::try_from(default_length).map_err(|e| e.to_string())?)?;
                    }
                    flags & FIELD_NULLABLE != 0
                }
                FieldKind::ObjectId
                | FieldKind::Binary
                | FieldKind::Guid
                | FieldKind::GlobalId
                | FieldKind::Xml => cursor.array::<2>()?[1] & FIELD_NULLABLE != 0,
                _ => {
                    let [_, flags, default_length] = cursor.array::<3>()?;
                    if flags & FIELD_EDITABLE != 0 {
                        cursor.take(usize::from(default_length))?;
                    }
                    flags & FIELD_NULLABLE != 0
                }
            };
            fields.push(Field {
                name,
                alias,
                kind,
                nullable,
                width,
            });
        }
        let nullable_count = fields.iter().filter(|field| field.nullable).count();
        let rows = row_offsets(files, table_number, version)?;
        Ok(Table {
            bytes,
            fields,
            geometry,
            layer_geometry_type,
            layer_has_z,
            layer_has_m,
            strings_are_utf8,
            nullable_count,
            rows,
        })
    }

    pub(super) fn field_index(&self, name: &str, kind: FieldKind) -> Result<usize, String> {
        self.fields
            .iter()
            .position(|field| field.name == name && field.kind == kind)
            .ok_or_else(|| format!("the table has no {kind:?} field {name}"))
    }

    pub(super) fn row_values(&self, offset: u64) -> Result<Vec<RowValue>, String> {
        let offset = usize::try_from(offset).map_err(|e| e.to_string())?;
        let mut cursor = ByteCursor::new(&self.bytes, offset);
        let length = cursor.u32()?;
        if length >> 31 != 0 {
            return Err("the row is marked deleted, but the .gdbtablx still lists it".into());
        }
        let blob = cursor.take(length as usize)?;
        let null_flags = blob
            .get(..self.nullable_count.div_ceil(8))
            .ok_or("the row is shorter than its null flags")?;
        let mut cursor = ByteCursor::new(blob, null_flags.len());
        let mut nullable_index = 0;
        let mut values = Vec::with_capacity(self.fields.len());
        for field in &self.fields {
            if field.nullable {
                let null = null_flags[nullable_index / 8] & (1 << (nullable_index % 8)) != 0;
                nullable_index += 1;
                if null {
                    values.push(RowValue::Null);
                    continue;
                }
            }
            let value = self
                .field_value(&mut cursor, field.kind)
                .map_err(|e| format!("field {}: {e}", field.name))?;
            values.push(value);
        }
        Ok(values)
    }

    fn field_value(&self, cursor: &mut ByteCursor, kind: FieldKind) -> Result<RowValue, String> {
        let sized = |cursor: &mut ByteCursor| -> Result<Vec<u8>, String> {
            let length = usize::try_from(cursor.varuint()?).map_err(|e| e.to_string())?;
            Ok(cursor.take(length)?.to_vec())
        };
        Ok(match kind {
            FieldKind::ObjectId => RowValue::Null,
            FieldKind::Int16 => RowValue::Integer(i16::from_le_bytes(cursor.array()?).into()),
            FieldKind::Int32 | FieldKind::Raster(RasterStorage::Managed) => {
                RowValue::Integer(i32::from_le_bytes(cursor.array()?).into())
            }
            FieldKind::Int64 => RowValue::Integer(i64::from_le_bytes(cursor.array()?)),
            FieldKind::Float32 => RowValue::Real(f32::from_le_bytes(cursor.array()?).into()),
            FieldKind::Float64 => RowValue::Real(cursor.f64()?),
            FieldKind::String if !self.strings_are_utf8 => {
                let bytes = sized(cursor)?;
                RowValue::Text(ByteCursor::new(&bytes, 0).utf16(bytes.len() / 2)?)
            }
            FieldKind::String | FieldKind::Xml => {
                RowValue::Text(String::from_utf8(sized(cursor)?).map_err(|e| e.to_string())?)
            }
            FieldKind::Guid | FieldKind::GlobalId => {
                let b = cursor.array::<16>()?;
                RowValue::Text(format!(
                    "{{{:02X}{:02X}{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
                    b[3],
                    b[2],
                    b[1],
                    b[0],
                    b[5],
                    b[4],
                    b[7],
                    b[6],
                    b[8],
                    b[9],
                    b[10],
                    b[11],
                    b[12],
                    b[13],
                    b[14],
                    b[15]
                ))
            }
            FieldKind::DateTime => RowValue::Text(iso_datetime(cursor.f64()?)?),
            FieldKind::Date => {
                let datetime = iso_datetime(cursor.f64()?)?;
                RowValue::Text(
                    datetime[..datetime.find('T').expect("iso_datetime writes a T")].to_string(),
                )
            }
            FieldKind::Time => RowValue::Text(time_of_day(cursor.f64()?)?),
            FieldKind::DateTimeWithOffset => {
                let datetime = iso_datetime(cursor.f64()?)?;
                let offset_minutes = i16::from_le_bytes(cursor.array()?);
                let sign = if offset_minutes < 0 { '-' } else { '+' };
                let offset = offset_minutes.unsigned_abs();
                RowValue::Text(format!(
                    "{datetime}{sign}{:02}:{:02}",
                    offset / 60,
                    offset % 60
                ))
            }
            FieldKind::Raster(RasterStorage::External) => {
                let bytes = sized(cursor)?;
                RowValue::Text(ByteCursor::new(&bytes, 0).utf16(bytes.len() / 2)?)
            }
            FieldKind::Geometry | FieldKind::Binary | FieldKind::Raster(RasterStorage::Inline) => {
                RowValue::Bytes(sized(cursor)?)
            }
        })
    }
}

fn row_offsets(
    files: &impl GeodatabaseFiles,
    table_number: u64,
    version: u32,
) -> Result<Vec<(u64, u64)>, String> {
    let index_file = table_file_name(table_number, "gdbtablx");
    let in_index = |message: String| format!("{index_file}: {message}");
    let bytes = files.read(&index_file).map_err(in_index)?;
    let mut header = ByteCursor::new(&bytes, 0);
    let index_version = header.u32().map_err(in_index)?;
    if index_version != version {
        return Err(in_index(format!(
            "version {index_version}, where the .gdbtable is version {version}"
        )));
    }
    let (blocks_present, row_count_v3) = match version {
        3 => (u64::from(header.u32()?), Some(u64::from(header.u32()?))),
        _ => (header.u64()?, None),
    };
    let offset_size = header.u32()? as usize;
    if !(4..=6).contains(&offset_size) {
        return Err(in_index(format!(
            "offsets of {offset_size} bytes, not 4 to 6"
        )));
    }
    if blocks_present == 0 {
        return Ok(Vec::new());
    }
    let trailer_start = blocks_present
        .checked_mul(1024 * offset_size as u64)
        .and_then(|bytes| bytes.checked_add(16))
        .and_then(|at| usize::try_from(at).ok())
        .ok_or_else(|| in_index(format!("{blocks_present} blocks of offsets overflow")))?;
    let mut trailer = ByteCursor::new(&bytes, trailer_start);
    let (row_count, block_map) = match row_count_v3 {
        Some(row_count) => {
            let bitmap_words = trailer.u32()?;
            let block_bits = trailer.u32()?;
            trailer.u32()?;
            trailer.u32()?;
            let block_map = match bitmap_words {
                0 => None,
                _ => Some(trailer.take((block_bits as usize).div_ceil(8))?.to_vec()),
            };
            (row_count, block_map)
        }
        None => {
            let row_count = trailer.u64()?;
            let bitmap_section = trailer.u32()?;
            // gdal's ReadTableXHeaderV4 reads only this layout of the block bitmap section
            let block_map = match bitmap_section {
                0 => None,
                32842 => {
                    let section = trailer.take(32842)?;
                    if section[..6] != [1, 0, 1, 0, 0, 0]
                        || section[22 + 32768..22 + 32768 + 12]
                            != [1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]
                    {
                        return Err(in_index(
                            "its map of missing row blocks is in a layout gdal does not read"
                                .into(),
                        ));
                    }
                    Some(section[22..22 + 32768].to_vec())
                }
                other => {
                    return Err(in_index(format!(
                        "a {other} byte map of missing row blocks, in a layout gdal does not read"
                    )));
                }
            };
            (row_count, block_map)
        }
    };
    let mut rows = Vec::new();
    let mut blocks_before = 0u64;
    for row in 0..row_count {
        let block = row / 1024;
        let stored_row = match &block_map {
            None => row,
            Some(map) => {
                let present = |block: u64| map[(block / 8) as usize] & (1 << (block % 8)) != 0;
                if row % 1024 == 0 && block > 0 && present(block - 1) {
                    blocks_before += 1;
                }
                if !present(block) {
                    continue;
                }
                blocks_before * 1024 + row % 1024
            }
        };
        let at = 16 + stored_row as usize * offset_size;
        let raw = bytes
            .get(at..at + offset_size)
            .ok_or_else(|| in_index(format!("the offset of row {} is past the end", row + 1)))?;
        let mut little_endian = [0u8; 8];
        little_endian[..offset_size].copy_from_slice(raw);
        let offset = u64::from_le_bytes(little_endian);
        // .gdbtablx offset 0 marks a deleted row
        if offset != 0 {
            rows.push((row + 1, offset));
        }
    }
    Ok(rows)
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn iso_datetime(days: f64) -> Result<String, String> {
    // filegdb dates count days from 1899-12-30, 25569 days before the unix epoch
    let seconds = ((days - 25569.0) * 86400.0 + 0.5).floor();
    if !seconds.is_finite() || seconds.abs() > 1e15 {
        return Err(format!("{days} is not a date"));
    }
    let seconds = seconds as i64;
    let (year, month, day) = civil_from_days(seconds.div_euclid(86400));
    let second_of_day = seconds.rem_euclid(86400);
    Ok(format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}",
        second_of_day / 3600,
        second_of_day / 60 % 60,
        second_of_day % 60
    ))
}

fn time_of_day(fraction: f64) -> Result<String, String> {
    let seconds = (fraction * 86400.0 + 0.5).floor();
    if !(0.0..86400.0).contains(&seconds) {
        return Err(format!("{fraction} is not a fraction of a day"));
    }
    let whole = seconds as u32;
    Ok(format!(
        "{:02}:{:02}:{:02}",
        whole / 3600,
        whole / 60 % 60,
        whole % 60
    ))
}
