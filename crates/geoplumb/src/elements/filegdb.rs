use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{
    Coord, Envelope, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

use super::stac::civil_from_days;
use super::vector::VecSrc;
use super::xml::parse_xml;
use crate::caps::Crs;
use crate::error::{Error, Result};
use crate::window::Bbox;

impl VecSrc {
    pub fn from_filegdb(path: &Path, layer: Option<&str>, crs: Option<Crs>) -> Result<Self> {
        let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let layer = match layer {
            Some(layer) => layer.to_string(),
            None => only_layer(path)?,
        };
        let read = read_filegdb_layer(path, &layer)?;
        let crs = match (crs, read.crs) {
            (Some(crs), _) | (None, Some(crs)) => crs,
            (None, None) => {
                return Err(named(format!(
                    "layer {layer} has an unknown coordinate system, pass a crs"
                )));
            }
        };
        VecSrc::new(read.collection, crs)
    }
}

fn only_layer(path: &Path) -> Result<String> {
    let mut layers = filegdb_layers(path)?;
    match layers.len() {
        1 => Ok(layers.remove(0)),
        _ => Err(Error::Source(format!(
            "{}: the geodatabase holds the layers {}, name one with layer",
            path.display(),
            layers.join(", ")
        ))),
    }
}

pub struct FileGdbLayer {
    pub collection: FeatureCollection,
    pub crs: Option<Crs>,
    pub ogr_geometry_type: &'static str,
    pub ogr_field_types: Vec<(String, &'static str)>,
    pub extent: Option<Bbox>,
}

pub fn filegdb_layers(path: &Path) -> Result<Vec<String>> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let catalog = catalog(path).map_err(named)?;
    Ok(catalog
        .into_iter()
        .filter(|(name, table_number)| {
            !private_layer_name(name) && table_path(path, *table_number, "gdbtable").is_file()
        })
        .map(|(name, _)| name)
        .collect())
}

pub fn read_filegdb_layer(path: &Path, layer: &str) -> Result<FileGdbLayer> {
    let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let catalog = catalog(path).map_err(named)?;
    let table_number = catalog
        .iter()
        .find(|(name, _)| name == layer)
        .map(|(_, table_number)| *table_number)
        .ok_or_else(|| named(format!("the geodatabase has no layer {layer}")))?;
    let table_file = table_path(path, table_number, "gdbtable");
    let in_layer = |message: String| {
        Error::Source(format!(
            "{} layer {layer} ({}): {message}",
            path.display(),
            table_file.display()
        ))
    };
    for (compression, extension) in [
        ("Compressed Data Format", "gdbtable.cdf"),
        ("Smart Data Compression", "gdbtable.sdc"),
    ] {
        if table_path(path, table_number, extension).is_file() {
            return Err(in_layer(format!(
                "the layer is stored in Esri's {compression}, which gdal's OpenFileGDB driver does not read either"
            )));
        }
    }
    let table = Table::open(path, table_number).map_err(in_layer)?;
    let datetimes_in_utc = datetimes_in_utc(path, &catalog, layer).map_err(named)?;
    let crs = match &table.geometry {
        // esri writes this class id for UnknownCoordinateSystem
        Some(geometry) if !geometry.wkt.starts_with('{') => {
            Some(Crs::from_esri_wkt(&geometry.wkt).map_err(|e| in_layer(e.to_string()))?)
        }
        _ => None,
    };
    let features = table
        .rows
        .iter()
        .map(|&(object_id, offset)| {
            table
                .feature(offset, datetimes_in_utc)
                .map_err(|e| in_layer(format!("feature {object_id}: {e}")))
        })
        .collect::<Result<Vec<_>>>()?;
    let ogr_geometry_type = match table.layer_geometry_type {
        0 => "None",
        1 => "Point",
        2 => "MultiPoint",
        3 => "MultiLineString",
        4 => "MultiPolygon",
        other => return Err(in_layer(format!("layer geometry type {other} is not read"))),
    };
    let ogr_field_types = table
        .fields
        .iter()
        .filter_map(|field| ogr_field_type(field.kind).map(|kind| (field.name.clone(), kind)))
        .collect();
    // gdal's OpenFileGDB GetExtent takes the geometry field's stored extent, NaN when it has none
    let extent = table
        .geometry
        .as_ref()
        .filter(|geometry| !table.rows.is_empty() && !geometry.extent[0].is_nan())
        .map(|geometry| {
            let [min_x, min_y, max_x, max_y] = geometry.extent;
            Bbox::new(min_x, min_y, max_x, max_y)
        });
    Ok(FileGdbLayer {
        collection: FeatureCollection { features },
        crs,
        ogr_geometry_type,
        ogr_field_types,
        extent,
    })
}

fn ogr_field_type(kind: FieldKind) -> Option<&'static str> {
    // gdal's OpenFileGDB BuildLayerDefinition gives these field types, and none to the object id and geometry
    Some(match kind {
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

fn private_layer_name(name: &str) -> bool {
    // gdal's OpenFileGDB IsPrivateLayerName hides the GDB_ system tables and the VAT_ raster attribute tables
    let prefix = name.get(..4).map(str::to_ascii_lowercase);
    matches!(prefix.as_deref(), Some("gdb_" | "vat_"))
}

fn table_path(path: &Path, table_number: u64, extension: &str) -> PathBuf {
    path.join(format!("a{table_number:08x}.{extension}"))
}

fn datetimes_in_utc(
    path: &Path,
    catalog: &[(String, u64)],
    layer: &str,
) -> std::result::Result<bool, String> {
    // gdal's OpenFileGDB reads IsTimeInUTC from GDB_Items, which version 9 geodatabases lack
    let Some(&(_, items_number)) = catalog.iter().find(|(name, _)| name == "GDB_Items") else {
        return Ok(false);
    };
    let items = Table::open(path, items_number)?;
    let field = |name: &str, kind: FieldKind| {
        items
            .fields
            .iter()
            .position(|field| field.name == name && field.kind == kind)
            .ok_or_else(|| format!("GDB_Items has no {name} field"))
    };
    let (name_field, definition_field) = (
        field("Name", FieldKind::String)?,
        field("Definition", FieldKind::Xml)?,
    );
    for &(_, offset) in &items.rows {
        let values = items.row_values(offset)?;
        let (RowValue::Text(name), RowValue::Text(definition)) =
            (&values[name_field], &values[definition_field])
        else {
            continue;
        };
        if name != layer {
            continue;
        }
        let document = parse_xml(definition).map_err(|e| format!("GDB_Items {layer}: {e}"))?;
        let flag = document
            .children
            .iter()
            .filter(|info| matches!(info.name.as_str(), "DEFeatureClassInfo" | "DETableInfo"))
            .find_map(|info| info.child("IsTimeInUTC"))
            .map(|flag| flag.text.trim().to_ascii_lowercase());
        // gdal's CPLTestBool reads these as true
        return Ok(matches!(flag.as_deref(), Some("true" | "yes" | "on" | "1")));
    }
    Ok(false)
}

fn catalog(path: &Path) -> std::result::Result<Vec<(String, u64)>, String> {
    // filegdb's GDB_SystemCatalog lists every table, and the table in row n is the file a<n in hex>
    let table = Table::open(path, 1)?;
    let name_field = table
        .fields
        .iter()
        .position(|field| field.name == "Name" && field.kind == FieldKind::String)
        .ok_or("the system catalog has no Name field")?;
    let mut names = Vec::new();
    for &(object_id, offset) in &table.rows {
        let values = table.row_values(offset)?;
        if let Some(RowValue::Text(name)) = values.into_iter().nth(name_field) {
            names.push((name, object_id));
        }
    }
    Ok(names)
}

struct ByteCursor<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> ByteCursor<'a> {
    fn new(bytes: &'a [u8], at: usize) -> ByteCursor<'a> {
        ByteCursor { bytes, at }
    }

    fn take(&mut self, count: usize) -> std::result::Result<&'a [u8], String> {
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

    fn array<const N: usize>(&mut self) -> std::result::Result<[u8; N], String> {
        Ok(self.take(N)?.try_into().expect("take returns N bytes"))
    }

    fn u8(&mut self) -> std::result::Result<u8, String> {
        Ok(self.array::<1>()?[0])
    }

    fn u16(&mut self) -> std::result::Result<u16, String> {
        Ok(u16::from_le_bytes(self.array()?))
    }

    fn u32(&mut self) -> std::result::Result<u32, String> {
        Ok(u32::from_le_bytes(self.array()?))
    }

    fn u64(&mut self) -> std::result::Result<u64, String> {
        Ok(u64::from_le_bytes(self.array()?))
    }

    fn f64(&mut self) -> std::result::Result<f64, String> {
        Ok(f64::from_le_bytes(self.array()?))
    }

    fn varuint(&mut self) -> std::result::Result<u64, String> {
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

    fn varint(&mut self) -> std::result::Result<i64, String> {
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

    fn utf16(&mut self, characters: usize) -> std::result::Result<String, String> {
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

#[derive(Debug, Clone, Copy, PartialEq)]
enum RasterStorage {
    External,
    Managed,
    Inline,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum FieldKind {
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

struct Field {
    name: String,
    kind: FieldKind,
    nullable: bool,
}

struct GeometryField {
    wkt: String,
    x_origin: f64,
    y_origin: f64,
    xy_scale: f64,
    extent: [f64; 4],
}

const FIELD_NULLABLE: u8 = 1;
const FIELD_EDITABLE: u8 = 4;

struct Table {
    bytes: Vec<u8>,
    fields: Vec<Field>,
    geometry: Option<GeometryField>,
    layer_geometry_type: u8,
    strings_are_utf8: bool,
    nullable_count: usize,
    rows: Vec<(u64, u64)>,
}

fn field_kind(code: u8) -> std::result::Result<FieldKind, String> {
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
) -> std::result::Result<(FieldKind, Option<GeometryField>), String> {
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
        // filegdb stores the m and z origins and scales, the xy tolerance, then the m and z tolerances here
        let skipped = 2 * usize::from(has_m_scale) + 2 * usize::from(has_z_scale) + 1;
        let skipped = skipped + usize::from(has_m_scale) + usize::from(has_z_scale);
        cursor.take(8 * skipped)?;
        if geometry {
            let extent = [cursor.f64()?, cursor.f64()?, cursor.f64()?, cursor.f64()?];
            grid = Some(GeometryField {
                wkt,
                x_origin,
                y_origin,
                xy_scale,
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

impl Table {
    fn open(path: &Path, table_number: u64) -> std::result::Result<Table, String> {
        let table_file = table_path(path, table_number, "gdbtable");
        let bytes =
            std::fs::read(&table_file).map_err(|e| format!("{}: {e}", table_file.display()))?;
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
            cursor.utf16(alias_length)?;
            let kind = field_kind(cursor.u8()?)?;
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
                        kind: spatial_kind,
                        nullable: flags & FIELD_NULLABLE != 0,
                    });
                    continue;
                }
                FieldKind::String => {
                    cursor.u32()?;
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
                kind,
                nullable,
            });
        }
        let nullable_count = fields.iter().filter(|field| field.nullable).count();
        let rows = row_offsets(path, table_number, version)?;
        Ok(Table {
            bytes,
            fields,
            geometry,
            layer_geometry_type,
            strings_are_utf8,
            nullable_count,
            rows,
        })
    }

    fn row_values(&self, offset: u64) -> std::result::Result<Vec<RowValue>, String> {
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

    fn field_value(
        &self,
        cursor: &mut ByteCursor,
        kind: FieldKind,
    ) -> std::result::Result<RowValue, String> {
        let sized = |cursor: &mut ByteCursor| -> std::result::Result<Vec<u8>, String> {
            let length = usize::try_from(cursor.varuint()?).map_err(|e| e.to_string())?;
            Ok(cursor.take(length)?.to_vec())
        };
        Ok(match kind {
            FieldKind::ObjectId => RowValue::Null,
            FieldKind::Int16 => RowValue::Json(Value::from(i16::from_le_bytes(cursor.array()?))),
            FieldKind::Int32 => RowValue::Json(Value::from(i32::from_le_bytes(cursor.array()?))),
            FieldKind::Int64 => RowValue::Json(Value::from(i64::from_le_bytes(cursor.array()?))),
            FieldKind::Float32 => {
                RowValue::Json(Value::from(f64::from(f32::from_le_bytes(cursor.array()?))))
            }
            FieldKind::Float64 => RowValue::Json(Value::from(cursor.f64()?)),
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
            FieldKind::Geometry => RowValue::Shape(sized(cursor)?),
            FieldKind::Raster(RasterStorage::Managed) => {
                RowValue::Json(Value::from(i32::from_le_bytes(cursor.array()?)))
            }
            FieldKind::Raster(RasterStorage::External) => {
                let bytes = sized(cursor)?;
                RowValue::Text(ByteCursor::new(&bytes, 0).utf16(bytes.len() / 2)?)
            }
            // binary has no json form
            FieldKind::Binary | FieldKind::Raster(RasterStorage::Inline) => {
                sized(cursor)?;
                RowValue::Null
            }
        })
    }

    fn feature(&self, offset: u64, datetimes_in_utc: bool) -> std::result::Result<Feature, String> {
        let values = self.row_values(offset)?;
        let mut geometry = None;
        let mut properties = HashMap::new();
        for (field, value) in self.fields.iter().zip(values) {
            match (field.kind, value) {
                (
                    FieldKind::ObjectId
                    | FieldKind::Binary
                    | FieldKind::Raster(RasterStorage::Inline),
                    _,
                ) => {}
                (FieldKind::Geometry, RowValue::Shape(shape)) => {
                    let grid = self
                        .geometry
                        .as_ref()
                        .expect("Table::open keeps the geometry field's grid");
                    geometry = shape_geometry(&shape, grid)?;
                }
                (_, RowValue::Json(value)) => {
                    properties.insert(field.name.clone(), value);
                }
                (FieldKind::DateTime, RowValue::Text(text)) if datetimes_in_utc => {
                    properties.insert(field.name.clone(), Value::from(format!("{text}+00:00")));
                }
                (_, RowValue::Text(text)) => {
                    properties.insert(field.name.clone(), Value::from(text));
                }
                (FieldKind::Geometry, RowValue::Null) => {}
                (_, RowValue::Null) => {
                    properties.insert(field.name.clone(), Value::Null);
                }
                (_, RowValue::Shape(_)) => unreachable!("only geometry fields read shapes"),
            }
        }
        Ok(Feature {
            geometry,
            properties,
        })
    }
}

enum RowValue {
    Null,
    Json(Value),
    Text(String),
    Shape(Vec<u8>),
}

fn row_offsets(
    path: &Path,
    table_number: u64,
    version: u32,
) -> std::result::Result<Vec<(u64, u64)>, String> {
    let index_file = table_path(path, table_number, "gdbtablx");
    let bytes = std::fs::read(&index_file).map_err(|e| format!("{}: {e}", index_file.display()))?;
    let in_index = |message: String| format!("{}: {message}", index_file.display());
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

fn iso_datetime(days: f64) -> std::result::Result<String, String> {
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

fn time_of_day(fraction: f64) -> std::result::Result<String, String> {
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

// shapefile shape types, with the general types of esri's extended shape buffer at 50 to 54
const NULL_SHAPE: u64 = 0;
const POINT_SHAPES: [u64; 5] = [1, 9, 11, 21, 52];
const MULTIPOINT_SHAPES: [u64; 5] = [8, 18, 20, 28, 53];
const POLYLINE_SHAPES: [u64; 5] = [3, 10, 13, 23, 50];
const POLYGON_SHAPES: [u64; 5] = [5, 15, 19, 25, 51];
const MULTIPATCH_SHAPES: [u64; 3] = [31, 32, 54];
const CURVE_FLAG: u64 = 0x2000_0000;

fn shape_geometry(
    shape: &[u8],
    grid: &GeometryField,
) -> std::result::Result<Option<FeatureGeometry>, String> {
    let mut cursor = ByteCursor::new(shape, 0);
    let shape_type = cursor.varuint()?;
    let base_type = shape_type & 0xff;
    let coordinate = |dx: i64, dy: i64| {
        Coord::new(
            dx as f64 / grid.xy_scale + grid.x_origin,
            dy as f64 / grid.xy_scale + grid.y_origin,
        )
    };
    if base_type == NULL_SHAPE {
        return Ok(None);
    }
    if POINT_SHAPES.contains(&base_type) {
        let (x, y) = (cursor.varuint()?, cursor.varuint()?);
        // filegdb writes an empty point as zero coordinates
        if x == 0 || y == 0 {
            return Ok(None);
        }
        return Ok(Some(FeatureGeometry::Point(Point(coordinate(
            x as i64 - 1,
            y as i64 - 1,
        )))));
    }
    if MULTIPOINT_SHAPES.contains(&base_type) {
        let count = cursor.varuint()? as usize;
        if count == 0 {
            return Ok(None);
        }
        for _ in 0..4 {
            cursor.varuint()?;
        }
        let points = xy_array(&mut cursor, count, coordinate)?;
        return Ok(Some(FeatureGeometry::MultiPoint(MultiPoint::new(
            points.into_iter().map(Point).collect(),
        ))));
    }
    if MULTIPATCH_SHAPES.contains(&base_type) {
        return Err("a multipatch has no 2d feature form".into());
    }
    let polyline = POLYLINE_SHAPES.contains(&base_type);
    if !polyline && !POLYGON_SHAPES.contains(&base_type) {
        return Err(format!("shape type {shape_type} is not known"));
    }
    let point_count = cursor.varuint()? as usize;
    if point_count == 0 {
        return Ok(None);
    }
    let part_count = cursor.varuint()? as usize;
    if part_count == 0 {
        return Ok(None);
    }
    if shape_type & CURVE_FLAG != 0 && cursor.varuint()? > 0 {
        return Err("the shape has curved segments, which are not read".into());
    }
    for _ in 0..4 {
        cursor.varuint()?;
    }
    let mut part_sizes = Vec::with_capacity(part_count);
    for _ in 1..part_count {
        part_sizes.push(cursor.varuint()? as usize);
    }
    let listed: usize = part_sizes.iter().sum();
    let last = point_count
        .checked_sub(listed)
        .ok_or_else(|| format!("its parts list {listed} points of {point_count}"))?;
    part_sizes.push(last);
    if part_sizes.contains(&0) {
        return Err("a part of the shape has no points".into());
    }
    let mut coords = xy_array(&mut cursor, point_count, coordinate)?.into_iter();
    let parts: Vec<Vec<Coord>> = part_sizes
        .iter()
        .map(|&size| coords.by_ref().take(size).collect())
        .collect();
    if polyline {
        // gdal's OpenFileGDB driver returns every line as a multilinestring and every polygon as a multipolygon
        let lines = parts.into_iter().map(LineString::new).collect();
        return Ok(Some(FeatureGeometry::MultiLineString(
            MultiLineString::new(lines),
        )));
    }
    let polygons = polygons(parts.into_iter().map(Ring::new).collect());
    Ok(Some(FeatureGeometry::MultiPolygon(MultiPolygon::new(
        polygons,
    ))))
}

fn xy_array(
    cursor: &mut ByteCursor,
    count: usize,
    coordinate: impl Fn(i64, i64) -> Coord,
) -> std::result::Result<Vec<Coord>, String> {
    let (mut dx, mut dy) = (0i64, 0i64);
    let mut coords = Vec::with_capacity(count.min(cursor.bytes.len()));
    for _ in 0..count {
        dx = dx.wrapping_add(cursor.varint()?);
        dy = dy.wrapping_add(cursor.varint()?);
        coords.push(coordinate(dx, dy));
    }
    Ok(coords)
}

fn point_in_ring(ring: &[Coord], point: Coord) -> bool {
    // gdal's OGRLinearRing::isPointInRing, a crossing count that leaves points on the boundary undecided
    if ring.len() < 4 {
        return false;
    }
    let mut crossings = 0;
    for pair in ring.windows(2) {
        let (x1, y1) = (pair[1].x - point.x, pair[1].y - point.y);
        let (x2, y2) = (pair[0].x - point.x, pair[0].y - point.y);
        if ((y1 > 0.0) && (y2 <= 0.0)) || ((y2 > 0.0) && (y1 <= 0.0)) {
            let intersection = (x1 * y2 - x2 * y1) / (y2 - y1);
            if intersection > 0.0 {
                crossings += 1;
            }
        }
    }
    crossings % 2 == 1
}

fn point_on_ring_boundary(ring: &[Coord], point: Coord) -> bool {
    // gdal's OGRLinearRing::isPointOnRingBoundary, an exact collinearity test
    if ring.len() < 4 {
        return false;
    }
    ring.windows(2).any(|pair| {
        let (dx1, dy1) = (point.x - pair[1].x, point.y - pair[1].y);
        let (dx2, dy2) = (point.x - pair[0].x, point.y - pair[0].y);
        if dx1 * dy2 - dx2 * dy1 != 0.0 || (dx1 == dx2 && dy1 == dy2) {
            return false;
        }
        let (dx_segment, dy_segment) = (pair[1].x - pair[0].x, pair[1].y - pair[0].y);
        let along = dx2 * dx_segment + dy2 * dy_segment;
        along >= 0.0 && along <= dx_segment * dx_segment + dy_segment * dy_segment
    })
}

fn inside_at_first_probe_off_boundary(
    outer: &[Coord],
    mut probes: impl Iterator<Item = Coord>,
) -> Option<bool> {
    probes
        .find(|&probe| !point_on_ring_boundary(outer, probe))
        .map(|probe| point_in_ring(outer, probe))
}

fn ring_inside(inner: &[Coord], outer: &[Coord]) -> bool {
    // gdal's organizePolygons tries the next vertex, then segment middles, while a probe lies on the outer ring
    if !point_on_ring_boundary(outer, inner[0]) {
        return point_in_ring(outer, inner[0]);
    }
    let vertices = inner
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .map(|pair| pair[1]);
    if let Some(inside) = inside_at_first_probe_off_boundary(outer, vertices) {
        return inside;
    }
    let middles = inner
        .windows(2)
        .filter(|pair| pair[0] != pair[1])
        .map(|pair| Coord::new((pair[0].x + pair[1].x) / 2.0, (pair[0].y + pair[1].y) / 2.0));
    // gdal's organizePolygons leaves a ring whose every probe lies on the other ring outside it
    inner.len() > 2 && inside_at_first_probe_off_boundary(outer, middles) == Some(true)
}

fn envelope_contains(outer: &Envelope, inner: &Envelope) -> bool {
    outer.min_x <= inner.min_x
        && outer.min_y <= inner.min_y
        && outer.max_x >= inner.max_x
        && outer.max_y >= inner.max_y
}

fn polygons(rings: Vec<Ring>) -> Vec<Polygon> {
    // gdal's organizePolygons nests rings by containment, since some files wind exterior rings counterclockwise
    let envelopes: Vec<Envelope> = rings
        .iter()
        .map(|ring| Envelope::from_coords(ring.coords()).expect("shape parts hold points"))
        .collect();
    let mut by_area: Vec<usize> = (0..rings.len()).collect();
    by_area.sort_by(|&a, &b| rings[b].area().total_cmp(&rings[a].area()));
    let mut enclosing: Vec<Option<usize>> = vec![None; rings.len()];
    let mut top_level = vec![true; rings.len()];
    for (position, &ring) in by_area.iter().enumerate().skip(1) {
        let container = by_area[..position].iter().rev().copied().find(|&larger| {
            envelope_contains(&envelopes[larger], &envelopes[ring])
                && ring_inside(rings[ring].coords(), rings[larger].coords())
        });
        // gdal's organizePolygons makes a ring inside a hole an island of its own
        if let Some(larger) = container.filter(|&larger| top_level[larger]) {
            top_level[ring] = false;
            enclosing[ring] = Some(larger);
        }
    }
    let mut holes: Vec<Vec<Ring>> = vec![Vec::new(); rings.len()];
    let mut exteriors = Vec::new();
    let mut rings: Vec<Option<Ring>> = rings.into_iter().map(Some).collect();
    for ring in 0..rings.len() {
        match enclosing[ring] {
            Some(outer) => holes[outer].push(rings[ring].take().expect("each ring is placed once")),
            None => exteriors.push(ring),
        }
    }
    exteriors
        .into_iter()
        .map(|ring| {
            Polygon::new(
                rings[ring].take().expect("each ring is placed once"),
                std::mem::take(&mut holes[ring]),
            )
        })
        .collect()
}
