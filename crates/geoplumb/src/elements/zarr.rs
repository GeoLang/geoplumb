use std::borrow::Cow;
use std::collections::BTreeMap;
use std::io::Read;
use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::prelude::BASE64_STANDARD;
use blusc::{blosc1_cbuffer_sizes, blosc1_decompress};
use projicio_core::iso19111::CfAttributeValue;
use ruzstd::decoding::StreamingDecoder;
use serde_json::Value;
use terrano_core::{RangeRead, SampleFormat};
use zarrs::array::codec::api::{
    CodecPluginV2, CodecPluginV3, CodecTraitsV2, CodecTraitsV3, PartialDecoderCapability,
    PartialEncoderCapability,
};
use zarrs::array::{
    Array, ArrayBytesRaw, ArrayCreateError, ArrayError, ArrayMetadata, BytesRepresentation,
    BytesToBytesCodecTraits, Codec, CodecError, CodecMetadataOptions, CodecOptions, CodecTraits,
    ElementOwned, FillValueMetadata, RecommendedConcurrency,
};
use zarrs::filesystem::FilesystemStore;
use zarrs::metadata::Configuration;
use zarrs::metadata::v2::MetadataV2;
use zarrs::metadata::v3::MetadataV3;
use zarrs::plugin::{ExtensionName, PluginCreateError, ZarrVersion};
use zarrs::storage::byte_range::{ByteRange, ByteRangeIterator};
use zarrs::storage::{
    Bytes, MaybeBytes, MaybeBytesIterator, ReadableStorage, ReadableStorageTraits, StorageError,
    StoreKey,
};

use crate::caps::{Crs, Dtype, ValueKind};
use crate::elements::netcdf::{
    Axis, LeadingIndices, coordinate_axis, grid_mapping_crs, leading_indices, regular_grid,
    time_instants, time_pairing, time_steps,
};
use crate::elements::remote::RemoteRange;
use crate::elements::square_grid::StoredRaster;
use crate::elements::stored_grid::{
    CELL_TOLERANCE, DataVersion, GridArray, GridArraySrc, Packing, StoredBlocks,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, TimeInterval};

type ZarrArray = Array<dyn ReadableStorageTraits>;

pub enum ZarrStore {
    Path(PathBuf),
    Url(String),
}

pub struct ZarrLayer {
    pub array: String,
    pub x_coordinate: Option<String>,
    pub y_coordinate: Option<String>,
    pub select: BTreeMap<String, usize>,
    pub crs: Option<Crs>,
    pub datetime: Option<TimeInterval>,
    pub value_kind: ValueKind,
}

pub type ZarrSrc = GridArraySrc<ZarrBlocks>;

pub struct ZarrBlocks {
    array: ZarrArray,
    stored_type: StoredType,
}

#[derive(Debug, Clone, Copy)]
enum StoredType {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    U64,
    I64,
    F32,
    F64,
}

impl GridArraySrc<ZarrBlocks> {
    // blocking, an http store fetches metadata and coordinates here
    pub fn open(store: &ZarrStore, layer: &ZarrLayer) -> Result<ZarrSrc> {
        ZarrSrc::open_cells(store, layer)?.square_cells()
    }

    pub fn open_cells(store: &ZarrStore, layer: &ZarrLayer) -> Result<StoredRaster<ZarrSrc>> {
        let array_path = format!("/{}", layer.array.trim_start_matches('/'));
        let location = match store {
            ZarrStore::Path(path) => path.display().to_string(),
            ZarrStore::Url(url) => url.clone(),
        };
        let label = format!("{location} array {array_path}");
        let named = |detail: String| Error::Source(format!("{label}: {detail}"));
        let storage: ReadableStorage = match store {
            ZarrStore::Path(path) => {
                Arc::new(FilesystemStore::new(path).map_err(|e| named(e.to_string()))?)
            }
            ZarrStore::Url(url) => Arc::new(ZarrRemoteStore {
                base_url: url.trim_end_matches('/').to_string(),
            }),
        };
        let array =
            ZarrArray::open(storage.clone(), &array_path).map_err(|e| named(e.to_string()))?;
        let stored_type = StoredType::of(&array).map_err(named)?;
        let shape: Vec<usize> = array.shape().iter().map(|&size| size as usize).collect();
        let dimension_count = shape.len();
        if dimension_count < 2 {
            return Err(named(format!(
                "has {dimension_count} dimensions, a grid needs y and x"
            )));
        }
        let names = dimension_names(&array).map_err(named)?;
        let (group, _) = array_path
            .rsplit_once('/')
            .expect("the array path starts with a slash");
        let y_name = layer
            .y_coordinate
            .clone()
            .or_else(|| names[dimension_count - 2].clone())
            .ok_or_else(|| {
                named("the y dimension has no name, name its coordinate in y_coordinate".into())
            })?;
        let x_name = layer
            .x_coordinate
            .clone()
            .or_else(|| names[dimension_count - 1].clone())
            .ok_or_else(|| {
                named("the x dimension has no name, name its coordinate in x_coordinate".into())
            })?;
        let required_coordinate = |name: &str| {
            sibling_array(&storage, group, name)
                .and_then(|found| {
                    found.ok_or_else(|| format!("coordinate array {name} is not in the store"))
                })
                .map_err(named)
        };
        let x_array = required_coordinate(&x_name)?;
        let y_array = required_coordinate(&y_name)?;
        let x_axis = array_axis(&x_array, &x_name).map_err(named)?;
        let y_axis = array_axis(&y_array, &y_name).map_err(named)?;
        if matches!(x_axis, Axis::Latitude) || matches!(y_axis, Axis::Longitude) {
            return Err(named(format!(
                "the last two dimensions {y_name} and {x_name} hold longitude before latitude, \
                 only latitude then longitude is read"
            )));
        }
        let geographic = matches!((&x_axis, &y_axis), (Axis::Longitude, Axis::Latitude));
        let file_crs = match &layer.crs {
            Some(_) => None,
            None => array_grid_mapping_crs(&storage, group, &array).map_err(named)?,
        };
        let crs = match (layer.crs.clone().or(file_crs), geographic) {
            (Some(crs), _) => crs,
            (None, true) => Crs::wgs84(),
            (None, false) => {
                return Err(named(format!(
                    "coordinates {y_name} and {x_name} are not latitude and longitude and the \
                     array has no grid_mapping that gives their crs, pass a crs"
                )));
            }
        };
        if geographic && !crs.is_geographic().map_err(|e| named(e.to_string()))? {
            return Err(named(format!(
                "latitude and longitude coordinates need a geographic crs, not {crs}"
            )));
        }
        let x_values =
            coordinate_values(&x_array, &x_name, shape[dimension_count - 1]).map_err(named)?;
        let y_values =
            coordinate_values(&y_array, &y_name, shape[dimension_count - 2]).map_err(named)?;
        let x_is_longitude = matches!(x_axis, Axis::Longitude);
        let grid =
            regular_grid(&x_name, &x_values, &y_name, &y_values, x_is_longitude).map_err(named)?;

        let leading_names = names[..dimension_count - 2]
            .iter()
            .enumerate()
            .map(|(position, name)| {
                name.clone()
                    .ok_or_else(|| format!("dimension {position} has no name to select it by"))
            })
            .collect::<core::result::Result<Vec<String>, String>>()
            .map_err(named)?;
        let leading_coordinates = leading_names
            .iter()
            .map(|name| sibling_array(&storage, group, name))
            .collect::<core::result::Result<Vec<Option<ZarrArray>>, String>>()
            .map_err(named)?;
        let time_flags = leading_coordinates
            .iter()
            .zip(&leading_names)
            .map(|(coordinate, name)| match coordinate {
                Some(coordinate) => Ok(matches!(array_axis(coordinate, name)?, Axis::Time)),
                None => Ok(false),
            })
            .collect::<core::result::Result<Vec<bool>, String>>()
            .map_err(named)?;
        let LeadingIndices {
            time_position,
            fixed_indices,
        } = leading_indices(
            &leading_names,
            &shape[..dimension_count - 2],
            &time_flags,
            &layer.select,
        )
        .map_err(named)?;
        let time = match time_pairing(time_position, layer.datetime).map_err(named)? {
            None => None,
            Some((position, datetime)) => {
                let name = &leading_names[position];
                let coordinate = leading_coordinates[position]
                    .as_ref()
                    .expect("a time dimension has a coordinate array");
                let values = coordinate_values(coordinate, name, shape[position]).map_err(named)?;
                let instants_ms = time_instants(
                    name,
                    text_attribute(coordinate, name, "units").map_err(named)?,
                    text_attribute(coordinate, name, "calendar").map_err(named)?,
                    &values,
                )
                .map_err(named)?;
                Some(time_steps(datetime, instants_ms).map_err(named)?)
            }
        };

        let packing = packing_of(&array, stored_type).map_err(named)?;
        let scaled = packing.scale_factor.is_some() || packing.add_offset.is_some();
        let dtype = match (
            stored_type.format(),
            scaled,
            packing.missing_values.as_slice(),
        ) {
            (Some(format), false, _) if format.is_float() => {
                Dtype::from_format(format, None::<f64>)?
            }
            (Some(format), false, []) => Dtype::from_format(format, None::<f64>)?,
            (Some(format), false, [missing]) => {
                Dtype::from_format(format, Some(*missing)).map_err(|e| named(e.to_string()))?
            }
            _ => Dtype::F64,
        };

        let (cell_width, cell_height) = (grid.cell_width, grid.cell_height);
        let west_center = match grid.columns_run_west {
            true => grid.first_column_x - (grid.columns - 1) as f64 * cell_width,
            false => grid.first_column_x,
        };
        let north_center = match grid.rows_run_north {
            true => grid.first_row_y + (grid.rows - 1) as f64 * cell_height,
            false => grid.first_row_y,
        };
        let west_edge = west_center - cell_width / 2.0;
        // pulls in EPSG:4326 name longitudes from -180 to 180
        let origin_x = match x_is_longitude && west_edge >= 180.0 - CELL_TOLERANCE * cell_width {
            true => west_edge - 360.0,
            false => west_edge,
        };

        let identity = format!(
            "ZarrSrc store={location:?} array={array_path:?} x_coordinate={x_name:?} \
             y_coordinate={y_name:?} select={:?} crs={crs:?} value_kind={:?} datetime={:?} metadata={}",
            layer.select,
            layer.value_kind,
            layer.datetime,
            array.metadata()
        );
        let origin_y = north_center + cell_height / 2.0;
        let extent = Bbox::new(
            origin_x,
            origin_y - grid.rows as f64 * cell_height,
            origin_x + grid.columns as f64 * cell_width,
            origin_y,
        );
        Ok(GridArraySrc::stored(
            GridArray {
                label,
                blocks: ZarrBlocks { array, stored_type },
                grid,
                extent,
                crs,
                value_kind: layer.value_kind,
                dtype,
                packing,
                fixed_indices,
                time_position,
            },
            time,
            identity,
            DataVersion::Unknown,
        ))
    }
}

impl StoredBlocks for ZarrBlocks {
    fn read_block(&self, subset: &[Range<usize>]) -> core::result::Result<Vec<f64>, String> {
        let subset: Vec<Range<u64>> = subset
            .iter()
            .map(|range| range.start as u64..range.end as u64)
            .collect();
        self.stored_type.read(&self.array, &subset)
    }
}

impl StoredType {
    fn of(array: &ZarrArray) -> core::result::Result<StoredType, String> {
        Ok(match array.data_type().name_v3().as_deref() {
            Some("uint8") => StoredType::U8,
            Some("int8") => StoredType::I8,
            Some("uint16") => StoredType::U16,
            Some("int16") => StoredType::I16,
            Some("uint32") => StoredType::U32,
            Some("int32") => StoredType::I32,
            Some("uint64") => StoredType::U64,
            Some("int64") => StoredType::I64,
            Some("float32") => StoredType::F32,
            Some("float64") => StoredType::F64,
            _ => {
                return Err(format!(
                    "data type {} is not read, only 8 to 64 bit integers, float32 and float64",
                    array.data_type()
                ));
            }
        })
    }

    fn format(self) -> Option<SampleFormat> {
        match self {
            StoredType::U8 => Some(SampleFormat::U8),
            StoredType::I8 => Some(SampleFormat::I8),
            StoredType::U16 => Some(SampleFormat::U16),
            StoredType::I16 => Some(SampleFormat::I16),
            StoredType::U32 => Some(SampleFormat::U32),
            StoredType::I32 => Some(SampleFormat::I32),
            StoredType::F32 => Some(SampleFormat::F32),
            StoredType::F64 => Some(SampleFormat::F64),
            StoredType::U64 | StoredType::I64 => None,
        }
    }

    fn read(
        self,
        array: &ZarrArray,
        subset: &[Range<u64>],
    ) -> core::result::Result<Vec<f64>, String> {
        // zarrs reads chunks on rayon's global pool, and forked python workers hang waiting on its threads
        let pool = rayon::ThreadPoolBuilder::new()
            .build()
            .map_err(|e| e.to_string())?;
        pool.install(|| match self {
            StoredType::U8 => widened::<u8>(array, subset, f64::from),
            StoredType::I8 => widened::<i8>(array, subset, f64::from),
            StoredType::U16 => widened::<u16>(array, subset, f64::from),
            StoredType::I16 => widened::<i16>(array, subset, f64::from),
            StoredType::U32 => widened::<u32>(array, subset, f64::from),
            StoredType::I32 => widened::<i32>(array, subset, f64::from),
            StoredType::U64 => widened::<u64>(array, subset, |value| value as f64),
            StoredType::I64 => widened::<i64>(array, subset, |value| value as f64),
            StoredType::F32 => widened::<f32>(array, subset, f64::from),
            StoredType::F64 => widened::<f64>(array, subset, |value| value),
        })
        .map_err(|e| e.to_string())
    }
}

fn widened<T: ElementOwned>(
    array: &ZarrArray,
    subset: &[Range<u64>],
    widen: fn(T) -> f64,
) -> core::result::Result<Vec<f64>, ArrayError> {
    Ok(array
        .retrieve_array_subset::<Vec<T>>(&subset)?
        .into_iter()
        .map(widen)
        .collect())
}

fn packing_of(array: &ZarrArray, stored_type: StoredType) -> core::result::Result<Packing, String> {
    let attributes = array.attributes();
    let mut missing_values = attribute_numbers(array, "missing_value")?;
    missing_values.extend(fill_value_attribute(array, stored_type)?);
    // xarray masks a zarr v2 array's fill_value as its _FillValue and ignores a v3 one
    if let ArrayMetadata::V2(metadata) = array.metadata()
        && !attributes.contains_key("_FillValue")
    {
        missing_values.extend(metadata.fill_value.as_f64());
    }
    let packing = Packing {
        scale_factor: single_number(array, "scale_factor")?,
        add_offset: single_number(array, "add_offset")?,
        missing_values,
    };
    Ok(match stored_type {
        StoredType::F32 => packing.with_missing_values_as_f32(),
        _ => packing,
    })
}

fn attribute_numbers(array: &ZarrArray, name: &str) -> core::result::Result<Vec<f64>, String> {
    let values: Vec<&Value> = match array.attributes().get(name) {
        None => return Ok(Vec::new()),
        Some(Value::Array(values)) => values.iter().collect(),
        Some(value) => vec![value],
    };
    values
        .into_iter()
        .map(|value| {
            // zarr writes NaN and infinities as strings, which the fill value parser reads
            serde_json::from_value::<FillValueMetadata>(value.clone())
                .ok()
                .and_then(|number| number.as_f64())
                .ok_or_else(|| format!("attribute {name} holds {value}, not a number"))
        })
        .collect()
}

fn fill_value_attribute(
    array: &ZarrArray,
    stored_type: StoredType,
) -> core::result::Result<Option<f64>, String> {
    let is_float = matches!(stored_type, StoredType::F32 | StoredType::F64);
    let text = match array.attributes().get("_FillValue") {
        Some(Value::String(text)) if is_float => text,
        _ => return single_number(array, "_FillValue"),
    };
    // xarray's FillValueCoder writes a float _FillValue as base64 of the value as a little endian f64
    match BASE64_STANDARD.decode(text).map(<[u8; 8]>::try_from) {
        Ok(Ok(bytes)) => Ok(Some(f64::from_le_bytes(bytes))),
        _ => single_number(array, "_FillValue"),
    }
}

fn single_number(array: &ZarrArray, name: &str) -> core::result::Result<Option<f64>, String> {
    match attribute_numbers(array, name)?.as_slice() {
        [] => Ok(None),
        [value] => Ok(Some(*value)),
        values => Err(format!(
            "attribute {name} holds {} values, CF packing takes one",
            values.len()
        )),
    }
}

fn dimension_names(array: &ZarrArray) -> core::result::Result<Vec<Option<String>>, String> {
    let dimension_count = array.dimensionality();
    if let Some(names) = array.dimension_names() {
        return Ok(names.clone());
    }
    // xarray names a zarr v2 array's dimensions in this attribute
    let names = match array.attributes().get("_ARRAY_DIMENSIONS") {
        None => return Ok(vec![None; dimension_count]),
        Some(Value::Array(names)) => names
            .iter()
            .map(|name| match name {
                Value::String(name) => Ok(Some(name.clone())),
                other => Err(format!("_ARRAY_DIMENSIONS holds {other}, not a name")),
            })
            .collect::<core::result::Result<Vec<Option<String>>, String>>()?,
        Some(other) => return Err(format!("_ARRAY_DIMENSIONS is {other}, not a list")),
    };
    if names.len() != dimension_count {
        return Err(format!(
            "_ARRAY_DIMENSIONS names {} dimensions of {dimension_count}",
            names.len()
        ));
    }
    Ok(names)
}

fn sibling_array(
    storage: &ReadableStorage,
    group: &str,
    name: &str,
) -> core::result::Result<Option<ZarrArray>, String> {
    match ZarrArray::open(storage.clone(), &format!("{group}/{name}")) {
        Ok(array) => Ok(Some(array)),
        Err(ArrayCreateError::MissingMetadata) => Ok(None),
        Err(e) => Err(format!("array {name}: {e}")),
    }
}

fn array_grid_mapping_crs(
    storage: &ReadableStorage,
    group: &str,
    array: &ZarrArray,
) -> core::result::Result<Option<Crs>, String> {
    // gdal's ZarrArray::ParseSpecialAttributes keeps no crs when grid_mapping is not a name or names no array
    let Some(Value::String(name)) = array.attributes().get("grid_mapping") else {
        return Ok(None);
    };
    let Some(grid_mapping) = sibling_array(storage, group, name)? else {
        return Ok(None);
    };
    // gdal's ZarrArray::ParseSpecialAttributes hands importFromCF1 the string and numeric attributes and skips the rest
    let attributes: BTreeMap<String, CfAttributeValue> = grid_mapping
        .attributes()
        .iter()
        .filter_map(|(key, value)| {
            let value = match value {
                Value::String(text) => CfAttributeValue::Text(text.clone()),
                Value::Number(number) => CfAttributeValue::Numbers(vec![number.as_f64()?]),
                Value::Array(values) => CfAttributeValue::Numbers(
                    values
                        .iter()
                        .map(Value::as_f64)
                        .collect::<Option<Vec<f64>>>()?,
                ),
                _ => return None,
            };
            Some((key.clone(), value))
        })
        .collect();
    // gdal's zarr driver passes importFromCF1 no coordinate units
    grid_mapping_crs(name, &attributes, None)
}

fn coordinate_values(
    array: &ZarrArray,
    name: &str,
    length: usize,
) -> core::result::Result<Vec<f64>, String> {
    if array.shape() != [length as u64] {
        return Err(format!(
            "coordinate {name} has shape {:?}, its dimension has {length} cells",
            array.shape()
        ));
    }
    StoredType::of(array)
        .map_err(|e| format!("coordinate {name}: {e}"))?
        .read(array, std::slice::from_ref(&(0..length as u64)))
        .map_err(|e| format!("coordinate {name}: {e}"))
}

fn array_axis(array: &ZarrArray, name: &str) -> core::result::Result<Axis, String> {
    Ok(coordinate_axis(
        name,
        text_attribute(array, name, "standard_name")?,
        text_attribute(array, name, "units")?,
    ))
}

fn text_attribute<'a>(
    array: &'a ZarrArray,
    name: &str,
    attribute: &str,
) -> core::result::Result<Option<&'a str>, String> {
    match array.attributes().get(attribute) {
        None => Ok(None),
        Some(Value::String(text)) => Ok(Some(text.as_str())),
        Some(_) => Err(format!("{name} attribute {attribute} is not text")),
    }
}

struct ZarrRemoteStore {
    base_url: String,
}

impl ZarrRemoteStore {
    fn object(&self, key: &StoreKey) -> core::result::Result<RemoteRange, StorageError> {
        RemoteRange::new(format!("{}/{}", self.base_url, key.as_str())).map_err(storage_error)
    }
}

fn storage_error(error: impl std::fmt::Display) -> StorageError {
    StorageError::Other(error.to_string())
}

impl ReadableStorageTraits for ZarrRemoteStore {
    fn get(&self, key: &StoreKey) -> core::result::Result<MaybeBytes, StorageError> {
        let object = self
            .object(key)?
            .read_object(u64::MAX)
            .map_err(storage_error)?;
        Ok(object.map(|bytes| Bytes::copy_from_slice(&bytes)))
    }

    fn get_partial_many<'a>(
        &'a self,
        key: &StoreKey,
        byte_ranges: ByteRangeIterator<'a>,
    ) -> core::result::Result<MaybeBytesIterator<'a>, StorageError> {
        let byte_ranges: Vec<ByteRange> = byte_ranges.collect();
        // zarrs decodes a compressed chunk from this one open range
        if byte_ranges == [ByteRange::FromStart(0, None)] {
            let Some(bytes) = self.get(key)? else {
                return Ok(None);
            };
            return Ok(Some(Box::new(std::iter::once(Ok::<Bytes, StorageError>(
                bytes,
            )))));
        }
        let object = self.object(key)?;
        let bounded: Option<Vec<(u64, u64)>> = byte_ranges
            .iter()
            .map(|range| match range {
                ByteRange::FromStart(offset, Some(length)) => Some((*offset, *length)),
                ByteRange::FromStart(_, None) | ByteRange::Suffix(_) => None,
            })
            .collect();
        let spans = match bounded {
            Some(spans) => spans,
            None => {
                let Some(size) = object.length_if_found().map_err(storage_error)? else {
                    return Ok(None);
                };
                byte_ranges
                    .iter()
                    .map(|range| (range.start(size), range.length(size)))
                    .collect()
            }
        };
        // RemoteRange asks for an inclusive end byte, which an empty span has none of
        let nonempty: Vec<(u64, u64)> = spans
            .iter()
            .copied()
            .filter(|(_, length)| *length > 0)
            .collect();
        let mut bodies = object
            .read_ranges(&nonempty)
            .map_err(storage_error)?
            .into_iter();
        let out: Vec<core::result::Result<Bytes, StorageError>> = spans
            .iter()
            .map(|(_, length)| match length {
                0 => Ok(Bytes::new()),
                _ => Ok(Bytes::from(
                    bodies.next().expect("one body per nonempty span"),
                )),
            })
            .collect();
        Ok(Some(Box::new(out.into_iter())))
    }

    fn size_key(&self, key: &StoreKey) -> core::result::Result<Option<u64>, StorageError> {
        self.object(key)?.length_if_found().map_err(storage_error)
    }

    fn supports_get_partial(&self) -> bool {
        true
    }
}

// zarrs is built without its zstd and blosc features, which link C libraries
#[derive(Debug)]
struct DecodeOnlyCodec {
    name: &'static str,
    decode: fn(&[u8], &BytesRepresentation) -> core::result::Result<Vec<u8>, String>,
    configuration: Option<Configuration>,
}

struct ZstdCodec;

struct BloscCodec;

zarrs::plugin::impl_extension_aliases!(ZstdCodec, v3: "zstd", v2: "zstd");
// zarr-python's numcodecs wrapper writes the v3 name numcodecs.blosc
zarrs::plugin::impl_extension_aliases!(BloscCodec, v3: "blosc", ["numcodecs.blosc"], v2: "blosc");

inventory::submit! {
    CodecPluginV3::new::<ZstdCodec>()
}

inventory::submit! {
    CodecPluginV2::new::<ZstdCodec>()
}

inventory::submit! {
    CodecPluginV3::new::<BloscCodec>()
}

inventory::submit! {
    CodecPluginV2::new::<BloscCodec>()
}

impl ZstdCodec {
    fn codec(configuration: Option<Configuration>) -> Codec {
        Codec::BytesToBytes(Arc::new(DecodeOnlyCodec {
            name: "zstd",
            decode: |encoded, decoded| decode_zstd(encoded, decoded.size().unwrap_or(u64::MAX)),
            configuration,
        }))
    }
}

impl CodecTraitsV3 for ZstdCodec {
    fn create(metadata: &MetadataV3) -> core::result::Result<Codec, PluginCreateError> {
        Ok(ZstdCodec::codec(metadata.configuration().cloned()))
    }
}

impl CodecTraitsV2 for ZstdCodec {
    fn create(metadata: &MetadataV2) -> core::result::Result<Codec, PluginCreateError> {
        Ok(ZstdCodec::codec(Some(metadata.configuration().clone())))
    }
}

impl BloscCodec {
    fn codec(configuration: Option<Configuration>) -> Codec {
        Codec::BytesToBytes(Arc::new(DecodeOnlyCodec {
            name: "blosc",
            decode: decode_blosc,
            configuration,
        }))
    }
}

impl CodecTraitsV3 for BloscCodec {
    fn create(metadata: &MetadataV3) -> core::result::Result<Codec, PluginCreateError> {
        Ok(BloscCodec::codec(metadata.configuration().cloned()))
    }
}

impl CodecTraitsV2 for BloscCodec {
    fn create(metadata: &MetadataV2) -> core::result::Result<Codec, PluginCreateError> {
        Ok(BloscCodec::codec(Some(metadata.configuration().clone())))
    }
}

pub(crate) fn decode_zstd(
    encoded: &[u8],
    largest_size: u64,
) -> core::result::Result<Vec<u8>, String> {
    let mut decoded = Vec::new();
    StreamingDecoder::new(encoded)
        .map_err(|e| format!("zstd chunk: {e}"))?
        .take(largest_size.saturating_add(1))
        .read_to_end(&mut decoded)
        .map_err(|e| format!("zstd chunk: {e}"))?;
    if decoded.len() as u64 > largest_size {
        return Err(format!("zstd chunk is longer than {largest_size} bytes"));
    }
    Ok(decoded)
}

fn decode_blosc(
    encoded: &[u8],
    decoded: &BytesRepresentation,
) -> core::result::Result<Vec<u8>, String> {
    let (size, _, _) = blosc1_cbuffer_sizes(encoded);
    if let Some(largest_size) = decoded.size()
        && size as u64 > largest_size
    {
        return Err(format!(
            "blosc chunk has {size} bytes in its header, longer than {largest_size}"
        ));
    }
    let mut bytes = vec![0; size];
    match blosc1_decompress(encoded, &mut bytes) {
        written if usize::try_from(written) == Ok(size) => Ok(bytes),
        _ => Err("blosc chunk is damaged".into()),
    }
}

impl ExtensionName for DecodeOnlyCodec {
    fn name(&self, _version: ZarrVersion) -> Option<Cow<'static, str>> {
        Some(self.name.into())
    }
}

impl CodecTraits for DecodeOnlyCodec {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }

    fn configuration(
        &self,
        _version: ZarrVersion,
        _options: &CodecMetadataOptions,
    ) -> Option<Configuration> {
        self.configuration.clone()
    }

    fn partial_decoder_capability(&self) -> PartialDecoderCapability {
        PartialDecoderCapability {
            partial_read: false,
            partial_decode: false,
        }
    }

    fn partial_encoder_capability(&self) -> PartialEncoderCapability {
        PartialEncoderCapability {
            partial_encode: false,
        }
    }
}

impl BytesToBytesCodecTraits for DecodeOnlyCodec {
    fn into_dyn(self: Arc<Self>) -> Arc<dyn BytesToBytesCodecTraits> {
        self
    }

    fn recommended_concurrency(
        &self,
        _decoded_representation: &BytesRepresentation,
    ) -> core::result::Result<RecommendedConcurrency, CodecError> {
        Ok(RecommendedConcurrency::new_maximum(1))
    }

    fn encoded_representation(
        &self,
        _decoded_representation: &BytesRepresentation,
    ) -> BytesRepresentation {
        BytesRepresentation::UnboundedSize
    }

    fn encode<'a>(
        &self,
        _decoded_value: ArrayBytesRaw<'a>,
        _options: &CodecOptions,
    ) -> core::result::Result<ArrayBytesRaw<'a>, CodecError> {
        Err(CodecError::Other(format!(
            "{} chunks are read only",
            self.name
        )))
    }

    fn decode<'a>(
        &self,
        encoded_value: ArrayBytesRaw<'a>,
        decoded_representation: &BytesRepresentation,
        _options: &CodecOptions,
    ) -> core::result::Result<ArrayBytesRaw<'a>, CodecError> {
        (self.decode)(&encoded_value, decoded_representation)
            .map(Cow::Owned)
            .map_err(CodecError::Other)
    }
}
