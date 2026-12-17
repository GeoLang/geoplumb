use std::path::Path;
use std::sync::Arc;

use projicio_core::iso19111::CfAttributeValue;
use serde_json::{Map, Value, json};
use terrano_core::{Nodata, TypedBand};
use zarrs::array::codec::GzipCodec;
use zarrs::array::{Array, ArrayBuilder, ArrayBytes, ArrayError, FillValue, data_type};
use zarrs::filesystem::FilesystemStore;
use zarrs::group::GroupBuilder;

use crate::bands::{nodata_bytes, sample_bytes};
use crate::caps::{Dtype, gdal_type_name};
use crate::elements::cf_grid::{CF_CONVENTIONS, CfAxis, CfGrid, band_variable_name};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::export::{COG_TILE_PX, GeoreferencedGrid, OutputCells};
use crate::graph::NodeId;
use crate::window::TimeInterval;

// zarr-python's default for its gzip codec
const GZIP_LEVEL: u32 = 5;

fn failed(error: impl std::fmt::Display) -> Error {
    Error::Write(format!("zarr: {error}"))
}

fn attribute_json(value: &CfAttributeValue) -> Value {
    match value {
        CfAttributeValue::Text(text) => json!(text),
        CfAttributeValue::Numbers(numbers) => match numbers.as_slice() {
            [number] => json!(number),
            numbers => json!(numbers),
        },
    }
}

fn store_coordinate(store: &Arc<FilesystemStore>, axis: &CfAxis) -> Result<()> {
    let length = axis.coordinates.len() as u64;
    let array = ArrayBuilder::new(vec![length], vec![length], data_type::float64(), f64::NAN)
        .dimension_names(Some([axis.name]))
        .attributes(Map::from_iter([
            ("standard_name".to_string(), json!(axis.standard_name)),
            ("units".to_string(), json!(axis.units)),
        ]))
        .build(store.clone(), &format!("/{}", axis.name))
        .map_err(failed)?;
    array.store_metadata().map_err(failed)?;
    array
        .store_array_subset(&array.subset_all(), axis.coordinates.as_slice())
        .map_err(failed)
}

fn store_grid_mapping(store: &Arc<FilesystemStore>, cf_grid: &CfGrid) -> Result<()> {
    ArrayBuilder::new(vec![], Vec::<u64>::new(), data_type::int32(), 0i32)
        .attributes(Map::from_iter(
            cf_grid
                .grid_mapping
                .iter()
                .map(|(name, value)| (name.clone(), attribute_json(value))),
        ))
        .build(store.clone(), &format!("/{}", cf_grid.grid_mapping_name))
        .and_then(|array| Ok(array.store_metadata()?))
        .map_err(failed)
}

fn complex_fill_value(dtype: Dtype) -> FillValue {
    let nodata = dtype.declared_nodata().unwrap_or(Nodata::F64(0.0));
    let bytes = nodata_bytes(dtype.format(), nodata).expect("a complex band has an f64 nodata");
    FillValue::new(bytes)
}

fn band_array(
    store: &Arc<FilesystemStore>,
    band: usize,
    dtype: Dtype,
    cells: &OutputCells<'_>,
    cf_grid: &CfGrid,
) -> Result<Array<FilesystemStore>> {
    let (data_type, fill_value) = match dtype {
        Dtype::U8 { nodata } => (
            data_type::uint8(),
            FillValue::from(nodata.unwrap_or_default()),
        ),
        Dtype::I8 { nodata } => (
            data_type::int8(),
            FillValue::from(nodata.unwrap_or_default()),
        ),
        Dtype::U16 { nodata } => (
            data_type::uint16(),
            FillValue::from(nodata.unwrap_or_default()),
        ),
        Dtype::I16 { nodata } => (
            data_type::int16(),
            FillValue::from(nodata.unwrap_or_default()),
        ),
        Dtype::U32 { nodata } => (
            data_type::uint32(),
            FillValue::from(nodata.unwrap_or_default()),
        ),
        Dtype::I32 { nodata } => (
            data_type::int32(),
            FillValue::from(nodata.unwrap_or_default()),
        ),
        Dtype::F32 => (data_type::float32(), FillValue::from(f32::NAN)),
        Dtype::F64 => (data_type::float64(), FillValue::from(f64::NAN)),
        Dtype::I64 { nodata } => (
            data_type::int64(),
            FillValue::from(nodata.unwrap_or_default()),
        ),
        Dtype::U64 { nodata } => (
            data_type::uint64(),
            FillValue::from(nodata.unwrap_or_default()),
        ),
        Dtype::CF32 { .. } => (data_type::complex64(), complex_fill_value(dtype)),
        Dtype::CF64 { .. } => (data_type::complex128(), complex_fill_value(dtype)),
        Dtype::CI16 { .. } | Dtype::CI32 { .. } => {
            return Err(Error::Write(format!(
                "zarr has no {} arrays",
                gdal_type_name(dtype.format())
            )));
        }
    };
    let mut attributes =
        Map::from_iter([("grid_mapping".to_string(), json!(cf_grid.grid_mapping_name))]);
    // xarray and geoplumb read the nodata value of a v3 array from this attribute and not from fill_value
    if let Some(nodata) = dtype.declared_nodata() {
        let nodata = match nodata {
            Nodata::F64(value) if dtype.format().integer_range().is_some() => json!(value as i64),
            Nodata::F64(value) => json!(value),
            Nodata::I64(value) => json!(value),
            Nodata::U64(value) => json!(value),
        };
        attributes.insert("_FillValue".into(), nodata);
    }
    let chunk_px = COG_TILE_PX as u64;
    let array = ArrayBuilder::new(
        vec![cells.grid.rows as u64, cells.grid.cols as u64],
        vec![chunk_px, chunk_px],
        data_type,
        fill_value,
    )
    .bytes_to_bytes_codecs(vec![Arc::new(GzipCodec::new(GZIP_LEVEL).map_err(failed)?)])
    .dimension_names(Some([cf_grid.y.name, cf_grid.x.name]))
    .attributes(attributes)
    .build(store.clone(), &format!("/{}", band_variable_name(band)))
    .map_err(failed)?;
    array.store_metadata().map_err(failed)?;
    Ok(array)
}

fn store_rows(
    array: &Array<FilesystemStore>,
    first_row: usize,
    band: &TypedBand,
) -> core::result::Result<(), ArrayError> {
    let (first_row, columns) = (first_row as u64, array.shape()[1]);
    let subset = [first_row..first_row + band.height() as u64, 0..columns];
    let subset = subset.as_slice();
    match band {
        TypedBand::U8 { samples, .. } => array.store_array_subset(&subset, samples.values()),
        TypedBand::I8 { samples, .. } => array.store_array_subset(&subset, samples.values()),
        TypedBand::U16 { samples, .. } => array.store_array_subset(&subset, samples.values()),
        TypedBand::I16 { samples, .. } => array.store_array_subset(&subset, samples.values()),
        TypedBand::U32 { samples, .. } => array.store_array_subset(&subset, samples.values()),
        TypedBand::I32 { samples, .. } => array.store_array_subset(&subset, samples.values()),
        TypedBand::F32(samples) => array.store_array_subset(&subset, samples.values()),
        TypedBand::F64(raster) => array.store_array_subset(&subset, raster.data()),
        TypedBand::I64 { samples, .. } => array.store_array_subset(&subset, samples.values()),
        TypedBand::U64 { samples, .. } => array.store_array_subset(&subset, samples.values()),
        TypedBand::CF32 { .. } | TypedBand::CF64 { .. } => {
            array.store_array_subset(&subset, ArrayBytes::new_flen(sample_bytes(band)))
        }
        TypedBand::CI16 { .. } | TypedBand::CI32 { .. } => {
            unreachable!("band_array refuses complex integers before a strip is read")
        }
    }
}

pub async fn write_zarr(
    engine: &Engine,
    node: NodeId,
    georeferenced: impl Into<GeoreferencedGrid>,
    time: Option<TimeInterval>,
    directory: &Path,
) -> Result<()> {
    let georeferenced = georeferenced.into();
    let cells = OutputCells::new(engine, node, georeferenced.grid, time)?;
    cells.refuse_palette("zarr")?;
    let cf_grid = CfGrid::new(&georeferenced, &cells.caps.crs)?;
    let store = Arc::new(FilesystemStore::new(directory).map_err(failed)?);
    GroupBuilder::new()
        .attributes(Map::from_iter([(
            "Conventions".to_string(),
            json!(CF_CONVENTIONS),
        )]))
        .build(store.clone(), "/")
        .map_err(failed)?
        .store_metadata()
        .map_err(failed)?;
    store_grid_mapping(&store, &cf_grid)?;
    store_coordinate(&store, &cf_grid.y)?;
    store_coordinate(&store, &cf_grid.x)?;
    let arrays = (0..usize::from(cells.caps.bands))
        .map(|band| {
            let dtype = cells.caps.dtypes.band(band);
            band_array(&store, band, dtype, &cells, &cf_grid)
        })
        .collect::<Result<Vec<_>>>()?;
    cells
        .for_each_strip(|first_row, strip| {
            for (array, band) in arrays.iter().zip(strip.bands.bands()) {
                store_rows(array, first_row, band).map_err(failed)?;
            }
            Ok(())
        })
        .await
}
