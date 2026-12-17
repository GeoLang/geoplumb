use std::collections::{BTreeMap, HashMap};
use std::fs::File;
use std::io::{BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use flatgeobuf::geozero::{ColumnValue, FeatureProcessor, GeomProcessor, PropertyProcessor};
use flatgeobuf::packed_r_tree::PackedRTree;
use flatgeobuf::{ColumnType, FgbCrs, FgbWriter, FgbWriterOptions, GeometryType};
use futures::future::BoxFuture;
use projicio_core::iso19111::{WktDialect, WktLayout};
use projicio_core::registry::CrsCode;
use serde_json::Value;
use terrano_core::RangeRead;
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

use super::file_stamp;
use super::remote::RemoteRange;
use super::vector::window_fragments;
use crate::caps::{CapsPattern, CapsSet, Constraint, Crs, ResRange, SetField, VectorPattern};
use crate::chunk::{Chunk, VectorChunk, VectorFeature};
use crate::element::Source;
use crate::error::{Error, Result};
use crate::spill::Fnv1a;
use crate::window::{Bbox, GridSpec, WindowReq};

pub struct FlatgeobufSrc {
    file: Arc<FlatgeobufFile>,
    extent: Bbox,
    base_resolution: f64,
    crs: Crs,
}

struct FlatgeobufFile {
    // the path or url every error names
    name: String,
    path: Option<PathBuf>,
    bytes: Box<dyn RangeRead + Send + Sync>,
    length: u64,
    layer: String,
    geometry_type: GeometryType,
    columns: Vec<(String, ColumnType)>,
    features_count: u64,
    index_node_size: u16,
    index_offset: u64,
    features_offset: u64,
    header_digest: u64,
    features_read: AtomicU64,
}

const MAGIC_LENGTH: usize = 8;
const MAJOR_VERSION: u8 = 3;

impl FlatgeobufSrc {
    pub fn open_path(path: impl AsRef<Path>, crs: Option<Crs>) -> Result<Self> {
        let path = path.as_ref();
        let named = |e: std::io::Error| Error::Source(format!("{}: {e}", path.display()));
        let file = File::open(path).map_err(named)?;
        let length = file.metadata().map_err(named)?.len();
        Self::open(
            path.display().to_string(),
            Some(path.to_path_buf()),
            Box::new(file),
            length,
            crs,
        )
    }

    pub fn open_url(url: &str, crs: Option<Crs>) -> Result<Self> {
        // RemoteRange::pinned and content_length each send one blocking HEAD request
        let range = RemoteRange::pinned(url)?;
        let length = range.content_length()?;
        Self::open(url.to_string(), None, Box::new(range), length, crs)
    }

    fn open(
        name: String,
        path: Option<PathBuf>,
        bytes: Box<dyn RangeRead + Send + Sync>,
        length: u64,
        crs: Option<Crs>,
    ) -> Result<Self> {
        let source_error = |message: String| Error::Source(format!("{name}: {message}"));
        let mut reader = BlockReader::new(&*bytes, length);
        let mut magic = [0; MAGIC_LENGTH];
        reader
            .read_exact(&mut magic)
            .map_err(|e| source_error(e.to_string()))?;
        // flatgeobuf's magic bytes are "fgb", the major version, "fgb" and the patch version
        if &magic[..3] != b"fgb" || &magic[4..7] != b"fgb" || magic[3] != MAJOR_VERSION {
            return Err(source_error(format!(
                "is not a flatgeobuf version {MAJOR_VERSION} file"
            )));
        }
        let mut size_bytes = [0; 4];
        reader
            .read_exact(&mut size_bytes)
            .map_err(|e| source_error(e.to_string()))?;
        let header_size = u64::from(u32::from_le_bytes(size_bytes));
        if header_size > length - reader.position {
            return Err(source_error(format!(
                "the {header_size} byte header runs past the end of the file"
            )));
        }
        let mut header_bytes = size_bytes.to_vec();
        header_bytes.resize(4 + header_size as usize, 0);
        reader
            .read_exact(&mut header_bytes[4..])
            .map_err(|e| source_error(e.to_string()))?;
        let header = flatgeobuf::size_prefixed_root_as_header(&header_bytes)
            .map_err(|e| source_error(format!("header: {e}")))?;

        let geometry_type = header.geometry_type();
        if geometry_type.0 > GeometryType::GeometryCollection.0 {
            return Err(source_error(format!(
                "geometry type {} is not read, only points, lines, polygons, their multi types \
                 and collections",
                geometry_type.variant_name().unwrap_or("unknown")
            )));
        }
        let features_count = header.features_count();
        let index_node_size = header.index_node_size();
        if index_node_size == 0 {
            return Err(source_error(
                "has no spatial index, which ogr2ogr -f FlatGeobuf writes by default".into(),
            ));
        }
        let index_offset = (MAGIC_LENGTH as u64) + 4 + header_size;
        // flatgeobuf's index_size saturates at usize::MAX for a count too large to index
        let features_offset = usize::try_from(features_count)
            .ok()
            .map(|count| PackedRTree::index_size(count, index_node_size) as u64)
            .and_then(|index_size| index_offset.checked_add(index_size))
            .filter(|&offset| offset <= length)
            .ok_or_else(|| {
                source_error(format!(
                    "the spatial index of {features_count} features runs past the end of the file"
                ))
            })?;

        let envelope: Vec<f64> = header
            .envelope()
            .map(|envelope| envelope.iter().collect())
            .unwrap_or_default();
        let [min_x, min_y, max_x, max_y, ..] = envelope[..] else {
            return Err(source_error("the header has no envelope".into()));
        };
        let longer_side = (max_x - min_x).max(max_y - min_y);
        if !longer_side.is_finite() || longer_side <= 0.0 {
            return Err(source_error(format!(
                "the header envelope {envelope:?} has no area"
            )));
        }

        let crs = match crs {
            Some(crs) => crs,
            None => {
                header_crs(header.crs()).map_err(|e| source_error(format!("{e}, pass a crs")))?
            }
        };
        let columns = header
            .columns()
            .map(|columns| {
                columns
                    .iter()
                    .map(|column| (column.name().to_string(), column.type_()))
                    .collect()
            })
            .unwrap_or_default();
        let layer = header.name().unwrap_or_default().to_string();
        let mut digest = Fnv1a::new();
        digest.update(&header_bytes);

        Ok(FlatgeobufSrc {
            file: Arc::new(FlatgeobufFile {
                name,
                path,
                bytes,
                length,
                layer,
                geometry_type,
                columns,
                features_count,
                index_node_size,
                index_offset,
                features_offset,
                header_digest: digest.finish(),
                features_read: AtomicU64::new(0),
            }),
            extent: Bbox::new(min_x, min_y, max_x, max_y),
            // VecSrc takes the same base resolution when it has no segment lengths
            base_resolution: longer_side / 1024.0,
            crs,
        })
    }

    pub fn layer(&self) -> &str {
        &self.file.layer
    }

    pub fn features_count(&self) -> u64 {
        self.file.features_count
    }

    pub fn crs(&self) -> &Crs {
        &self.crs
    }

    pub fn ogr_geometry_type(&self) -> &'static str {
        match self.file.geometry_type {
            GeometryType::Unknown => "Geometry",
            known => known
                .variant_name()
                .expect("open refuses a geometry type past GeometryCollection"),
        }
    }

    pub fn ogr_field_types(&self) -> Result<Vec<(&str, &'static str)>> {
        self.file
            .columns
            .iter()
            .map(|(name, column_type)| {
                // the field types gdal's FlatGeobuf toOGRFieldType returns
                let ogr_type = match *column_type {
                    ColumnType::Bool => "Integer(Boolean)",
                    ColumnType::Short => "Integer(Int16)",
                    ColumnType::Byte | ColumnType::UByte | ColumnType::UShort | ColumnType::Int => {
                        "Integer"
                    }
                    ColumnType::UInt | ColumnType::Long => "Integer64",
                    ColumnType::ULong | ColumnType::Double => "Real",
                    ColumnType::Float => "Real(Float32)",
                    ColumnType::String | ColumnType::Json => "String",
                    ColumnType::DateTime => "DateTime",
                    ColumnType::Binary => "Binary",
                    unknown => {
                        return Err(Error::Source(format!(
                            "{}: column {name} has the unknown type {}",
                            self.file.name, unknown.0
                        )));
                    }
                };
                Ok((name.as_str(), ogr_type))
            })
            .collect()
    }

    pub fn features_read(&self) -> u64 {
        self.file.features_read.load(Ordering::Relaxed)
    }
}

fn header_crs(crs: Option<flatgeobuf::Crs>) -> std::result::Result<Crs, String> {
    let Some(crs) = crs else {
        return Err("the header has no crs".into());
    };
    // gdal's OGRFlatGeobufLayer reads the epsg code where the organization is EPSG or missing, else the wkt
    let epsg = crs.org().is_none_or(|org| org.eq_ignore_ascii_case("EPSG"));
    if epsg
        && let Ok(code) = u32::try_from(crs.code())
        && code != 0
    {
        return Crs::from_code_or_replacement(CrsCode::Epsg(code)).map_err(|e| e.to_string());
    }
    match crs.wkt() {
        Some(wkt) => Crs::parse(wkt).map_err(|e| e.to_string()),
        None => Err("the header crs has no epsg code and no wkt".into()),
    }
}

const BLOCK_BYTES: u64 = 64 << 10;

struct BlockReader<'a> {
    bytes: &'a (dyn RangeRead + Send + Sync),
    length: u64,
    position: u64,
    block_start: u64,
    block: Vec<u8>,
}

impl<'a> BlockReader<'a> {
    fn new(bytes: &'a (dyn RangeRead + Send + Sync), length: u64) -> Self {
        BlockReader {
            bytes,
            length,
            position: 0,
            block_start: 0,
            block: Vec::new(),
        }
    }
}

impl Read for BlockReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        if self.position >= self.length || buffer.is_empty() {
            return Ok(0);
        }
        let block_end = self.block_start + self.block.len() as u64;
        if self.position < self.block_start || self.position >= block_end {
            let start = self.position / BLOCK_BYTES * BLOCK_BYTES;
            let length = BLOCK_BYTES.min(self.length - start);
            self.block = self
                .bytes
                .read_range(start, length)
                .map_err(std::io::Error::other)?;
            self.block_start = start;
        }
        let offset = (self.position - self.block_start) as usize;
        let count = buffer.len().min(self.block.len() - offset);
        buffer[..count].copy_from_slice(&self.block[offset..offset + count]);
        self.position += count as u64;
        Ok(count)
    }
}

impl Seek for BlockReader<'_> {
    fn seek(&mut self, to: SeekFrom) -> std::io::Result<u64> {
        let position = match to {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
        };
        self.position = position.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "seek before the start of the file",
            )
        })?;
        Ok(self.position)
    }
}

impl FlatgeobufFile {
    fn query(&self, bbox: &Bbox) -> Result<Vec<VectorFeature>> {
        let io_error = |e: std::io::Error| Error::Source(format!("{}: {e}", self.name));
        let mut reader = BlockReader::new(&*self.bytes, self.length);
        reader
            .seek(SeekFrom::Start(self.index_offset))
            .map_err(io_error)?;
        let hits = PackedRTree::stream_search(
            &mut reader,
            self.features_count as usize,
            self.index_node_size,
            bbox.min_x,
            bbox.min_y,
            bbox.max_x,
            bbox.max_y,
        )
        .map_err(|e| Error::Source(format!("{} spatial index: {e}", self.name)))?;
        let mut features = Vec::with_capacity(hits.len());
        for hit in hits {
            let feature_error = |message: String| {
                Error::Source(format!("{} feature {}: {message}", self.name, hit.index))
            };
            reader
                .seek(SeekFrom::Start(self.features_offset + hit.offset as u64))
                .map_err(io_error)?;
            let mut size_bytes = [0; 4];
            reader.read_exact(&mut size_bytes).map_err(io_error)?;
            let size = u64::from(u32::from_le_bytes(size_bytes));
            if size > self.length - reader.position {
                return Err(feature_error(format!(
                    "its {size} bytes run past the end of the file"
                )));
            }
            // flatbuffers' verifier measures f64 alignment from the start of the size prefix
            let mut buffer = size_bytes.to_vec();
            buffer.resize(4 + size as usize, 0);
            reader.read_exact(&mut buffer[4..]).map_err(io_error)?;
            self.features_read.fetch_add(1, Ordering::Relaxed);
            let feature = flatgeobuf::size_prefixed_root_as_feature(&buffer)
                .map_err(|e| feature_error(e.to_string()))?;
            if feature.columns().is_some() {
                return Err(feature_error(
                    "has columns of its own, which are not read".into(),
                ));
            }
            // VecSrc drops a feature with no geometry the same way
            let Some(geometry) = feature.geometry() else {
                continue;
            };
            let geometry = read_geometry(&geometry, self.geometry_type).map_err(feature_error)?;
            let bytes = feature.properties().map_or(&[][..], |bytes| bytes.bytes());
            let properties = read_properties(bytes, &self.columns).map_err(feature_error)?;
            features.push(VectorFeature {
                id: hit.index as u64,
                geometry,
                properties,
            });
        }
        Ok(features)
    }
}

fn read_coords(geometry: &flatgeobuf::Geometry) -> std::result::Result<Vec<Coord>, String> {
    let xy: Vec<f64> = geometry
        .xy()
        .map(|xy| xy.iter().collect())
        .unwrap_or_default();
    let (pairs, rest) = xy.as_chunks::<2>();
    if !rest.is_empty() {
        return Err("the geometry has an odd number of xy values".into());
    }
    Ok(pairs.iter().map(|[x, y]| Coord::new(*x, *y)).collect())
}

fn read_parts(geometry: &flatgeobuf::Geometry) -> std::result::Result<Vec<Vec<Coord>>, String> {
    let coords = read_coords(geometry)?;
    let Some(ends) = geometry.ends() else {
        return Ok(vec![coords]);
    };
    let mut start = 0;
    ends.iter()
        .map(|end| {
            let end = end as usize;
            let part = coords
                .get(start..end)
                .ok_or("the geometry's part ends are out of order or past its coordinates")?;
            start = end;
            Ok(part.to_vec())
        })
        .collect()
}

fn read_polygon(geometry: &flatgeobuf::Geometry) -> std::result::Result<Polygon, String> {
    let mut rings = read_parts(geometry)?.into_iter().map(Ring::new);
    let exterior = rings.next().unwrap_or_else(|| Ring::new(Vec::new()));
    Ok(Polygon::new(exterior, rings.collect()))
}

fn read_geometry(
    geometry: &flatgeobuf::Geometry,
    layer_type: GeometryType,
) -> std::result::Result<FeatureGeometry, String> {
    let geometry_type = match layer_type {
        GeometryType::Unknown => geometry.type_(),
        known => known,
    };
    let parts = || geometry.parts().into_iter().flatten();
    Ok(match geometry_type {
        GeometryType::Point => {
            let coords = read_coords(geometry)?;
            let coord = coords.first().ok_or("the point has no coordinates")?;
            FeatureGeometry::Point(Point(*coord))
        }
        GeometryType::MultiPoint => FeatureGeometry::MultiPoint(MultiPoint::new(
            read_coords(geometry)?.into_iter().map(Point).collect(),
        )),
        GeometryType::LineString => {
            FeatureGeometry::LineString(LineString::new(read_coords(geometry)?))
        }
        GeometryType::MultiLineString => FeatureGeometry::MultiLineString(MultiLineString::new(
            read_parts(geometry)?
                .into_iter()
                .map(LineString::new)
                .collect(),
        )),
        GeometryType::Polygon => FeatureGeometry::Polygon(read_polygon(geometry)?),
        GeometryType::MultiPolygon => FeatureGeometry::MultiPolygon(MultiPolygon::new(
            parts()
                .map(|part| read_polygon(&part))
                .collect::<std::result::Result<_, _>>()?,
        )),
        GeometryType::GeometryCollection => FeatureGeometry::GeometryCollection(
            parts()
                .map(|part| read_geometry(&part, GeometryType::Unknown))
                .collect::<std::result::Result<_, _>>()?,
        ),
        other => {
            return Err(format!(
                "geometry type {} is not read",
                other.variant_name().unwrap_or("unknown")
            ));
        }
    })
}

fn take<'a>(
    bytes: &'a [u8],
    offset: &mut usize,
    length: usize,
) -> std::result::Result<&'a [u8], String> {
    let value = offset
        .checked_add(length)
        .and_then(|end| bytes.get(*offset..end))
        .ok_or("a property value runs past the end of the feature's properties")?;
    *offset += length;
    Ok(value)
}

fn take_array<const N: usize>(
    bytes: &[u8],
    offset: &mut usize,
) -> std::result::Result<[u8; N], String> {
    Ok(take(bytes, offset, N)?
        .try_into()
        .expect("take returns N bytes"))
}

fn take_sized<'a>(bytes: &'a [u8], offset: &mut usize) -> std::result::Result<&'a [u8], String> {
    let length = u32::from_le_bytes(take_array(bytes, offset)?) as usize;
    take(bytes, offset, length)
}

fn read_properties(
    bytes: &[u8],
    columns: &[(String, ColumnType)],
) -> std::result::Result<HashMap<String, Value>, String> {
    // flatgeobuf leaves a null value out of the feature, where geojson writes null
    let mut properties: HashMap<String, Value> = columns
        .iter()
        .filter(|(_, column_type)| *column_type != ColumnType::Binary)
        .map(|(name, _)| (name.clone(), Value::Null))
        .collect();
    let mut offset = 0;
    // the flatgeobuf crate reads past one trailing byte some files hold after a binary value
    while offset + 1 < bytes.len() {
        let column = u16::from_le_bytes(take_array(bytes, &mut offset)?) as usize;
        let (name, column_type) = columns.get(column).ok_or_else(|| {
            format!(
                "a property names column {column} of a header with {} columns",
                columns.len()
            )
        })?;
        let value = match *column_type {
            ColumnType::Bool => Value::Bool(take_array::<1>(bytes, &mut offset)?[0] != 0),
            ColumnType::Byte => Value::from(i8::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::UByte => Value::from(u8::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::Short => Value::from(i16::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::UShort => Value::from(u16::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::Int => Value::from(i32::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::UInt => Value::from(u32::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::Long => Value::from(i64::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::ULong => Value::from(u64::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::Float => Value::from(f64::from(f32::from_le_bytes(take_array(
                bytes,
                &mut offset,
            )?))),
            ColumnType::Double => Value::from(f64::from_le_bytes(take_array(bytes, &mut offset)?)),
            ColumnType::String | ColumnType::Json | ColumnType::DateTime => {
                let text = take_sized(bytes, &mut offset)?;
                Value::from(std::str::from_utf8(text).map_err(|e| format!("column {name}: {e}"))?)
            }
            // binary has no json form
            ColumnType::Binary => {
                take_sized(bytes, &mut offset)?;
                continue;
            }
            unknown => return Err(format!("column {name} has the unknown type {}", unknown.0)),
        };
        properties.insert(name.clone(), value);
    }
    Ok(properties)
}

impl Source for FlatgeobufSrc {
    fn identity(&self) -> String {
        let file = &self.file;
        let stamp = match &file.path {
            Some(path) => file_stamp(path),
            None => format!("file_bytes={}", file.length),
        };
        format!(
            "FlatgeobufSrc name={:?} header={:016x} base_resolution={:?} crs={:?} {stamp}",
            file.name, file.header_digest, self.base_resolution, self.crs
        )
    }

    fn identity_names_data_version(&self) -> bool {
        self.file.path.is_some()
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
                let fragments = window_fragments(file.query(&req.bbox)?, &req, base_resolution);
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

fn value_column_type(value: &Value) -> Option<ColumnType> {
    match value {
        Value::Null => None,
        Value::Bool(_) => Some(ColumnType::Bool),
        Value::Number(number) => Some(match number.as_i64() {
            Some(integer) if i32::try_from(integer).is_ok() => ColumnType::Int,
            Some(_) => ColumnType::Long,
            None => ColumnType::Double,
        }),
        Value::String(_) | Value::Array(_) | Value::Object(_) => Some(ColumnType::String),
    }
}

fn merged_column_type(a: ColumnType, b: ColumnType) -> ColumnType {
    match (a, b) {
        (a, b) if a == b => a,
        (ColumnType::Int, ColumnType::Long) | (ColumnType::Long, ColumnType::Int) => {
            ColumnType::Long
        }
        (ColumnType::Int | ColumnType::Long, ColumnType::Double)
        | (ColumnType::Double, ColumnType::Int | ColumnType::Long) => ColumnType::Double,
        _ => ColumnType::String,
    }
}

fn layer_geometry_type(geometry: &FeatureGeometry) -> GeometryType {
    match geometry {
        FeatureGeometry::Point(_) => GeometryType::Point,
        FeatureGeometry::LineString(_) => GeometryType::LineString,
        FeatureGeometry::Polygon(_) => GeometryType::Polygon,
        FeatureGeometry::MultiPoint(_) => GeometryType::MultiPoint,
        FeatureGeometry::MultiLineString(_) => GeometryType::MultiLineString,
        FeatureGeometry::MultiPolygon(_) => GeometryType::MultiPolygon,
        FeatureGeometry::GeometryCollection(_) => GeometryType::GeometryCollection,
    }
}

type GeozeroResult = flatgeobuf::geozero::error::Result<()>;

fn write_line(
    coords: &[Coord],
    processor: &mut impl GeomProcessor,
    tagged: bool,
    index: usize,
) -> GeozeroResult {
    processor.linestring_begin(tagged, coords.len(), index)?;
    for (coord_index, coord) in coords.iter().enumerate() {
        processor.xy(coord.x, coord.y, coord_index)?;
    }
    processor.linestring_end(tagged, index)
}

fn write_polygon(
    polygon: &Polygon,
    processor: &mut impl GeomProcessor,
    tagged: bool,
    index: usize,
) -> GeozeroResult {
    processor.polygon_begin(tagged, 1 + polygon.interiors().len(), index)?;
    write_line(polygon.exterior().coords(), processor, false, 0)?;
    for (ring_index, ring) in polygon.interiors().iter().enumerate() {
        write_line(ring.coords(), processor, false, ring_index + 1)?;
    }
    processor.polygon_end(tagged, index)
}

fn write_geometry(
    geometry: &FeatureGeometry,
    processor: &mut impl GeomProcessor,
    index: usize,
) -> GeozeroResult {
    match geometry {
        FeatureGeometry::Point(point) => {
            processor.point_begin(index)?;
            processor.xy(point.0.x, point.0.y, 0)?;
            processor.point_end(index)
        }
        FeatureGeometry::MultiPoint(points) => {
            processor.multipoint_begin(points.points().len(), index)?;
            for (point_index, point) in points.points().iter().enumerate() {
                processor.xy(point.0.x, point.0.y, point_index)?;
            }
            processor.multipoint_end(index)
        }
        FeatureGeometry::LineString(line) => write_line(line.coords(), processor, true, index),
        FeatureGeometry::MultiLineString(lines) => {
            processor.multilinestring_begin(lines.linestrings().len(), index)?;
            for (line_index, line) in lines.linestrings().iter().enumerate() {
                write_line(line.coords(), processor, false, line_index)?;
            }
            processor.multilinestring_end(index)
        }
        FeatureGeometry::Polygon(polygon) => write_polygon(polygon, processor, true, index),
        FeatureGeometry::MultiPolygon(polygons) => {
            processor.multipolygon_begin(polygons.polygons().len(), index)?;
            for (polygon_index, polygon) in polygons.polygons().iter().enumerate() {
                write_polygon(polygon, processor, false, polygon_index)?;
            }
            processor.multipolygon_end(index)
        }
        FeatureGeometry::GeometryCollection(members) => {
            processor.geometrycollection_begin(members.len(), index)?;
            for (member_index, member) in members.iter().enumerate() {
                write_geometry(member, processor, member_index)?;
            }
            processor.geometrycollection_end(index)
        }
    }
}

pub fn write_flatgeobuf(
    out: impl Write,
    layer: &str,
    features: &[VectorFeature],
    crs: &Crs,
) -> Result<()> {
    let write_error =
        |message: String| Error::Write(format!("flatgeobuf layer {layer}: {message}"));
    let mut column_types: BTreeMap<&str, Option<ColumnType>> = BTreeMap::new();
    for feature in features {
        for (name, value) in &feature.properties {
            let seen = column_types.entry(name.as_str()).or_default();
            *seen = match (*seen, value_column_type(value)) {
                (Some(a), Some(b)) => Some(merged_column_type(a, b)),
                (a, b) => a.or(b),
            };
        }
    }
    // ogr types a field holding only nulls as a string
    let columns: Vec<(&str, ColumnType)> = column_types
        .into_iter()
        .map(|(name, column_type)| (name, column_type.unwrap_or(ColumnType::String)))
        .collect();
    let mut geometry_types = features
        .iter()
        .map(|feature| layer_geometry_type(&feature.geometry));
    let geometry_type = match geometry_types.next() {
        Some(first) if geometry_types.all(|other| other == first) => first,
        _ => GeometryType::Unknown,
    };
    let reference_system = crs.projicio()?;
    let wkt = reference_system
        .to_wkt_with_axes(WktDialect::Wkt2_2019, WktLayout::SingleLine)
        .map_err(|e| write_error(format!("no well-known text for {crs}: {e}")))?;
    let code = crs
        .epsg()
        .map(|code| {
            i32::try_from(code).map_err(|_| write_error(format!("{crs} does not fit an i32 code")))
        })
        .transpose()?;
    let options = FgbWriterOptions {
        write_index: true,
        // flatgeobuf's FeatureWriter takes a mixed layer's type per feature only with detection off
        detect_type: false,
        promote_to_multi: false,
        crs: FgbCrs {
            org: code.map(|_| "EPSG"),
            code: code.unwrap_or(0),
            name: Some(reference_system.name()),
            wkt: Some(&wkt),
            ..Default::default()
        },
        ..Default::default()
    };
    let flatgeobuf_error = |e: flatgeobuf::Error| write_error(e.to_string());
    let geozero_error = |e: flatgeobuf::geozero::error::GeozeroError| write_error(e.to_string());
    let mut writer =
        FgbWriter::create_with_options(layer, geometry_type, options).map_err(flatgeobuf_error)?;
    for (name, column_type) in &columns {
        writer.add_column(name, *column_type, |_, _| {});
    }
    for (feature_index, feature) in features.iter().enumerate() {
        write_geometry(&feature.geometry, &mut writer, 0).map_err(geozero_error)?;
        for (column_index, (name, column_type)) in columns.iter().enumerate() {
            let Some(value) = feature
                .properties
                .get(*name)
                .filter(|value| !value.is_null())
            else {
                continue;
            };
            let text;
            let column_value = match (*column_type, value) {
                (ColumnType::Bool, value) => {
                    ColumnValue::Bool(value.as_bool().expect("a bool column holds only booleans"))
                }
                (ColumnType::Int, value) => ColumnValue::Int(
                    value
                        .as_i64()
                        .and_then(|integer| i32::try_from(integer).ok())
                        .expect("an int column holds only i32 numbers"),
                ),
                (ColumnType::Long, value) => ColumnValue::Long(
                    value
                        .as_i64()
                        .expect("a long column holds only i64 numbers"),
                ),
                (ColumnType::Double, value) => {
                    ColumnValue::Double(value.as_f64().expect("a double column holds only numbers"))
                }
                (_, Value::String(string)) => ColumnValue::String(string),
                (_, other) => {
                    text = other.to_string();
                    ColumnValue::String(&text)
                }
            };
            writer
                .property(column_index, name, &column_value)
                .map_err(geozero_error)?;
        }
        writer
            .feature_end(feature_index as u64)
            .map_err(geozero_error)?;
    }
    let mut out = BufWriter::new(out);
    writer.write(&mut out).map_err(flatgeobuf_error)?;
    out.flush().map_err(|e| write_error(e.to_string()))
}
