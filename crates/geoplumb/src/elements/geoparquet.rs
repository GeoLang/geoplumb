use std::collections::{BTreeMap, BTreeSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use arrow_array::cast::AsArray;
use arrow_array::types::{
    Float32Type, Float64Type, Int8Type, Int16Type, Int32Type, Int64Type, UInt8Type, UInt16Type,
    UInt32Type, UInt64Type,
};
use arrow_array::{
    Array, ArrayRef, BinaryArray, BooleanArray, Float32Array, Float64Array, Int16Array, Int32Array,
    Int64Array, RecordBatch, StringArray, StructArray,
};
use arrow_schema::{DataType, Field, Fields, Schema};
use bytes::Bytes;
use futures::future::BoxFuture;
use parquet::DecodeResult;
use parquet::arrow::push_decoder::ParquetPushDecoderBuilder;
use parquet::arrow::{ArrowWriter, ProjectionMask, parquet_to_arrow_schema};
use parquet::basic::Compression;
use parquet::file::metadata::{
    KeyValue, PageIndexPolicy, ParquetMetaData, ParquetMetaDataPushDecoder,
};
use parquet::file::properties::WriterProperties;
use parquet::file::statistics::Statistics;
use serde_json::{Value, json};
use terrano_core::RangeRead;
use topoi_core::geojson::FeatureGeometry;

use super::file_stamp;
use super::remote::RemoteRange;
use super::vector::{geometry_envelope, window_fragments};
use crate::caps::{CapsPattern, CapsSet, Constraint, Crs, ResRange, SetField, VectorPattern};
use crate::chunk::{Chunk, VectorChunk, VectorFeature};
use crate::element::Source;
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum PropertyType {
    Boolean,
    Int16,
    Integer,
    Integer64,
    Float32,
    Real,
    String,
}

impl PropertyType {
    fn of_column(data_type: &DataType) -> Option<PropertyType> {
        // the ogr field types gdal's parquet driver gives these arrow types
        match data_type {
            DataType::Boolean => Some(PropertyType::Boolean),
            DataType::Int16 => Some(PropertyType::Int16),
            DataType::Int8 | DataType::UInt8 | DataType::UInt16 | DataType::Int32 => {
                Some(PropertyType::Integer)
            }
            DataType::UInt32 | DataType::Int64 => Some(PropertyType::Integer64),
            DataType::Float32 => Some(PropertyType::Float32),
            DataType::UInt64 | DataType::Float64 => Some(PropertyType::Real),
            DataType::Utf8 | DataType::LargeUtf8 | DataType::Utf8View => Some(PropertyType::String),
            _ => None,
        }
    }

    fn of_value(value: &Value) -> Option<PropertyType> {
        match value {
            Value::Null => None,
            Value::Bool(_) => Some(PropertyType::Boolean),
            Value::Number(number) => Some(match number.as_i64() {
                Some(integer) if i32::try_from(integer).is_ok() => PropertyType::Integer,
                Some(_) => PropertyType::Integer64,
                None => PropertyType::Real,
            }),
            Value::String(_) | Value::Array(_) | Value::Object(_) => Some(PropertyType::String),
        }
    }

    pub fn ogr_name(self) -> &'static str {
        match self {
            PropertyType::Boolean => "Integer(Boolean)",
            PropertyType::Int16 => "Integer(Int16)",
            PropertyType::Integer => "Integer",
            PropertyType::Integer64 => "Integer64",
            PropertyType::Float32 => "Real(Float32)",
            PropertyType::Real => "Real",
            PropertyType::String => "String",
        }
    }

    fn arrow_type(self) -> DataType {
        match self {
            PropertyType::Boolean => DataType::Boolean,
            PropertyType::Int16 => DataType::Int16,
            PropertyType::Integer => DataType::Int32,
            PropertyType::Integer64 => DataType::Int64,
            PropertyType::Float32 => DataType::Float32,
            PropertyType::Real => DataType::Float64,
            PropertyType::String => DataType::Utf8,
        }
    }
}

pub struct GeoparquetSrc {
    file: Arc<GeoparquetFile>,
    extent: Bbox,
    base_resolution: f64,
    crs: Crs,
    geometry_type: &'static str,
    features_count: u64,
}

struct GeoparquetFile {
    location: String,
    path: Option<PathBuf>,
    bytes: Box<dyn RangeRead + Send + Sync>,
    metadata: Arc<ParquetMetaData>,
    geometry_column: String,
    covering_leaf_columns: Option<[usize; 4]>,
    properties: Vec<(String, PropertyType)>,
    projection: ProjectionMask,
    row_groups_read: AtomicU64,
}

impl GeoparquetSrc {
    pub fn open_path(path: impl AsRef<Path>, crs: Option<Crs>) -> Result<Self> {
        let path = path.as_ref();
        let in_file = |e: std::io::Error| Error::Source(format!("{}: {e}", path.display()));
        let file = std::fs::File::open(path).map_err(in_file)?;
        let length = file.metadata().map_err(in_file)?.len();
        GeoparquetSrc::open(
            path.display().to_string(),
            Some(path.to_path_buf()),
            Box::new(file),
            length,
            crs,
        )
    }

    pub fn open_url(url: &str, crs: Option<Crs>) -> Result<Self> {
        let range = RemoteRange::pinned(url)?;
        let length = range.content_length()?;
        GeoparquetSrc::open(url.to_string(), None, Box::new(range), length, crs)
    }

    fn open(
        location: String,
        path: Option<PathBuf>,
        bytes: Box<dyn RangeRead + Send + Sync>,
        length: u64,
        crs: Option<Crs>,
    ) -> Result<Self> {
        let source_error = |message: String| Error::Source(format!("{location}: {message}"));
        let parquet_error = |e: parquet::errors::ParquetError| source_error(e.to_string());
        let mut footer = ParquetMetaDataPushDecoder::try_new(length)
            .map_err(parquet_error)?
            .with_page_index_policy(PageIndexPolicy::Skip);
        let metadata = loop {
            match footer.try_decode().map_err(parquet_error)? {
                DecodeResult::NeedsData(ranges) => {
                    let data = fetch(&*bytes, &ranges).map_err(source_error)?;
                    footer.push_ranges(ranges, data).map_err(parquet_error)?;
                }
                DecodeResult::Data(metadata) => break Arc::new(metadata),
                DecodeResult::Finished => {
                    return Err(source_error("the parquet footer has no metadata".into()));
                }
            }
        };
        let file_metadata = metadata.file_metadata();
        let features_count = u64::try_from(file_metadata.num_rows())
            .map_err(|_| source_error("the parquet footer has a negative row count".into()))?;
        let geo_text = file_metadata
            .key_value_metadata()
            .and_then(|pairs| pairs.iter().find(|pair| pair.key == "geo"))
            .and_then(|pair| pair.value.as_deref())
            .ok_or_else(|| source_error("has no geo metadata, so is not geoparquet".into()))?;
        let geo: Value = serde_json::from_str(geo_text)
            .map_err(|e| source_error(format!("geo metadata: {e}")))?;
        let geometry_column = geo["primary_column"]
            .as_str()
            .ok_or_else(|| source_error("geo metadata names no primary_column".into()))?
            .to_string();
        let column = &geo["columns"][&geometry_column];
        if !column.is_object() {
            return Err(source_error(format!(
                "geo metadata has no entry for the primary column {geometry_column}"
            )));
        }
        let encoding = column["encoding"].as_str().unwrap_or_default();
        if !encoding.eq_ignore_ascii_case("WKB") {
            return Err(source_error(format!(
                "column {geometry_column} is encoded as {encoding:?}, geoplumb reads WKB"
            )));
        }

        let schema =
            parquet_to_arrow_schema(file_metadata.schema_descr(), None).map_err(parquet_error)?;
        let geometry_index = schema
            .index_of(&geometry_column)
            .map_err(|_| source_error(format!("has no column {geometry_column}")))?;
        if !matches!(
            schema.field(geometry_index).data_type(),
            DataType::Binary | DataType::LargeBinary | DataType::BinaryView
        ) {
            return Err(source_error(format!(
                "column {geometry_column} is {}, not binary WKB",
                schema.field(geometry_index).data_type()
            )));
        }

        let descriptor = file_metadata.schema_descr();
        let covering_column = &column["covering"]["bbox"];
        let covering = if covering_column.is_null() {
            None
        } else {
            let leaf = |edge: &str| {
                let parts = covering_column[edge].as_array().ok_or_else(|| {
                    source_error(format!("geo metadata covering bbox has no {edge}"))
                })?;
                (0..descriptor.num_columns())
                    .find(|&leaf| {
                        let path = descriptor.column(leaf).path().parts().to_vec();
                        path.len() == parts.len()
                            && path.iter().zip(parts).all(|(a, b)| b.as_str() == Some(a))
                    })
                    .ok_or_else(|| {
                        source_error(format!("has no covering bbox column {covering_column}"))
                    })
            };
            Some([leaf("xmin")?, leaf("ymin")?, leaf("xmax")?, leaf("ymax")?])
        };
        let covering_root = covering.map(|[xmin, ..]| descriptor.get_column_root_idx(xmin));

        let mut roots = vec![geometry_index];
        let mut properties = Vec::new();
        for (index, field) in schema.fields().iter().enumerate() {
            if index == geometry_index || Some(index) == covering_root {
                continue;
            }
            if let Some(kind) = PropertyType::of_column(field.data_type()) {
                roots.push(index);
                properties.push((field.name().clone(), kind));
            }
        }
        roots.sort_unstable();
        let projection = ProjectionMask::roots(descriptor, roots);

        let row_group_bounds = (0..metadata.num_row_groups())
            .filter_map(|row_group| covering_bounds(&metadata, covering?, row_group))
            .reduce(|a, b| a.union(&b));
        let extent = match column["bbox"].as_array().map(Vec::as_slice) {
            Some([min_x, min_y, max_x, max_y]) | Some([min_x, min_y, _, max_x, max_y, _]) => {
                let number = |value: &Value| {
                    value
                        .as_f64()
                        .ok_or_else(|| source_error(format!("geo metadata bbox holds {value}")))
                };
                Bbox::new(
                    number(min_x)?,
                    number(min_y)?,
                    number(max_x)?,
                    number(max_y)?,
                )
            }
            _ => row_group_bounds.ok_or_else(|| {
                source_error(format!(
                    "column {geometry_column} has no bbox in the geo metadata and no covering bbox statistics"
                ))
            })?,
        };
        let longer_side = extent.width().max(extent.height());
        if longer_side.is_nan() || longer_side <= 0.0 {
            return Err(source_error(format!("has a zero-size extent {extent:?}")));
        }

        let crs = match crs {
            Some(crs) => crs,
            None => geoparquet_crs(column).map_err(|e| source_error(format!("{e}, pass a crs")))?,
        };
        let geometry_types: Vec<&str> = column["geometry_types"]
            .as_array()
            .map(|types| types.iter().filter_map(Value::as_str).collect())
            .unwrap_or_default();

        Ok(GeoparquetSrc {
            file: Arc::new(GeoparquetFile {
                location,
                path,
                bytes,
                metadata,
                geometry_column,
                covering_leaf_columns: covering,
                properties,
                projection,
                row_groups_read: AtomicU64::new(0),
            }),
            extent,
            base_resolution: longer_side / 1024.0,
            crs,
            geometry_type: ogr_geometry_type(&geometry_types),
            features_count,
        })
    }

    pub fn crs(&self) -> &Crs {
        &self.crs
    }

    pub fn features_count(&self) -> u64 {
        self.features_count
    }

    pub fn ogr_geometry_type(&self) -> &'static str {
        self.geometry_type
    }

    pub fn property_types(&self) -> &[(String, PropertyType)] {
        &self.file.properties
    }

    pub fn row_groups_read(&self) -> u64 {
        self.file.row_groups_read.load(Ordering::Relaxed)
    }
}

fn fetch(
    bytes: &(dyn RangeRead + Send + Sync),
    ranges: &[Range<u64>],
) -> std::result::Result<Vec<Bytes>, String> {
    let requests: Vec<(u64, u64)> = ranges
        .iter()
        .map(|range| (range.start, range.end - range.start))
        .collect();
    let fetched = bytes.read_ranges(&requests).map_err(|e| e.to_string())?;
    Ok(fetched.into_iter().map(Bytes::from).collect())
}

fn geoparquet_crs(column: &Value) -> std::result::Result<Crs, String> {
    let Some(crs) = column.get("crs") else {
        // geoparquet reads a missing crs as OGC:CRS84, EPSG:4326 in lon/lat order
        return Ok(Crs::wgs84());
    };
    if crs.is_null() {
        return Err("the geo metadata crs is null, an undefined crs".into());
    }
    if crs["id"]["authority"] == "OGC" && crs["id"]["code"] == "CRS84" {
        return Ok(Crs::wgs84());
    }
    Crs::parse(&crs.to_string()).map_err(|e| e.to_string())
}

fn ogr_geometry_type(types: &[&str]) -> &'static str {
    const NAMES: [&str; 7] = [
        "Point",
        "LineString",
        "Polygon",
        "MultiPoint",
        "MultiLineString",
        "MultiPolygon",
        "GeometryCollection",
    ];
    let name = |text: &str| NAMES.into_iter().find(|name| *name == text);
    // gdal's parquet driver names a layer of a type and its multi form by the multi form
    match types {
        [one] => name(one).unwrap_or("Geometry"),
        [first, second] if format!("Multi{first}") == *second => name(second).unwrap_or("Geometry"),
        [first, second] if format!("Multi{second}") == *first => name(first).unwrap_or("Geometry"),
        _ => "Geometry",
    }
}

fn statistic_range(statistics: Option<&Statistics>) -> Option<(f64, f64)> {
    match statistics? {
        Statistics::Float(values) => {
            Some((f64::from(*values.min_opt()?), f64::from(*values.max_opt()?)))
        }
        Statistics::Double(values) => Some((*values.min_opt()?, *values.max_opt()?)),
        _ => None,
    }
}

fn covering_bounds(
    metadata: &ParquetMetaData,
    [xmin, ymin, xmax, ymax]: [usize; 4],
    row_group: usize,
) -> Option<Bbox> {
    let row_group = metadata.row_group(row_group);
    let range = |leaf: usize| statistic_range(row_group.column(leaf).statistics());
    Some(Bbox::new(
        range(xmin)?.0,
        range(ymin)?.0,
        range(xmax)?.1,
        range(ymax)?.1,
    ))
}

impl GeoparquetFile {
    fn row_group_touches(&self, row_group: usize, window: &Bbox) -> bool {
        let Some(covering) = self.covering_leaf_columns else {
            return true;
        };
        let Some(bounds) = covering_bounds(&self.metadata, covering, row_group) else {
            return true;
        };
        bounds.min_x <= window.max_x
            && bounds.max_x >= window.min_x
            && bounds.min_y <= window.max_y
            && bounds.max_y >= window.min_y
    }

    fn read_window(&self, window: &Bbox) -> Result<Vec<VectorFeature>> {
        let source_error = |message: String| Error::Source(format!("{}: {message}", self.location));
        let parquet_error = |e: parquet::errors::ParquetError| source_error(e.to_string());
        let mut first_row = 0;
        let mut row_ids = Vec::new();
        let mut row_groups = Vec::new();
        for (row_group, metadata) in self.metadata.row_groups().iter().enumerate() {
            let rows = u64::try_from(metadata.num_rows())
                .map_err(|_| source_error(format!("row group {row_group} has negative rows")))?;
            if self.row_group_touches(row_group, window) {
                row_groups.push(row_group);
                row_ids.extend(first_row..first_row + rows);
            }
            first_row += rows;
        }
        self.row_groups_read
            .fetch_add(row_groups.len() as u64, Ordering::Relaxed);
        let mut decoder = ParquetPushDecoderBuilder::try_new_decoder(self.metadata.clone())
            .map_err(parquet_error)?
            .with_row_groups(row_groups)
            .with_projection(self.projection.clone())
            .build()
            .map_err(parquet_error)?;
        let mut row_ids = row_ids.into_iter();
        let mut features = Vec::new();
        loop {
            match decoder.try_decode().map_err(parquet_error)? {
                DecodeResult::NeedsData(ranges) => {
                    let data = fetch(&*self.bytes, &ranges).map_err(source_error)?;
                    decoder.push_ranges(ranges, data).map_err(parquet_error)?;
                }
                DecodeResult::Data(batch) => {
                    self.append_features(&batch, &mut row_ids, window, &mut features)?
                }
                DecodeResult::Finished => return Ok(features),
            }
        }
    }

    fn append_features(
        &self,
        batch: &RecordBatch,
        row_ids: &mut impl Iterator<Item = u64>,
        window: &Bbox,
        features: &mut Vec<VectorFeature>,
    ) -> Result<()> {
        let geometry_column = batch
            .column_by_name(&self.geometry_column)
            .expect("the projection holds the geometry column");
        let geometries: Vec<Option<&[u8]>> = match geometry_column.data_type() {
            DataType::Binary => geometry_column.as_binary::<i32>().iter().collect(),
            DataType::LargeBinary => geometry_column.as_binary::<i64>().iter().collect(),
            _ => geometry_column.as_binary_view().iter().collect(),
        };
        let property_columns: Vec<(&String, &ArrayRef)> = self
            .properties
            .iter()
            .map(|(name, _)| {
                let column = batch
                    .column_by_name(name)
                    .expect("the projection holds every property column");
                (name, column)
            })
            .collect();
        for (row, wkb) in geometries.into_iter().enumerate() {
            let id = row_ids
                .next()
                .expect("the selected row groups hold every decoded row");
            let Some(wkb) = wkb else {
                continue;
            };
            let geometry = topoi_core::read_wkb(wkb)
                .map_err(|e| Error::Source(format!("{} row {id}: geometry: {e}", self.location)))?;
            let envelope = geometry_envelope(&geometry);
            let touches = envelope.min_x <= window.max_x
                && envelope.max_x >= window.min_x
                && envelope.min_y <= window.max_y
                && envelope.max_y >= window.min_y;
            if !touches {
                continue;
            }
            let properties = property_columns
                .iter()
                .map(|(name, column)| ((*name).clone(), json_value(column.as_ref(), row)))
                .collect();
            features.push(VectorFeature {
                id,
                geometry,
                properties,
            });
        }
        Ok(())
    }
}

fn json_value(column: &dyn Array, row: usize) -> Value {
    if column.is_null(row) {
        return Value::Null;
    }
    match column.data_type() {
        DataType::Boolean => column.as_boolean().value(row).into(),
        DataType::Int8 => column.as_primitive::<Int8Type>().value(row).into(),
        DataType::Int16 => column.as_primitive::<Int16Type>().value(row).into(),
        DataType::Int32 => column.as_primitive::<Int32Type>().value(row).into(),
        DataType::Int64 => column.as_primitive::<Int64Type>().value(row).into(),
        DataType::UInt8 => column.as_primitive::<UInt8Type>().value(row).into(),
        DataType::UInt16 => column.as_primitive::<UInt16Type>().value(row).into(),
        DataType::UInt32 => column.as_primitive::<UInt32Type>().value(row).into(),
        DataType::UInt64 => column.as_primitive::<UInt64Type>().value(row).into(),
        DataType::Float32 => f64::from(column.as_primitive::<Float32Type>().value(row)).into(),
        DataType::Float64 => column.as_primitive::<Float64Type>().value(row).into(),
        DataType::Utf8 => column.as_string::<i32>().value(row).into(),
        DataType::LargeUtf8 => column.as_string::<i64>().value(row).into(),
        DataType::Utf8View => column.as_string_view().value(row).into(),
        other => unreachable!("PropertyType::of_column keeps no {other} column"),
    }
}

impl Source for GeoparquetSrc {
    fn identity(&self) -> String {
        let file = &self.file;
        let stamp = match &file.path {
            Some(path) => file_stamp(path),
            None => "file=none".into(),
        };
        format!(
            "GeoparquetSrc location={:?} rows={} row_groups={} properties={:?} base_resolution={:?} crs={:?} {stamp}",
            file.location,
            file.metadata.file_metadata().num_rows(),
            file.metadata.num_row_groups(),
            file.properties,
            self.base_resolution,
            self.crs,
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Vector(VectorPattern {
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.base_resolution),
            chunk_px: SetField::Any,
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.extent.min_x,
            origin_y: self.extent.max_y,
            base_resolution: self.base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let file = self.file.clone();
        let req = *req;
        let (base_resolution, crs) = (self.base_resolution, self.crs.clone());
        Box::pin(async move {
            crate::engine::offload(move || {
                let features = file.read_window(&req.bbox)?;
                let fragments = window_fragments(features, &req, base_resolution);
                Ok(Chunk::Vector(VectorChunk::new(
                    fragments,
                    req.bbox,
                    req.resolution,
                    crs,
                )))
            })
            .await
        })
    }
}

const GEOMETRY_COLUMN: &str = "geometry";
const COVERING_COLUMN: &str = "geometry_bbox";
// gdal's parquet driver default ROW_GROUP_SIZE
const ROW_GROUP_ROWS: usize = 65536;

fn geoparquet_type_name(geometry: &FeatureGeometry) -> (u8, &'static str) {
    match geometry {
        FeatureGeometry::Point(_) => (1, "Point"),
        FeatureGeometry::LineString(_) => (2, "LineString"),
        FeatureGeometry::Polygon(_) => (3, "Polygon"),
        FeatureGeometry::MultiPoint(_) => (4, "MultiPoint"),
        FeatureGeometry::MultiLineString(_) => (5, "MultiLineString"),
        FeatureGeometry::MultiPolygon(_) => (6, "MultiPolygon"),
        FeatureGeometry::GeometryCollection(_) => (7, "GeometryCollection"),
    }
}

fn float_below(value: f64) -> f32 {
    // gdal's parquet driver rounds a float32 covering bbox outward
    let rounded = value as f32;
    if f64::from(rounded) > value {
        rounded.next_down()
    } else {
        rounded
    }
}

fn float_above(value: f64) -> f32 {
    let rounded = value as f32;
    if f64::from(rounded) < value {
        rounded.next_up()
    } else {
        rounded
    }
}

fn property_array<'a>(
    kind: PropertyType,
    values: impl Iterator<Item = Option<&'a Value>>,
) -> ArrayRef {
    let values = values.map(|value| value.filter(|value| !value.is_null()));
    let integer = |value: &Value| {
        value
            .as_i64()
            .or_else(|| value.as_bool().map(i64::from))
            .expect("an integer column holds only integers and booleans")
    };
    let real = |value: &Value| {
        value
            .as_f64()
            .or_else(|| value.as_bool().map(f64::from))
            .expect("a real column holds only numbers and booleans")
    };
    match kind {
        PropertyType::Boolean => Arc::new(BooleanArray::from(
            values
                .map(|value| {
                    value.map(|value| {
                        value
                            .as_bool()
                            .expect("a boolean column holds only booleans")
                    })
                })
                .collect::<Vec<_>>(),
        )),
        PropertyType::Int16 => Arc::new(Int16Array::from(
            values
                .map(|value| {
                    value.map(|value| {
                        i16::try_from(integer(value))
                            .expect("an int16 column holds only int16 values")
                    })
                })
                .collect::<Vec<_>>(),
        )),
        PropertyType::Integer => Arc::new(Int32Array::from(
            values
                .map(|value| {
                    value.map(|value| {
                        i32::try_from(integer(value))
                            .expect("an integer column holds only i32 values")
                    })
                })
                .collect::<Vec<_>>(),
        )),
        PropertyType::Integer64 => Arc::new(Int64Array::from(
            values.map(|value| value.map(integer)).collect::<Vec<_>>(),
        )),
        PropertyType::Float32 => Arc::new(Float32Array::from(
            values
                .map(|value| value.map(|value| real(value) as f32))
                .collect::<Vec<_>>(),
        )),
        PropertyType::Real => Arc::new(Float64Array::from(
            values.map(|value| value.map(real)).collect::<Vec<_>>(),
        )),
        PropertyType::String => Arc::new(StringArray::from(
            values
                .map(|value| {
                    value.map(|value| match value {
                        Value::String(text) => text.clone(),
                        other => other.to_string(),
                    })
                })
                .collect::<Vec<_>>(),
        )),
    }
}

pub fn write_geoparquet(path: &Path, features: &[VectorFeature], crs: &Crs) -> Result<()> {
    let write_error = |message: String| Error::Write(format!("{}: {message}", path.display()));
    let mut columns: BTreeMap<&str, Option<PropertyType>> = BTreeMap::new();
    for feature in features {
        for (name, value) in &feature.properties {
            let seen = columns.entry(name.as_str()).or_default();
            // ogr's geojson driver widens a field's type in PropertyType's order
            *seen = (*seen).max(PropertyType::of_value(value));
        }
    }
    for reserved in [GEOMETRY_COLUMN, COVERING_COLUMN] {
        if columns.contains_key(reserved) {
            return Err(write_error(format!(
                "property {reserved} has the name of a geoparquet column, rename the property"
            )));
        }
    }

    let mut fields = Vec::new();
    let mut arrays = Vec::new();
    for (name, kind) in columns {
        // ogr types a field holding only nulls as a string
        let kind = kind.unwrap_or(PropertyType::String);
        fields.push(Field::new(name, kind.arrow_type(), true));
        arrays.push(property_array(
            kind,
            features.iter().map(|feature| feature.properties.get(name)),
        ));
    }

    let envelopes: Vec<_> = features
        .iter()
        .map(|feature| geometry_envelope(&feature.geometry))
        .collect();
    let wkb: Vec<Vec<u8>> = features
        .iter()
        .map(|feature| topoi_core::write_wkb(&feature.geometry))
        .collect();
    fields.push(Field::new(GEOMETRY_COLUMN, DataType::Binary, true));
    arrays.push(Arc::new(BinaryArray::from_iter_values(&wkb)));

    let edge_fields: Fields = ["xmin", "ymin", "xmax", "ymax"]
        .into_iter()
        .map(|name| Field::new(name, DataType::Float32, false))
        .collect();
    // geometry_envelope gives an empty geometry an infinite envelope
    let finite: Vec<bool> = envelopes.iter().map(|e| e.min_x.is_finite()).collect();
    let edge = |value: &dyn Fn(&topoi_core::Envelope) -> f32| -> ArrayRef {
        Arc::new(Float32Array::from_iter_values(envelopes.iter().map(
            |envelope| {
                if envelope.min_x.is_finite() {
                    value(envelope)
                } else {
                    0.0
                }
            },
        )))
    };
    let covering = StructArray::new(
        edge_fields.clone(),
        vec![
            edge(&|e| float_below(e.min_x)),
            edge(&|e| float_below(e.min_y)),
            edge(&|e| float_above(e.max_x)),
            edge(&|e| float_above(e.max_y)),
        ],
        Some(finite.into()),
    );
    fields.push(Field::new(
        COVERING_COLUMN,
        DataType::Struct(edge_fields),
        true,
    ));
    arrays.push(Arc::new(covering));

    let geometry_types: BTreeSet<(u8, &str)> = features
        .iter()
        .map(|feature| geoparquet_type_name(&feature.geometry))
        .collect();
    let mut column = json!({
        "encoding": "WKB",
        "geometry_types": geometry_types.into_iter().map(|(_, name)| name).collect::<Vec<_>>(),
        "covering": {"bbox": {
            "xmin": [COVERING_COLUMN, "xmin"],
            "ymin": [COVERING_COLUMN, "ymin"],
            "xmax": [COVERING_COLUMN, "xmax"],
            "ymax": [COVERING_COLUMN, "ymax"],
        }},
    });
    let extent = envelopes
        .iter()
        .filter(|e| e.min_x.is_finite())
        .copied()
        .reduce(|a, b| a.union(&b));
    if let Some(extent) = extent {
        column["bbox"] = json!([extent.min_x, extent.min_y, extent.max_x, extent.max_y]);
    }
    // gdal's parquet driver leaves out the crs of EPSG:4326 data, which geoparquet reads as OGC:CRS84
    if crs.epsg() != Some(4326) {
        column["crs"] = serde_json::from_str(crs.definition())
            .map_err(|e| write_error(format!("the projjson of {crs}: {e}")))?;
    }
    let geo = json!({
        "version": "1.1.0",
        "primary_column": GEOMETRY_COLUMN,
        "columns": {GEOMETRY_COLUMN: column},
    });

    let schema = Arc::new(Schema::new(fields));
    let batch =
        RecordBatch::try_new(schema.clone(), arrays).map_err(|e| write_error(e.to_string()))?;
    let properties = WriterProperties::builder()
        .set_compression(Compression::SNAPPY)
        .set_max_row_group_row_count(Some(ROW_GROUP_ROWS))
        .set_key_value_metadata(Some(vec![KeyValue::new(
            "geo".to_string(),
            geo.to_string(),
        )]))
        .build();
    let file = std::fs::File::create(path).map_err(|e| write_error(e.to_string()))?;
    let parquet_error = |e: parquet::errors::ParquetError| write_error(e.to_string());
    let mut writer = ArrowWriter::try_new(file, schema, Some(properties)).map_err(parquet_error)?;
    writer.write(&batch).map_err(parquet_error)?;
    writer.close().map_err(parquet_error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gdal_names_a_type_and_its_multi_form_by_the_multi_form() {
        assert_eq!(
            ogr_geometry_type(&["Polygon", "MultiPolygon"]),
            "MultiPolygon"
        );
        assert_eq!(ogr_geometry_type(&["MultiPoint", "Point"]), "MultiPoint");
        assert_eq!(ogr_geometry_type(&["LineString"]), "LineString");
        assert_eq!(ogr_geometry_type(&["Point", "Polygon"]), "Geometry");
        assert_eq!(ogr_geometry_type(&[]), "Geometry");
    }

    #[test]
    fn covering_floats_hold_the_double_envelope() {
        let value = 0.1_f64;
        assert!(f64::from(float_below(value)) <= value);
        assert!(f64::from(float_above(value)) >= value);
        assert_eq!(float_below(1.5), 1.5);
        assert_eq!(float_above(1.5), 1.5);
    }

    #[test]
    fn values_widen_in_gdal_geojson_order() {
        let widest = [json!(true), json!(3), json!(1_i64 << 40), json!(0.5)]
            .iter()
            .map(PropertyType::of_value)
            .fold(None, |a, b| a.max(b));
        assert_eq!(widest, Some(PropertyType::Real));
    }
}
