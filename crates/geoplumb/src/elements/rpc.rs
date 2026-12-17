use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::{self, File};
use std::io::Read;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::executor::block_on;
use futures::future::BoxFuture;
use projicio_core::Coord3d;
use projicio_core::iso19111;
use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::operation_factory::{
    CandidateOperation, CrsToCrsOptions, GridAvailabilityUse, crs_to_crs_operations,
    operations_with_known_grids_available,
};
use terrano_core::{CogReader, Nodata, RangeRead, Raster, RpcCoefficients, TypedBand};

use crate::bands::{RasterBands, narrowed, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask, RasterPattern,
    ResRange, SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{Source, Transform};
use crate::elements::cog::{image_file_version, open_local_tiff};
use crate::elements::dimap::dimap_scene;
use crate::elements::reflectance::{digital_globe_reflectance_scales, dimap_reflectance_scales};
use crate::elements::reproject::{ImagePixelTransform, converted, suggested_warp_output};
use crate::elements::scene_image::SceneImage;
use crate::elements::til::til_scene;
use crate::elements::translate::LinearScale;
use crate::elements::xml::{Element, parse_xml};
use crate::error::{Error, Result};
use crate::resample::{Kernel, Resampling, ScaleWindow, kernel_scale, resampled_bands};
use crate::window::{Bbox, ChunkKey, DirtyArea, GridSpec, MAX_LEVEL, MIN_LEVEL, WindowReq};

pub fn rpc_coefficients<R: RangeRead>(
    image: &Path,
    reader: &CogReader<R>,
) -> Result<Option<RpcCoefficients>> {
    if let Some(coefficients) = sidecar_rpc_coefficients(image)? {
        return Ok(Some(coefficients));
    }
    let coefficients = reader
        .rpc_coefficients()
        .map_err(|e| in_file(image, e.to_string()))?;
    Ok(coefficients.map(rounded_like_gdal_metadata))
}

pub(crate) fn in_file(path: &Path, message: String) -> Error {
    Error::Source(format!("{}: {message}", path.display()))
}

pub(crate) fn sidecar_rpc_coefficients(image: &Path) -> Result<Option<RpcCoefficients>> {
    let stem = image
        .file_stem()
        .and_then(|stem| stem.to_str())
        .ok_or_else(|| in_file(image, "has no file name".to_string()))?;
    // gdal's DigitalGlobe reader comes first and reads the .RPB
    if let Some(rpb) = sibling(image, &format!("{stem}.RPB"))? {
        return sidecar_coefficients(&rpb, rpb_metadata).map(Some);
    }
    let xml = sibling(image, &format!("{stem}.XML"))?;
    let digital_globe_xml = match &xml {
        Some(xml) => starts_with_text(xml, "<isd>")?,
        None => false,
    };
    let imd = sibling(image, &format!("{stem}.IMD"))?.is_some();
    // gdal's DigitalGlobe reader takes an image with an .IMD or an <isd> XML beside it, and the readers of _rpc.txt never look
    if imd || digital_globe_xml {
        return match xml {
            Some(xml) => isd_coefficients(&xml),
            None => Ok(None),
        };
    }
    let Some(text) = sibling(image, &format!("{stem}_rpc.txt"))? else {
        return Ok(None);
    };
    sidecar_coefficients(&text, rpc_text_metadata).map(Some)
}

fn only_child_ignoring_case<'a>(
    element: &'a Element,
    name: &str,
) -> std::result::Result<&'a Element, String> {
    let mut named = element
        .children
        .iter()
        .filter(|child| child.name.eq_ignore_ascii_case(name));
    match (named.next(), named.next()) {
        (Some(child), None) => Ok(child),
        (None, _) => Err(format!("has no <{name}> in <{}>", element.name)),
        (Some(_), Some(_)) => Err(format!("has more than one <{name}> in <{}>", element.name)),
    }
}

fn isd_coefficients(xml: &Path) -> Result<Option<RpcCoefficients>> {
    let text = fs::read_to_string(xml).map_err(|e| in_file(xml, e.to_string()))?;
    let document = parse_xml(&text).map_err(|message| in_file(xml, message))?;
    // gdal's GDALMDReaderDigitalGlobe takes the first <RPB> under the root, and an XML without one gives no RPCs
    let Some(rpb) = document
        .children
        .first()
        .and_then(|root| root.descendant_ignoring_case("RPB"))
    else {
        return Ok(None);
    };
    isd_metadata(rpb)
        .and_then(|metadata| coefficients_from_metadata(&metadata))
        .map(Some)
        .map_err(|message| in_file(xml, message))
}

fn isd_metadata(rpb: &Element) -> std::result::Result<RpcMetadata, String> {
    let image = only_child_ignoring_case(rpb, "IMAGE")?;
    let field = |keyword: &str| {
        keyword
            .strip_prefix("IMAGE.")
            .expect("every .RPB keyword is under IMAGE")
            .to_string()
    };
    let mut metadata = RpcMetadata::new();
    let (singles, lists) = RPC_METADATA_NAMES.split_at(SINGLE_VALUE_NAMES);
    for &(name, keyword) in singles {
        match only_child_ignoring_case(image, &field(keyword)) {
            Ok(element) => {
                metadata.insert(name, element.text.clone());
            }
            Err(_) if is_error_estimate(name) => {}
            Err(message) => return Err(message),
        }
    }
    for &(name, keyword) in lists {
        let field = field(keyword);
        // gdal's LoadRPBXmlNode reads each coefficient list from <fieldList><field>
        let list = only_child_ignoring_case(image, &format!("{field}List"))?;
        metadata.insert(name, only_child_ignoring_case(list, &field)?.text.clone());
    }
    Ok(metadata)
}

fn sidecar_coefficients(
    path: &Path,
    metadata: fn(&str) -> std::result::Result<RpcMetadata, String>,
) -> Result<RpcCoefficients> {
    let text = fs::read_to_string(path).map_err(|e| in_file(path, e.to_string()))?;
    metadata(&text)
        .and_then(|metadata| coefficients_from_metadata(&metadata))
        .map_err(|message| in_file(path, message))
}

pub(crate) fn sibling(image: &Path, name: &str) -> Result<Option<PathBuf>> {
    let directory = match image.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let entries = fs::read_dir(directory).map_err(|e| in_file(directory, e.to_string()))?;
    for entry in entries {
        let entry = entry.map_err(|e| in_file(directory, e.to_string()))?;
        // gdal matches sidecar names against the directory listing without regard to case
        if entry
            .file_name()
            .to_str()
            .is_some_and(|file_name| file_name.eq_ignore_ascii_case(name))
        {
            return Ok(Some(entry.path()));
        }
    }
    Ok(None)
}

fn starts_with_text(path: &Path, text: &str) -> Result<bool> {
    // gdal's GDALCheckFileHeader searches the first 256 bytes
    let mut head = Vec::with_capacity(256);
    File::open(path)
        .and_then(|file| file.take(256).read_to_end(&mut head))
        .map_err(|e| in_file(path, e.to_string()))?;
    Ok(head
        .windows(text.len())
        .any(|window| window == text.as_bytes()))
}

// gdal's RPC metadata names in GDALLoadRPBFile's order, each with its .RPB keyword
const RPC_METADATA_NAMES: [(&str, &str); 16] = [
    ("ERR_BIAS", "IMAGE.errBias"),
    ("ERR_RAND", "IMAGE.errRand"),
    ("LINE_OFF", "IMAGE.lineOffset"),
    ("SAMP_OFF", "IMAGE.sampOffset"),
    ("LAT_OFF", "IMAGE.latOffset"),
    ("LONG_OFF", "IMAGE.longOffset"),
    ("HEIGHT_OFF", "IMAGE.heightOffset"),
    ("LINE_SCALE", "IMAGE.lineScale"),
    ("SAMP_SCALE", "IMAGE.sampScale"),
    ("LAT_SCALE", "IMAGE.latScale"),
    ("LONG_SCALE", "IMAGE.longScale"),
    ("HEIGHT_SCALE", "IMAGE.heightScale"),
    ("LINE_NUM_COEFF", "IMAGE.lineNumCoef"),
    ("LINE_DEN_COEFF", "IMAGE.lineDenCoef"),
    ("SAMP_NUM_COEFF", "IMAGE.sampNumCoef"),
    ("SAMP_DEN_COEFF", "IMAGE.sampDenCoef"),
];

const SINGLE_VALUE_NAMES: usize = 12;

fn is_error_estimate(name: &str) -> bool {
    matches!(name, "ERR_BIAS" | "ERR_RAND")
}

pub(crate) type RpcMetadata = HashMap<&'static str, String>;

fn rpb_metadata(text: &str) -> std::result::Result<RpcMetadata, String> {
    let keywords = KeywordText::parse(text)?;
    let mut metadata = RpcMetadata::new();
    for (name, keyword) in RPC_METADATA_NAMES {
        let Some(value) = keywords.get(keyword) else {
            if is_error_estimate(name) {
                continue;
            }
            return Err(format!("has no {keyword}"));
        };
        // gdal's GDALLoadRPBFile turns the commas and line ends of a list into spaces and drops its parentheses
        let value = match value.contains(',') {
            false => value.to_string(),
            true => value
                .chars()
                .filter(|c| !matches!(c, '(' | ')'))
                .map(|c| match c {
                    ',' | '\n' | '\r' => ' ',
                    other => other,
                })
                .collect(),
        };
        metadata.insert(name, value);
    }
    Ok(metadata)
}

fn rpc_text_metadata(text: &str) -> std::result::Result<RpcMetadata, String> {
    // gdal's CSLFetchNameValue takes the first line whose name matches without regard to case, before a = or :
    let value_of = |name: &str| {
        text.lines().find_map(|line| {
            let rest = line.get(name.len()..)?;
            let named = line[..name.len()].eq_ignore_ascii_case(name);
            let value = rest.strip_prefix('=').or_else(|| rest.strip_prefix(':'));
            named
                .then_some(value)
                .flatten()
                .map(|value| value.trim_start_matches([' ', '\t']).to_string())
        })
    };
    let mut metadata = RpcMetadata::new();
    let (singles, lists) = RPC_METADATA_NAMES.split_at(SINGLE_VALUE_NAMES);
    for &(name, _) in singles {
        match value_of(name) {
            Some(value) => {
                metadata.insert(name, value);
            }
            None if is_error_estimate(name) => {}
            None => return Err(format!("has no {name}")),
        }
    }
    for &(name, _) in lists {
        let values = (1..=20)
            .map(|index| {
                value_of(&format!("{name}_{index}")).ok_or(format!("has no {name}_{index}"))
            })
            .collect::<std::result::Result<Vec<_>, String>>()?;
        metadata.insert(name, values.join(" "));
    }
    Ok(metadata)
}

pub(crate) fn coefficients_from_metadata(
    metadata: &RpcMetadata,
) -> std::result::Result<RpcCoefficients, String> {
    let single = |name: &str| -> std::result::Result<f64, String> {
        let Some(value) = metadata.get(name) else {
            // gdal's GDALExtractRPCInfoV2 gives a missing error estimate -1
            return Ok(-1.0);
        };
        // gdal's CPLAtofM reads the number at the start of the value, so units after it are skipped
        let number = value.split_whitespace().next().unwrap_or_default();
        number
            .parse()
            .map_err(|_| format!("has {name} {value:?}, which starts with no number"))
    };
    let twenty = |name: &str| -> std::result::Result<[f64; 20], String> {
        let values = metadata[name]
            .split([' ', ','])
            .filter(|token| !token.is_empty())
            .map(|token| {
                token
                    .parse()
                    .map_err(|_| format!("has {name} value {token:?}, which is no number"))
            })
            .collect::<std::result::Result<Vec<f64>, String>>()?;
        <[f64; 20]>::try_from(values)
            .map_err(|values| format!("has {} {name} values, and an RPC has 20", values.len()))
    };
    Ok(RpcCoefficients {
        error_bias: single("ERR_BIAS")?,
        error_random: single("ERR_RAND")?,
        line_offset: single("LINE_OFF")?,
        sample_offset: single("SAMP_OFF")?,
        latitude_offset: single("LAT_OFF")?,
        longitude_offset: single("LONG_OFF")?,
        height_offset: single("HEIGHT_OFF")?,
        line_scale: single("LINE_SCALE")?,
        sample_scale: single("SAMP_SCALE")?,
        latitude_scale: single("LAT_SCALE")?,
        longitude_scale: single("LONG_SCALE")?,
        height_scale: single("HEIGHT_SCALE")?,
        line_numerator: twenty("LINE_NUM_COEFF")?,
        line_denominator: twenty("LINE_DEN_COEFF")?,
        sample_numerator: twenty("SAMP_NUM_COEFF")?,
        sample_denominator: twenty("SAMP_DEN_COEFF")?,
    })
}

pub(crate) fn fifteen_significant_digits(value: f64) -> f64 {
    format!("{value:.14e}")
        .parse()
        .expect("rust parses its own exponent format")
}

fn rounded_like_gdal_metadata(coefficients: RpcCoefficients) -> RpcCoefficients {
    // gdal's TIFFRPCTagToRPCMetadata prints each tag value with %.15g and parses the text back
    let round = fifteen_significant_digits;
    let round_all = |values: [f64; 20]| values.map(round);
    RpcCoefficients {
        error_bias: round(coefficients.error_bias),
        error_random: round(coefficients.error_random),
        line_offset: round(coefficients.line_offset),
        sample_offset: round(coefficients.sample_offset),
        latitude_offset: round(coefficients.latitude_offset),
        longitude_offset: round(coefficients.longitude_offset),
        height_offset: round(coefficients.height_offset),
        line_scale: round(coefficients.line_scale),
        sample_scale: round(coefficients.sample_scale),
        latitude_scale: round(coefficients.latitude_scale),
        longitude_scale: round(coefficients.longitude_scale),
        height_scale: round(coefficients.height_scale),
        line_numerator: round_all(coefficients.line_numerator),
        line_denominator: round_all(coefficients.line_denominator),
        sample_numerator: round_all(coefficients.sample_numerator),
        sample_denominator: round_all(coefficients.sample_denominator),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemInterpolation {
    Near,
    Bilinear,
    Cubic,
}

#[derive(Debug, Clone)]
pub struct DemGrid {
    pub geotransform: [f64; 6],
    pub columns: usize,
    pub rows: usize,
}

impl DemGrid {
    pub fn of_source(source: &dyn Source) -> Result<DemGrid> {
        let grid = source.grid();
        let extent = source.extent().ok_or_else(|| {
            Error::Source("a DEM source must report its extent to be read for heights".to_string())
        })?;
        let resolution = grid.base_resolution;
        let cells_from_origin = [
            (extent.min_x - grid.origin_x) / resolution,
            (grid.origin_y - extent.max_y) / resolution,
        ];
        // DemWindow::from_chunk places chunk cells by rounding, which shifts every cell of a DEM whose corner is off its grid
        if cells_from_origin
            .iter()
            .any(|cells| (cells - cells.round()).abs() > 1e-6)
        {
            return Err(Error::Source(format!(
                "the DEM extent {extent:?} does not start on a cell of its grid at ({}, {}) with resolution {resolution}",
                grid.origin_x, grid.origin_y
            )));
        }
        Ok(DemGrid {
            geotransform: [
                extent.min_x,
                resolution,
                0.0,
                extent.max_y,
                0.0,
                -resolution,
            ],
            columns: (extent.width() / resolution).round() as usize,
            rows: (extent.height() / resolution).round() as usize,
        })
    }
}

pub struct DemOptions {
    pub interpolation: DemInterpolation,
    pub missing_value: Option<f64>,
    pub height: f64,
    pub height_scale: f64,
}

pub trait DemCells {
    fn cell(&self, column: usize, row: usize) -> Result<f64>;
}

pub struct DemWindow {
    columns: Range<usize>,
    rows: Range<usize>,
    cells: Vec<f64>,
}

impl DemWindow {
    pub fn new(columns: Range<usize>, rows: Range<usize>, cells: Vec<f64>) -> Result<Self> {
        if cells.len() != columns.len() * rows.len() {
            return Err(Error::Source(format!(
                "a DEM window of columns {columns:?} and rows {rows:?} has {} cells, not {}",
                cells.len(),
                columns.len() * rows.len()
            )));
        }
        Ok(DemWindow {
            columns,
            rows,
            cells,
        })
    }

    pub fn from_chunk(chunk: &RasterChunk, grid: &DemGrid) -> Result<Self> {
        let resolution = grid.geotransform[1];
        if chunk.resolution != resolution {
            return Err(Error::Source(format!(
                "a DEM chunk at resolution {} holds no cells of a DEM at resolution {resolution}",
                chunk.resolution
            )));
        }
        let band = chunk.bands.band(0).ok_or_else(|| {
            Error::Source("a DEM chunk needs a band to read heights from".to_string())
        })?;
        let values = band.to_raster()?;
        let first_column = ((chunk.bbox.min_x - grid.geotransform[0]) / resolution).round() as i64;
        let first_row = ((grid.geotransform[3] - chunk.bbox.max_y) / resolution).round() as i64;
        let inside = |first: i64, length: usize, limit: usize| {
            first.clamp(0, limit as i64) as usize
                ..(first + length as i64).clamp(0, limit as i64) as usize
        };
        let columns = inside(first_column, chunk.width(), grid.columns);
        let rows = inside(first_row, chunk.height(), grid.rows);
        let width = chunk.width();
        let cells = rows
            .clone()
            .flat_map(|row| columns.clone().map(move |column| (column, row)))
            .map(|(column, row)| {
                let index = (row as i64 - first_row) as usize * width
                    + (column as i64 - first_column) as usize;
                match band.is_absent(index) {
                    true => f64::NAN,
                    false => values.data()[index],
                }
            })
            .collect();
        DemWindow::new(columns, rows, cells)
    }
}

impl DemCells for DemWindow {
    fn cell(&self, column: usize, row: usize) -> Result<f64> {
        if !self.columns.contains(&column) || !self.rows.contains(&row) {
            return Err(Error::Source(format!(
                "the DEM window of columns {:?} and rows {:?} has no cell at column {column}, row {row}",
                self.columns, self.rows
            )));
        }
        let index = (row - self.rows.start) * self.columns.len() + column - self.columns.start;
        Ok(self.cells[index])
    }
}

pub struct SourceDemCells<'a> {
    source: &'a dyn Source,
    grid: DemGrid,
    windows: Mutex<HashMap<(i64, i64), DemWindow>>,
}

impl<'a> SourceDemCells<'a> {
    pub fn new(source: &'a dyn Source) -> Result<Self> {
        Ok(SourceDemCells {
            source,
            grid: DemGrid::of_source(source)?,
            windows: Mutex::new(HashMap::new()),
        })
    }

    pub fn grid(&self) -> &DemGrid {
        &self.grid
    }
}

impl DemCells for SourceDemCells<'_> {
    fn cell(&self, column: usize, row: usize) -> Result<f64> {
        let source_grid = self.source.grid();
        let resolution = self.grid.geotransform[1];
        let x = self.grid.geotransform[0] + (column as f64 + 0.5) * resolution;
        let y = self.grid.geotransform[3] - (row as f64 + 0.5) * resolution;
        let chunk_size = source_grid.chunk_ground_size(0);
        let key = ChunkKey {
            level: 0,
            ix: ((x - source_grid.origin_x) / chunk_size).floor() as i64,
            iy: ((source_grid.origin_y - y) / chunk_size).floor() as i64,
            time: None,
        };
        let mut windows = self.windows.lock().unwrap();
        if let Entry::Vacant(vacant) = windows.entry((key.ix, key.iy)) {
            let request = WindowReq {
                bbox: source_grid.chunk_bbox(key),
                resolution,
                time: None,
            };
            // output_grid runs inside Engine::new, which is synchronous
            let chunk = block_on(self.source.read(&request))?;
            vacant.insert(DemWindow::from_chunk(chunk.raster()?, &self.grid)?);
        }
        windows[&(key.ix, key.iy)].cell(column, row)
    }
}

pub struct Dem {
    grid: DemGrid,
    options: DemOptions,
    to_pixel_line: [f64; 6],
    from_wgs84: Option<projicio_core::Transform>,
}

enum HeightLookup {
    Found(f64),
    Missed { dem_pixel: f64, dem_line: f64 },
}

struct BilinearCells {
    values: [f64; 4],
    column_fraction: f64,
    row_fraction: f64,
}

impl BilinearCells {
    fn interpolated(&self) -> f64 {
        let [top_left, top_right, bottom_left, bottom_right] = self.values;
        let (column_fraction, row_fraction) = (self.column_fraction, self.row_fraction);
        let top = top_left * (1.0 - column_fraction) + top_right * column_fraction;
        let bottom = bottom_left * (1.0 - column_fraction) + bottom_right * column_fraction;
        top * (1.0 - row_fraction) + bottom * row_fraction
    }
}

fn transform_from_wgs84(
    dem_crs: &iso19111::Crs,
    coefficients: &RpcCoefficients,
) -> Result<Option<projicio_core::Transform>> {
    let compound = matches!(dem_crs, iso19111::Crs::Compound(_));
    // gdal's GDALRPCOpenDEM starts from EPSG:4979 when the DEM CRS has a vertical part, so heights go through it too
    let wgs84 = if compound { "EPSG:4979" } else { "EPSG:4326" };
    let projection_error = |e: projicio_core::Error| Error::Projection(e.to_string());
    if compound {
        let wgs84_3d = create_coordinate_reference_system(4979).map_err(projection_error)?;
        let candidates = crs_to_crs_operations(
            &wgs84_3d,
            dem_crs,
            None,
            None,
            CrsToCrsOptions::default(),
            GridAvailabilityUse::DiscardOperationIfMissingGrid,
        )
        .map_err(projection_error)?;
        // gdal runs a ballpark operation that leaves DEM heights unshifted when the geoid grid is missing
        if candidates
            .iter()
            .all(CandidateOperation::has_ballpark_transformation)
        {
            let geoid_grids: Vec<String> =
                operations_with_known_grids_available(&wgs84_3d, dem_crs, None)
                    .map_err(projection_error)?
                    .iter()
                    .filter(|candidate| !candidate.has_ballpark_transformation())
                    .flat_map(|candidate| {
                        candidate
                            .operation()
                            .grids_needed()
                            .into_iter()
                            .map(|grid| grid.file_name.to_string())
                            .collect::<Vec<_>>()
                    })
                    .collect();
            return Err(Error::Crs(format!(
                "the DEM CRS {} shifts heights to the ellipsoid through one of the grids {}, and none is in PROJ's search directories",
                dem_crs.name(),
                geoid_grids.join(", ")
            )));
        }
    }
    let transform =
        projicio_core::Transform::new(wgs84, &dem_crs.to_projjson()).map_err(projection_error)?;
    if compound {
        return Ok(Some(transform));
    }
    // gdal's GDALRPCOpenDEM drops a transform that moves none of these points by 1e-12
    let points = [
        (-179.0, 89.0),
        (179.0, 89.0),
        (179.0, -89.0),
        (-179.0, -89.0),
        (0.0, 0.0),
        (coefficients.longitude_offset, coefficients.latitude_offset),
    ];
    let moves_none = points.iter().all(|&(x, y)| {
        transform
            .convert(Coord3d::new(x, y, 0.0))
            .is_ok_and(|moved| (moved.x - x).abs() < 1e-12 && (moved.y - y).abs() < 1e-12)
    });
    Ok((!moves_none).then_some(transform))
}

pub(crate) fn apply_geotransform(geotransform: &[f64; 6], x: f64, y: f64) -> (f64, f64) {
    (
        geotransform[0] + x * geotransform[1] + y * geotransform[2],
        geotransform[3] + x * geotransform[4] + y * geotransform[5],
    )
}

fn cubic_spline_kernel(value: f64) -> f64 {
    if value > 2.0 {
        return 0.0;
    }
    let cube_above_zero = |value: f64| match value <= 0.0 {
        true => 0.0,
        false => value * value * value,
    };
    let a = cube_above_zero(value + 2.0);
    let b = cube_above_zero(value + 1.0);
    let c = cube_above_zero(value);
    let d = cube_above_zero(value - 1.0);
    (1.0 / 6.0) * (a - (4.0 * b) + (6.0 * c) - (4.0 * d))
}

impl Dem {
    pub fn new(
        grid: DemGrid,
        crs: &iso19111::Crs,
        options: DemOptions,
        coefficients: &RpcCoefficients,
    ) -> Result<Self> {
        let to_pixel_line = inverted_geotransform(&grid.geotransform).ok_or_else(|| {
            Error::Source(format!(
                "the DEM geotransform {:?} has no inverse",
                grid.geotransform
            ))
        })?;
        Ok(Dem {
            from_wgs84: transform_from_wgs84(crs, coefficients)?,
            grid,
            options,
            to_pixel_line,
        })
    }

    fn lookup(&self, cells: &dyn DemCells, longitude: f64, latitude: f64) -> Result<HeightLookup> {
        let (mut x, y, shift) = match &self.from_wgs84 {
            None => (longitude, latitude, 0.0),
            Some(transform) => match transform.convert(Coord3d::new(longitude, latitude, 0.0)) {
                Ok(point) => (point.x, point.y, -point.z),
                // gdal's GDALRPCGetHeightAtLongLat fails here before it sets the DEM pixel and line, which stay 0
                Err(_) => {
                    return Ok(HeightLookup::Missed {
                        dem_pixel: 0.0,
                        dem_line: 0.0,
                    });
                }
            },
        };
        let mut retried = false;
        loop {
            let (pixel, line) = apply_geotransform(&self.to_pixel_line, x, y);
            if let Some(dem) = self.interpolated(cells, pixel, line)? {
                return Ok(HeightLookup::Found(self.height_at(shift, dem)));
            }
            let past_antimeridian = longitude >= 180.0 || longitude <= -180.0;
            let west = self.grid.geotransform[0];
            let east = west + self.grid.columns as f64 * self.grid.geotransform[1];
            let spans_world = (west - -180.0).abs() < 0.1 && (east - 180.0).abs() < 0.1;
            if !retried && self.from_wgs84.is_none() && past_antimeridian && spans_world {
                x = match longitude >= 180.0 {
                    true => longitude - 360.0,
                    false => longitude + 360.0,
                };
                retried = true;
                continue;
            }
            return Ok(match self.options.missing_value {
                Some(missing) => HeightLookup::Found(self.height_at(shift, missing)),
                None => HeightLookup::Missed {
                    dem_pixel: pixel,
                    dem_line: line,
                },
            });
        }
    }

    fn cell_window(&self, longitude_latitudes: &[(f64, f64)], margin_cells: f64) -> Option<Bbox> {
        let mut covered: Option<Bbox> = None;
        for &(longitude, latitude) in longitude_latitudes {
            let point = match &self.from_wgs84 {
                None => Some((longitude, latitude)),
                Some(transform) => converted(transform, Coord3d::new(longitude, latitude, 0.0)),
            };
            let Some((x, y)) = point else {
                continue;
            };
            let at = Bbox::new(x, y, x, y);
            covered = Some(covered.map_or(at, |covered| covered.union(&at)));
        }
        let covered = covered?;
        let [west, resolution, _, north, _, _] = self.grid.geotransform;
        let first_column = ((covered.min_x - west) / resolution - margin_cells).floor();
        let end_column = ((covered.max_x - west) / resolution + margin_cells).ceil();
        let first_row = ((north - covered.max_y) / resolution - margin_cells).floor();
        let end_row = ((north - covered.min_y) / resolution + margin_cells).ceil();
        Some(Bbox::new(
            west + first_column * resolution,
            north - end_row * resolution,
            west + end_column * resolution,
            north - first_row * resolution,
        ))
    }

    fn height_at(&self, shift: f64, dem: f64) -> f64 {
        shift + (self.options.height + dem * self.options.height_scale)
    }

    fn is_nodata(&self, value: f64) -> bool {
        // gdal compares cells with the band's nodata value, and DemWindow holds absent cells as NaN
        value.is_nan()
    }

    fn clamped_cell(&self, cells: &dyn DemCells, column: f64, row: f64) -> Result<f64> {
        // gdal's GDALInterpolateAtPoint repeats the edge cells for kernels that reach past the DEM
        let column = column.clamp(0.0, self.grid.columns as f64 - 1.0);
        let row = row.clamp(0.0, self.grid.rows as f64 - 1.0);
        cells.cell(column as usize, row as usize)
    }

    fn interpolated(
        &self,
        cells: &dyn DemCells,
        mut pixel: f64,
        mut line: f64,
    ) -> Result<Option<f64>> {
        let (columns, rows) = (self.grid.columns as f64, self.grid.rows as f64);
        let mut interpolation = self.options.interpolation;
        if interpolation == DemInterpolation::Near {
            // gdal's GDALInterpolateAtPoint moves points within 1e-5 past the right or bottom edge into the last cell
            if pixel >= columns && pixel <= columns + 1e-5 {
                pixel -= 0.25;
            }
            if line >= rows && line <= rows + 1e-5 {
                line -= 0.25;
            }
        }
        if !(0.0..=columns).contains(&pixel) || !(0.0..=rows).contains(&line) {
            return Ok(None);
        }
        if (columns < 4.0 || rows < 4.0) && interpolation == DemInterpolation::Cubic {
            interpolation = DemInterpolation::Bilinear;
        }
        if (columns < 2.0 || rows < 2.0) && interpolation == DemInterpolation::Bilinear {
            interpolation = DemInterpolation::Near;
        }
        match interpolation {
            DemInterpolation::Near => {
                let value = cells.cell(pixel as usize, line as usize)?;
                Ok((!self.is_nodata(value)).then_some(value))
            }
            DemInterpolation::Bilinear => {
                let around = self.bilinear_cells(cells, pixel, line)?;
                let touches_nodata = around.values.iter().any(|&value| self.is_nodata(value));
                Ok((!touches_nodata).then(|| around.interpolated()))
            }
            DemInterpolation::Cubic => self.cubic_spline(cells, pixel, line),
        }
    }

    fn bilinear_cells(&self, cells: &dyn DemCells, pixel: f64, line: f64) -> Result<BilinearCells> {
        let (x, y) = (pixel - 0.5, line - 0.5);
        let (column, row) = (x.floor(), y.floor());
        Ok(BilinearCells {
            values: [
                self.clamped_cell(cells, column, row)?,
                self.clamped_cell(cells, column + 1.0, row)?,
                self.clamped_cell(cells, column, row + 1.0)?,
                self.clamped_cell(cells, column + 1.0, row + 1.0)?,
            ],
            column_fraction: x - column,
            row_fraction: y - row,
        })
    }

    fn cubic_spline(&self, cells: &dyn DemCells, pixel: f64, line: f64) -> Result<Option<f64>> {
        let (x, y) = (pixel - 0.5, line - 0.5);
        let (column, row) = (x.floor(), y.floor());
        let (column_fraction, row_fraction) = (x - column, y - row);
        let mut weighted_sum = 0.0;
        let mut weight_sum = 0.0;
        for row_step in 0..4 {
            for column_step in 0..4 {
                let weight = cubic_spline_kernel(f64::from(column_step - 1) - column_fraction)
                    * cubic_spline_kernel(f64::from(row_step - 1) - row_fraction);
                let value = self.clamped_cell(
                    cells,
                    column + f64::from(column_step - 1),
                    row + f64::from(row_step - 1),
                )?;
                if self.is_nodata(value) {
                    continue;
                }
                weighted_sum += value * weight;
                weight_sum += weight;
            }
        }
        Ok((weight_sum != 0.0).then(|| weighted_sum / weight_sum))
    }

    fn edge_height(
        &self,
        cells: &dyn DemCells,
        mut pixel: f64,
        mut line: f64,
    ) -> Result<Option<f64>> {
        let (columns, rows) = (self.grid.columns as f64, self.grid.rows as f64);
        if pixel >= columns {
            pixel = columns - 0.5;
        } else if pixel < 0.0 {
            pixel = 0.5;
        }
        // gdal's RPCInverseTransformPoint tests the pixel again where it means the line, so lines above the DEM stay there
        if line >= rows {
            line = rows - 0.5;
        }
        self.interpolated(cells, pixel, line)
    }

    fn whole_line_fits(&self, points: &[(f64, f64)], latitude: f64) -> bool {
        let [_, x_per_longitude, x_per_latitude, _, y_per_longitude, _] = self.to_pixel_line;
        if self.from_wgs84.is_some()
            || x_per_longitude <= 0.0
            || x_per_latitude != 0.0
            || y_per_longitude != 0.0
        {
            return false;
        }
        let (mut west, mut east) = (points[0].0, points[0].0);
        for &(longitude, _) in &points[1..] {
            if longitude < west {
                west = longitude;
            }
            if longitude > east {
                east = longitude;
            }
        }
        let (west_pixel, line) = apply_geotransform(&self.to_pixel_line, west, latitude);
        let (east_pixel, _) = apply_geotransform(&self.to_pixel_line, east, latitude);
        // gdal's GDALRPCTransform reads near cells by their corners and the others by their centers
        let center = match self.options.interpolation {
            DemInterpolation::Near => 0.0,
            DemInterpolation::Bilinear | DemInterpolation::Cubic => 0.5,
        };
        let left = (west_pixel - center).floor();
        let right = (east_pixel - center).floor();
        let top = (line - center).floor();
        let (left, width, top, height) = match self.options.interpolation {
            DemInterpolation::Near => (left, right - left + 1.0, top, 1.0),
            DemInterpolation::Bilinear => (left, right - left + 2.0, top, 2.0),
            DemInterpolation::Cubic => (left - 1.0, right - left + 4.0, top - 1.0, 4.0),
        };
        left >= 0.0
            && left + width <= self.grid.columns as f64
            && top >= 0.0
            && top + height <= self.grid.rows as f64
    }

    fn whole_line_height(
        &self,
        cells: &dyn DemCells,
        longitude: f64,
        latitude: f64,
    ) -> Result<Option<f64>> {
        let (pixel, line) = apply_geotransform(&self.to_pixel_line, longitude, latitude);
        let dem = match self.options.interpolation {
            // gdal's GDALRPCTransformWholeLineWithDEM takes the first valid cell of four that touch nodata
            DemInterpolation::Bilinear => {
                let around = self.bilinear_cells(cells, pixel, line)?;
                match around.values.iter().any(|&value| self.is_nodata(value)) {
                    false => Some(around.interpolated()),
                    true => around
                        .values
                        .into_iter()
                        .find(|&value| !self.is_nodata(value)),
                }
            }
            DemInterpolation::Near | DemInterpolation::Cubic => {
                self.interpolated(cells, pixel, line)?
            }
        };
        // gdal's GDALRPCTransformWholeLineWithDEM scales the height option with the DEM height
        Ok(dem
            .or(self.options.missing_value)
            .map(|dem| (self.options.height + dem) * self.options.height_scale))
    }
}

pub enum RpcHeights<'a> {
    Constant(f64),
    Dem {
        dem: &'a Dem,
        cells: &'a (dyn DemCells + Sync),
    },
}

impl RpcHeights<'_> {
    fn height(&self, longitude: f64, latitude: f64) -> Result<Option<f64>> {
        match self {
            RpcHeights::Constant(height) => Ok(Some(*height)),
            RpcHeights::Dem { dem, cells } => {
                Ok(match dem.lookup(*cells, longitude, latitude)? {
                    HeightLookup::Found(height) => Some(height),
                    HeightLookup::Missed { .. } => None,
                })
            }
        }
    }
}

fn whole_line_latitude(points: &[(f64, f64)]) -> Option<f64> {
    // gdal's GDALRPCTransform reads the DEM a row at a time for 10 or more points on one latitude
    let latitude = points.first()?.1;
    let one_latitude = points
        .iter()
        .all(|&(_, point_latitude)| point_latitude == latitude);
    (points.len() >= 10 && one_latitude).then_some(latitude)
}

pub struct RpcModel {
    coefficients: RpcCoefficients,
    pixel_line_to_longitude_latitude: [f64; 6],
    reference_height: f64,
}

// gdal's DEFAULT_PIX_ERR_THRESHOLD, which gdalwarp keeps
const INVERSE_PIXEL_ERROR: f64 = 0.1;

// gdal's GDALCreateRPCTransformerV2 step from the reference point, in degrees
const REFERENCE_STEP: f64 = 0.0001;

impl RpcModel {
    pub fn new(coefficients: RpcCoefficients, heights: &RpcHeights) -> Result<Self> {
        // gdal starts from the middle of the RPC's MIN_LONG to MAX_LAT bounds when they are set, and no source geoplumb reads sets them
        let (longitude, latitude) = (coefficients.longitude_offset, coefficients.latitude_offset);
        let reference_height = heights.height(longitude, latitude)?.unwrap_or(0.0);
        let (pixel, line) = pixel_line(&coefficients, longitude, latitude, reference_height);
        let (east_pixel, east_line) = pixel_line(
            &coefficients,
            longitude + REFERENCE_STEP,
            latitude,
            reference_height,
        );
        let (north_pixel, north_line) = pixel_line(
            &coefficients,
            longitude,
            latitude + REFERENCE_STEP,
            reference_height,
        );
        let pixel_per_longitude = (east_pixel - pixel) / REFERENCE_STEP;
        let line_per_longitude = (east_line - line) / REFERENCE_STEP;
        let pixel_per_latitude = (north_pixel - pixel) / REFERENCE_STEP;
        let line_per_latitude = (north_line - line) / REFERENCE_STEP;
        let longitude_latitude_to_pixel_line = [
            pixel - pixel_per_longitude * longitude - pixel_per_latitude * latitude,
            pixel_per_longitude,
            pixel_per_latitude,
            line - line_per_longitude * longitude - line_per_latitude * latitude,
            line_per_longitude,
            line_per_latitude,
        ];
        let pixel_line_to_longitude_latitude = inverted_geotransform(
            &longitude_latitude_to_pixel_line,
        )
        .ok_or_else(|| {
            Error::Source(format!(
                "the RPC maps longitude and latitude near {longitude}, {latitude} to pixels and lines along one direction"
            ))
        })?;
        Ok(RpcModel {
            coefficients,
            pixel_line_to_longitude_latitude,
            reference_height,
        })
    }

    pub fn pixel_line(
        &self,
        longitude: f64,
        latitude: f64,
        heights: &RpcHeights,
    ) -> Result<Option<(f64, f64)>> {
        let height = heights.height(longitude, latitude)?;
        Ok(height.map(|height| pixel_line(&self.coefficients, longitude, latitude, height)))
    }

    pub fn pixel_lines(
        &self,
        points: &[(f64, f64)],
        heights: &RpcHeights,
    ) -> Result<Vec<Option<(f64, f64)>>> {
        if let RpcHeights::Dem { dem, cells } = heights
            && let Some(latitude) = whole_line_latitude(points)
            && dem.whole_line_fits(points, latitude)
        {
            return points
                .iter()
                .map(|&(longitude, latitude)| {
                    let height = dem.whole_line_height(*cells, longitude, latitude)?;
                    Ok(height
                        .map(|height| pixel_line(&self.coefficients, longitude, latitude, height)))
                })
                .collect();
        }
        points
            .iter()
            .map(|&(longitude, latitude)| self.pixel_line(longitude, latitude, heights))
            .collect()
    }

    pub fn longitude_latitude(
        &self,
        pixel: f64,
        line: f64,
        heights: &RpcHeights,
    ) -> Result<Option<(f64, f64)>> {
        let geotransform = &self.pixel_line_to_longitude_latitude;
        let (mut longitude, mut latitude) = apply_geotransform(geotransform, pixel, line);
        let reads_dem = matches!(heights, RpcHeights::Dem { .. });
        // gdal's RPCInverseTransformPoint gives up after 20 iterations over a DEM and 10 over a constant height
        let iterations = if reads_dem { 20 } else { 10 };
        let mut last_longitude = 0.0;
        let mut last_latitude = 0.0;
        let mut last_pixel_error = 0.0;
        let mut last_line_error = 0.0;
        let mut last_error_valid = false;
        let mut iterations_below_two_pixels = 0;
        for iteration in 0..iterations {
            let height = match heights {
                RpcHeights::Constant(height) => *height,
                RpcHeights::Dem { dem, cells } => match dem.lookup(*cells, longitude, latitude)? {
                    HeightLookup::Found(height) => height,
                    HeightLookup::Missed {
                        dem_pixel,
                        dem_line,
                    } if iteration == 0 => dem
                        .edge_height(*cells, dem_pixel, dem_line)?
                        .unwrap_or(self.reference_height),
                    HeightLookup::Missed { .. } => return Ok(None),
                },
            };
            let (back_pixel, back_line) =
                pixel_line(&self.coefficients, longitude, latitude, height);
            let pixel_error = back_pixel - pixel;
            let line_error = back_line - line;
            // c++'s std::max returns its first argument when either is NaN
            let error = match pixel_error.abs() < line_error.abs() {
                true => line_error.abs(),
                false => pixel_error.abs(),
            };
            if error < INVERSE_PIXEL_ERROR {
                return Ok(Some((longitude, latitude)));
            }
            let oscillates = reads_dem
                && last_error_valid
                && pixel_error * last_pixel_error < 0.0
                && line_error * last_line_error < 0.0;
            if oscillates {
                longitude = (pixel_error.abs() * last_longitude
                    + last_pixel_error.abs() * longitude)
                    / (pixel_error.abs() + last_pixel_error.abs());
                latitude = (line_error.abs() * last_latitude + last_line_error.abs() * latitude)
                    / (line_error.abs() + last_line_error.abs());
                last_error_valid = false;
                iterations_below_two_pixels = 0;
                continue;
            }
            let boost = match reads_dem && iterations_below_two_pixels >= 5 && error < 2.0 {
                true => 10.0,
                false => 1.0,
            };
            iterations_below_two_pixels = match error < 2.0 {
                true => iterations_below_two_pixels + 1,
                false => 0,
            };
            let next_longitude = longitude
                - (pixel_error * geotransform[1] * boost)
                - (line_error * geotransform[2] * boost);
            let next_latitude = latitude
                - (pixel_error * geotransform[4] * boost)
                - (line_error * geotransform[5] * boost);
            last_longitude = longitude;
            last_latitude = latitude;
            longitude = next_longitude;
            latitude = next_latitude;
            last_pixel_error = pixel_error;
            last_line_error = line_error;
            last_error_valid = true;
        }
        Ok(None)
    }
}

pub struct RpcImagePixels<'a> {
    pub model: &'a RpcModel,
    pub heights: &'a RpcHeights<'a>,
    pub wgs84_to_output: &'a projicio_core::Transform,
    pub output_to_wgs84: &'a projicio_core::Transform,
}

impl ImagePixelTransform for RpcImagePixels<'_> {
    fn output_point(&self, pixel: f64, line: f64) -> Result<Option<(f64, f64)>> {
        let Some((longitude, latitude)) =
            self.model.longitude_latitude(pixel, line, self.heights)?
        else {
            return Ok(None);
        };
        Ok(converted(
            self.wgs84_to_output,
            Coord3d::new(longitude, latitude, 0.0),
        ))
    }

    fn image_pixel(&self, x: f64, y: f64) -> Result<Option<(f64, f64)>> {
        let Some((longitude, latitude)) = converted(self.output_to_wgs84, Coord3d::new(x, y, 0.0))
        else {
            return Ok(None);
        };
        self.model.pixel_line(longitude, latitude, self.heights)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SceneFormat {
    GeoTiff,
    Dimap,
    Til,
}

pub struct RpcSceneFile {
    pub path: PathBuf,
    pub format: SceneFormat,
    pub value_kinds: BandKinds,
    pub nodata: Option<f64>,
    pub continuous_kernel: Kernel,
    pub toa_reflectance: bool,
    pub crs: Crs,
}

struct RpcScene {
    path: PathBuf,
    image: SceneImage,
    nodata: Option<f64>,
    continuous_kernel: Kernel,
    reflectance_scales: Option<Vec<LinearScale>>,
    dtype: Dtype,
    bands: u16,
    value_kinds: BandKinds,
    crs: Crs,
    level_models: Vec<RpcModel>,
    output_to_wgs84: projicio_core::Transform,
    grid: GridSpec,
    extent: Bbox,
    whole_scene_warps: Vec<WholeSceneWarp>,
}

struct WholeSceneWarp {
    overview_level: usize,
    kernel_scale: (f64, f64),
}

pub(crate) struct OpenedScene {
    pub(crate) image: SceneImage,
    pub(crate) coefficients: RpcCoefficients,
    pub(crate) center_height: Option<f64>,
}

fn open_scene(file: &RpcSceneFile) -> Result<OpenedScene> {
    match file.format {
        SceneFormat::GeoTiff => {
            let (reader, _) = open_local_tiff(&file.path)?;
            let coefficients = rpc_coefficients(&file.path, &reader)?.ok_or_else(|| {
                in_file(
                    &file.path,
                    "has no .RPB, no _rpc.txt and no RPCCoefficientTag".to_string(),
                )
            })?;
            Ok(OpenedScene {
                image: SceneImage::single(file.path.clone(), reader)?,
                coefficients,
                center_height: None,
            })
        }
        SceneFormat::Dimap => dimap_scene(&file.path),
        SceneFormat::Til => til_scene(&file.path),
    }
}

fn pixel_bounds(pixels: &[Option<(f64, f64)>]) -> Bbox {
    let mut covered = Bbox::new(
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    );
    for &(pixel, line) in pixels.iter().flatten() {
        covered = covered.union(&Bbox::new(pixel, line, pixel, line));
    }
    covered
}

fn with_partial_nodata_as_values(bands: &[TypedBand], nodata: f64) -> Result<Vec<TypedBand>> {
    let mut rasters: Vec<Raster> = bands
        .iter()
        .map(|band| Ok(band.to_raster()?.into_owned()))
        .collect::<Result<_>>()?;
    for index in 0..rasters[0].data().len() {
        // gdalwarp -srcnodata leaves out a pixel only where every band is nodata
        if rasters.iter().all(|raster| raster.data()[index].is_nan()) {
            continue;
        }
        for raster in &mut rasters {
            let value = &mut raster.data_mut()[index];
            if value.is_nan() {
                *value = nodata;
            }
        }
    }
    Ok(rasters.into_iter().map(TypedBand::F64).collect())
}

fn narrowed_with_partial_nodata(
    bands: Vec<TypedBand>,
    dtype: Dtype,
    nodata: f64,
) -> Result<Vec<TypedBand>> {
    let mut rasters: Vec<Raster> = bands
        .into_iter()
        .map(|band| Ok(band.to_raster()?.into_owned()))
        .collect::<Result<_>>()?;
    let range = dtype
        .format()
        .integer_range()
        .expect("only integer bands have a nodata value");
    let (lowest, highest) = (*range.start() as f64, *range.end() as f64);
    let rounds_to_nodata = |value: f64| (value + 0.5).floor().clamp(lowest, highest) == nodata;
    for index in 0..rasters[0].data().len() {
        // gdal's GWKAvoidNoDataMultiBand moves values off the nodata only where every band rounds to it
        if rasters
            .iter()
            .all(|raster| rounds_to_nodata(raster.data()[index]))
        {
            continue;
        }
        for raster in &mut rasters {
            let value = &mut raster.data_mut()[index];
            if rounds_to_nodata(*value) {
                *value = f64::NAN;
            }
        }
    }
    rasters
        .iter()
        .map(|raster| narrowed_raster(dtype, raster))
        .collect()
}

fn reflectances(bands: &[TypedBand], scales: &[LinearScale]) -> Result<Vec<TypedBand>> {
    bands
        .iter()
        .zip(scales)
        .map(|(band, scale)| {
            let values = band
                .to_raster()?
                .data()
                .iter()
                .map(|pixel| pixel * scale.multiply + scale.add)
                .collect();
            narrowed(Dtype::F32, band.width(), band.height(), 1.0, values)
        })
        .collect()
}

impl RpcScene {
    fn new(
        file: RpcSceneFile,
        image: SceneImage,
        coefficients: RpcCoefficients,
        heights: &RpcHeights,
    ) -> Result<RpcScene> {
        let bands = image.bands();
        if !file.value_kinds.fits(usize::from(bands)) {
            return Err(Error::Source(format!(
                "{:?} does not fit the {bands} bands of {}",
                file.value_kinds,
                file.path.display()
            )));
        }
        if (0..usize::from(bands)).any(|band| file.value_kinds.band(band) == ValueKind::Peak) {
            return Err(in_file(
                &file.path,
                "is resampled by a kernel or by nearest pixel, and a peak band takes neither"
                    .to_string(),
            ));
        }
        let dtype = image.dtype(file.nodata)?;
        if image.masked() && !dtype.marks_absent_cells() {
            return Err(in_file(
                &file.path,
                "has a mask and no nodata value, and an rpc layer reads no mask".to_string(),
            ));
        }
        let reflectance_scales = match (file.toa_reflectance, file.format) {
            (false, _) => None,
            (true, SceneFormat::Dimap) => {
                Some(dimap_reflectance_scales(&file.path, usize::from(bands))?)
            }
            (true, SceneFormat::GeoTiff | SceneFormat::Til) => Some(
                digital_globe_reflectance_scales(&file.path, usize::from(bands))?,
            ),
        };
        let dtype = match &reflectance_scales {
            Some(_) => Dtype::F32,
            None => dtype,
        };
        let base = image.levels()[0];
        let level_models = image
            .levels()
            .iter()
            .map(|level| {
                let column_ratio = level.width as f64 / base.width as f64;
                let row_ratio = level.height as f64 / base.height as f64;
                // gdal's GDALOverviewDataset rescales the RPC offsets about pixel corners
                let level_coefficients = RpcCoefficients {
                    line_offset: (coefficients.line_offset + 0.5) * row_ratio - 0.5,
                    line_scale: coefficients.line_scale * row_ratio,
                    sample_offset: (coefficients.sample_offset + 0.5) * column_ratio - 0.5,
                    sample_scale: coefficients.sample_scale * column_ratio,
                    ..coefficients.clone()
                };
                RpcModel::new(level_coefficients, heights)
            })
            .collect::<Result<Vec<_>>>()?;
        let transform = |from: &Crs, to: &Crs| {
            projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
                .map_err(|e| Error::Projection(e.to_string()))
        };
        let wgs84_to_output = transform(&Crs::wgs84(), &file.crs)?;
        let output_to_wgs84 = transform(&file.crs, &Crs::wgs84())?;
        let image_pixels = RpcImagePixels {
            model: &level_models[0],
            heights,
            wgs84_to_output: &wgs84_to_output,
            output_to_wgs84: &output_to_wgs84,
        };
        let suggested =
            suggested_warp_output(&image_pixels, base.width as f64, base.height as f64)?;
        let grid = GridSpec {
            origin_x: suggested.extent.min_x,
            origin_y: suggested.extent.max_y,
            base_resolution: suggested.resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        };
        let mut scene = RpcScene {
            path: file.path,
            image,
            nodata: file.nodata,
            continuous_kernel: file.continuous_kernel,
            reflectance_scales,
            dtype,
            bands,
            value_kinds: file.value_kinds,
            crs: file.crs,
            level_models,
            output_to_wgs84,
            grid,
            extent: suggested.extent,
            whole_scene_warps: Vec::new(),
        };
        let whole_scene_warps = (MIN_LEVEL..=MAX_LEVEL)
            .map(|level| scene.whole_scene_warp(level, heights))
            .collect::<Result<Vec<_>>>()?;
        scene.whole_scene_warps = whole_scene_warps;
        Ok(scene)
    }

    fn whole_scene_warp(&self, level: i8, heights: &RpcHeights) -> Result<WholeSceneWarp> {
        let resolution = self.grid.resolution_at(level);
        // extents a few ulps past a whole number of pixels end on it
        let pixels = |length: f64| (length / resolution * (1.0 - 1e-9)).ceil();
        let (columns, rows) = (pixels(self.extent.width()), pixels(self.extent.height()));
        let scene = WindowReq {
            bbox: Bbox::new(
                self.extent.min_x,
                self.extent.max_y - rows * resolution,
                self.extent.min_x + columns * resolution,
                self.extent.max_y,
            ),
            resolution,
            time: None,
        };
        let overview_level = self.overview_level(&scene, heights)?;
        let model = &self.level_models[overview_level];
        let failure = Mutex::new(None);
        let to_input_pixel = |column: f64, row: f64| {
            let x = scene.bbox.min_x + column * resolution;
            let y = scene.bbox.max_y - row * resolution;
            match self.image_pixel(model, x, y, heights) {
                Ok(pixel) => pixel,
                Err(error) => {
                    failure.lock().unwrap().get_or_insert(error);
                    None
                }
            }
        };
        let kernel_scale = kernel_scale(
            to_input_pixel,
            &ScaleWindow {
                first_column: 0.0,
                first_row: 0.0,
                columns: columns as usize,
                rows: rows as usize,
            },
        );
        if let Some(error) = failure.into_inner().unwrap() {
            return Err(error);
        }
        Ok(WholeSceneWarp {
            overview_level,
            kernel_scale,
        })
    }

    fn output_pattern(&self) -> CapsPattern {
        CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(self.dtype)),
            bands: SetField::one(self.bands),
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::ANY,
            chunk_px: SetField::Any,
            value_kinds: SetField::one(self.value_kinds.clone()),
            masked: SetField::one(false),
        })
    }

    fn identity(&self) -> String {
        let tiles = self.image.tiles().iter();
        let tile_versions: Vec<String> = tiles.map(|tile| image_file_version(&tile.path)).collect();
        format!(
            "path={:?} tiles={tile_versions:?} coefficients={:?} nodata={:?} continuous_kernel={:?} reflectance_scales={:?} value_kinds={:?} crs={:?}",
            self.path,
            self.level_models[0].coefficients,
            self.nodata,
            self.continuous_kernel,
            self.reflectance_scales,
            self.value_kinds,
            self.crs
        )
    }

    fn longitude_latitude(&self, x: f64, y: f64) -> Option<(f64, f64)> {
        converted(&self.output_to_wgs84, Coord3d::new(x, y, 0.0))
    }

    fn row_image_pixels(
        &self,
        model: &RpcModel,
        points: &[(f64, f64)],
        heights: &RpcHeights,
    ) -> Result<Vec<Option<(f64, f64)>>> {
        let longitude_latitudes: Option<Vec<(f64, f64)>> = points
            .iter()
            .map(|&(x, y)| self.longitude_latitude(x, y))
            .collect();
        // gdal's warper hands the transformer a row of pixel centres at once, which takes the whole-line DEM path
        if let Some(longitude_latitudes) = longitude_latitudes {
            return model.pixel_lines(&longitude_latitudes, heights);
        }
        points
            .iter()
            .map(|&(x, y)| self.image_pixel(model, x, y, heights))
            .collect()
    }

    fn image_pixel(
        &self,
        model: &RpcModel,
        x: f64,
        y: f64,
        heights: &RpcHeights,
    ) -> Result<Option<(f64, f64)>> {
        match self.longitude_latitude(x, y) {
            Some((longitude, latitude)) => model.pixel_line(longitude, latitude, heights),
            None => Ok(None),
        }
    }

    fn overview_level(&self, out: &WindowReq, heights: &RpcHeights) -> Result<usize> {
        let columns = (out.bbox.width() / out.resolution).round() as usize;
        let rows = (out.bbox.height() / out.resolution).round() as usize;
        // gdalwarp -ovr AUTO with -te and -tr maps a 10 by 10 lattice of output pixel corners to the full scene
        const LATTICE_POINTS: usize = 10;
        let along =
            |size: usize, index: usize| size as f64 * index as f64 / (LATTICE_POINTS - 1) as f64;
        let lattice: Vec<(f64, f64)> = (0..LATTICE_POINTS)
            .flat_map(|column| {
                (0..LATTICE_POINTS).map(move |row| {
                    (
                        out.bbox.min_x + along(columns, column) * out.resolution,
                        out.bbox.max_y - along(rows, row) * out.resolution,
                    )
                })
            })
            .collect();
        let pixels = self.row_image_pixels(&self.level_models[0], &lattice, heights)?;
        let covered = pixel_bounds(&pixels);
        let ratio = |low: f64, high: f64, size: usize| match high > low {
            true => (high - low) / size as f64,
            false => 0.0,
        };
        let column_ratio = ratio(covered.min_x, covered.max_x, columns);
        let row_ratio = ratio(covered.min_y, covered.max_y, rows);
        let target_ratio = column_ratio.min(row_ratio);
        // gdal's GDALBandGetBestOverviewLevel allows overviews up to a tenth coarser than the target
        const RATIO_TOLERANCE: f64 = 0.1;
        if target_ratio < 1.0 + RATIO_TOLERANCE {
            return Ok(0);
        }
        let levels = self.image.levels();
        let base = &levels[0];
        let (mut best_level, mut best_ratio) = (0, 1.0);
        for (index, level) in levels.iter().enumerate().skip(1) {
            let level_ratio = (base.width as f64 / level.width as f64)
                .min(base.height as f64 / level.height as f64);
            if level_ratio >= target_ratio + RATIO_TOLERANCE || level_ratio <= best_ratio {
                continue;
            }
            best_level = index;
            best_ratio = level_ratio;
            if (target_ratio - level_ratio).abs() < RATIO_TOLERANCE {
                break;
            }
        }
        Ok(best_level)
    }

    fn orthorectified(&self, out: &WindowReq, heights: &RpcHeights) -> Result<RasterChunk> {
        let output_level = self.grid.snap_level_below_base(out.resolution);
        let warp = &self.whole_scene_warps[(output_level - MIN_LEVEL) as usize];
        let level = warp.overview_level;
        let model = &self.level_models[level];
        let resolution = out.resolution;
        let columns = (out.bbox.width() / resolution).round() as usize;
        let rows = (out.bbox.height() / resolution).round() as usize;
        let mut centres = Vec::with_capacity(columns * rows);
        for row in 0..rows {
            let y = out.bbox.max_y - (row as f64 + 0.5) * resolution;
            let points: Vec<(f64, f64)> = (0..columns)
                .map(|column| (out.bbox.min_x + (column as f64 + 0.5) * resolution, y))
                .collect();
            centres.extend(self.row_image_pixels(model, &points, heights)?);
        }
        let scene_level = self.image.levels()[level];
        let (scale_x, scale_y) = warp.kernel_scale;
        let window = SceneWindow::covering(
            &centres,
            self.continuous_kernel.reach(scale_x.min(scale_y)) + 1.0,
            (scene_level.width, scene_level.height),
        );
        let scene_bands = self.image.read_window(
            level,
            (window.first_column, window.first_row),
            (window.columns, window.rows),
            self.nodata,
        )?;
        let shared_nodata = self
            .image
            .dtype(self.nodata)?
            .declared_nodata()
            .and_then(Nodata::f64)
            .filter(|_| scene_bands.len() > 1);
        let scene_bands = match shared_nodata {
            Some(nodata) => with_partial_nodata_as_values(&scene_bands, nodata)?,
            None => scene_bands,
        };
        let scene_bands = match &self.reflectance_scales {
            Some(scales) => reflectances(&scene_bands, scales)?,
            None => scene_bands,
        };
        // resampled_bands calls this at pixel centres only when it is given the kernel scale
        let to_input_pixel = |column: f64, row: f64| {
            centres[row as usize * columns + column as usize].map(|(pixel, line)| {
                (
                    pixel - window.first_column as f64,
                    line - window.first_row as f64,
                )
            })
        };
        let bands: Vec<Vec<TypedBand>> = scene_bands
            .iter()
            .enumerate()
            .map(|(index, band)| {
                let resampling = match self.value_kinds.band(index) {
                    ValueKind::Categorical => Resampling::Nearest,
                    _ => Resampling::Kernel(self.continuous_kernel),
                };
                resampled_bands(
                    resampling,
                    std::slice::from_ref(band),
                    (columns, rows),
                    resolution,
                    || warp.kernel_scale,
                    to_input_pixel,
                )
            })
            .collect::<Result<_>>()?;
        let bands = bands.into_iter().flatten().collect();
        let bands = match shared_nodata {
            Some(nodata) if self.reflectance_scales.is_none() => {
                narrowed_with_partial_nodata(bands, self.dtype, nodata)?
            }
            _ => bands,
        };
        Ok(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: out.bbox,
            resolution,
            crs: self.crs.clone(),
        })
    }
}

struct SceneWindow {
    first_column: usize,
    first_row: usize,
    columns: usize,
    rows: usize,
}

impl SceneWindow {
    fn covering(
        pixels: &[Option<(f64, f64)>],
        margin: f64,
        (width, height): (usize, usize),
    ) -> SceneWindow {
        let covered = pixel_bounds(pixels);
        let span = |low: f64, high: f64, limit: usize| {
            let first = (low - margin).floor().clamp(0.0, limit as f64) as usize;
            let end = (high + margin).ceil().clamp(0.0, limit as f64) as usize;
            match end > first {
                true => (first, end - first),
                false => (0, 1),
            }
        };
        let (first_column, columns) = span(covered.min_x, covered.max_x, width);
        let (first_row, rows) = span(covered.min_y, covered.max_y, height);
        SceneWindow {
            first_column,
            first_row,
            columns,
            rows,
        }
    }
}

pub struct RpcSource {
    scene: Arc<RpcScene>,
    height: f64,
}

impl RpcSource {
    pub fn open(file: RpcSceneFile, height: Option<f64>) -> Result<RpcSource> {
        let opened = open_scene(&file)?;
        // gdal's RPC transformer takes the product's HEIGHT_DEFAULT when given no height and no DEM, else 0
        let height = height.or(opened.center_height).unwrap_or(0.0);
        let heights = RpcHeights::Constant(height);
        Ok(RpcSource {
            scene: Arc::new(RpcScene::new(
                file,
                opened.image,
                opened.coefficients,
                &heights,
            )?),
            height,
        })
    }

    pub fn height(&self) -> f64 {
        self.height
    }

    pub fn image(&self) -> &SceneImage {
        &self.scene.image
    }
}

impl Source for RpcSource {
    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(self.scene.output_pattern()))
    }

    fn identity(&self) -> String {
        format!(
            "RpcSource {} height={:?}",
            self.scene.identity(),
            self.height
        )
    }

    fn grid(&self) -> GridSpec {
        self.scene.grid
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.scene.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let (scene, height, req) = (Arc::clone(&self.scene), self.height, *req);
        Box::pin(async move {
            crate::engine::offload(move || {
                let heights = RpcHeights::Constant(height);
                scene.orthorectified(&req, &heights).map(Chunk::Raster)
            })
            .await
        })
    }
}

pub struct RpcOrtho {
    scene: RpcScene,
    dem: Dem,
    dem_crs_name: String,
}

// gdal's cubic DEM kernel reaches two cells past the cell under a point
const DEM_PLAN_MARGIN_CELLS: f64 = 3.0;

impl RpcOrtho {
    pub fn open(
        file: RpcSceneFile,
        dem_source: &dyn Source,
        dem_crs: &iso19111::Crs,
        options: DemOptions,
    ) -> Result<RpcOrtho> {
        let opened = open_scene(&file)?;
        let dem = Dem::new(
            DemGrid::of_source(dem_source)?,
            dem_crs,
            options,
            &opened.coefficients,
        )?;
        let cells = SourceDemCells::new(dem_source)?;
        let heights = RpcHeights::Dem {
            dem: &dem,
            cells: &cells,
        };
        let scene = RpcScene::new(file, opened.image, opened.coefficients, &heights)?;
        Ok(RpcOrtho {
            scene,
            dem,
            dem_crs_name: dem_crs.name().to_string(),
        })
    }
}

impl Transform for RpcOrtho {
    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask {
                dtypes: false,
                bands: false,
                crs: false,
                resolution: false,
                chunk_px: true,
                value_kinds: false,
                masked: false,
            },
            output: self.scene.output_pattern(),
        }
    }

    fn identity(&self) -> String {
        format!(
            "RpcOrtho {} dem_crs={:?} dem_interpolation={:?} dem_missing_value={:?} height={:?} height_scale={:?}",
            self.scene.identity(),
            self.dem_crs_name,
            self.dem.options.interpolation,
            self.dem.options.missing_value,
            self.dem.options.height,
            self.dem.options.height_scale
        )
    }

    fn output_grid(
        &self,
        input: &GridSpec,
        _input_extent: Option<Bbox>,
    ) -> Result<(GridSpec, Option<Bbox>)> {
        let grid = GridSpec {
            chunk_px: input.chunk_px,
            ..self.scene.grid
        };
        Ok((grid, Some(self.scene.extent)))
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        let window = out.bbox;
        const EDGE_POINTS: usize = 21;
        let along = |index: usize, low: f64, high: f64| {
            low + (high - low) * index as f64 / (EDGE_POINTS - 1) as f64
        };
        let edge_points = (0..EDGE_POINTS).flat_map(|index| {
            let x = along(index, window.min_x, window.max_x);
            let y = along(index, window.min_y, window.max_y);
            [
                (x, window.min_y),
                (x, window.max_y),
                (window.min_x, y),
                (window.max_x, y),
            ]
        });
        let longitude_latitudes: Vec<(f64, f64)> = edge_points
            .filter_map(|(x, y)| self.scene.longitude_latitude(x, y))
            .collect();
        let bbox = self
            .dem
            .cell_window(&longitude_latitudes, DEM_PLAN_MARGIN_CELLS)
            .ok_or_else(|| {
                Error::Projection(format!(
                    "no point of the window {:?} reaches the DEM CRS",
                    out.bbox
                ))
            })?;
        Ok(out.with_window(bbox, self.dem.grid.geotransform[1]))
    }

    fn spread(&self, _dirty: &Bbox, _resolution: f64) -> DirtyArea {
        DirtyArea::All
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let cells = DemWindow::from_chunk(input.raster()?, &self.dem.grid)?;
        let heights = RpcHeights::Dem {
            dem: &self.dem,
            cells: &cells,
        };
        self.scene.orthorectified(out, &heights).map(Chunk::Raster)
    }
}

fn pixel_line(
    coefficients: &RpcCoefficients,
    longitude: f64,
    latitude: f64,
    height: f64,
) -> (f64, f64) {
    let mut longitude_difference = longitude - coefficients.longitude_offset;
    // gdal's RPCTransformPoint brings longitudes across the antimeridian back beside the offset
    if longitude_difference < -270.0 {
        longitude_difference += 360.0;
    } else if longitude_difference > 270.0 {
        longitude_difference -= 360.0;
    }
    let x = longitude_difference / coefficients.longitude_scale;
    let y = (latitude - coefficients.latitude_offset) / coefficients.latitude_scale;
    let z = (height - coefficients.height_offset) / coefficients.height_scale;
    let terms = [
        1.0,
        x,
        y,
        z,
        x * y,
        x * z,
        y * z,
        x * x,
        y * y,
        z * z,
        x * y * z,
        x * x * x,
        x * y * y,
        x * z * z,
        x * x * y,
        y * y * y,
        y * z * z,
        x * x * z,
        y * y * z,
        z * z * z,
    ];
    let sample = polynomial(&terms, &coefficients.sample_numerator)
        / polynomial(&terms, &coefficients.sample_denominator);
    let line = polynomial(&terms, &coefficients.line_numerator)
        / polynomial(&terms, &coefficients.line_denominator);
    // RPCs put 0, 0 at the center of the first pixel, and gdal at its corner
    (
        sample * coefficients.sample_scale + coefficients.sample_offset + 0.5,
        line * coefficients.line_scale + coefficients.line_offset + 0.5,
    )
}

fn polynomial(terms: &[f64; 20], coefficients: &[f64; 20]) -> f64 {
    // gdal sums the even and the odd terms apart, in its sse2 build and its plain one
    let mut even = 0.0;
    let mut odd = 0.0;
    for index in (0..20).step_by(2) {
        even += terms[index] * coefficients[index];
        odd += terms[index + 1] * coefficients[index + 1];
    }
    even + odd
}

pub(crate) fn inverted_geotransform(geotransform: &[f64; 6]) -> Option<[f64; 6]> {
    let [
        x_origin,
        x_per_column,
        x_per_row,
        y_origin,
        y_per_column,
        y_per_row,
    ] = *geotransform;
    // gdal's GDALInvGeoTransform inverts a geotransform without rotation term by term
    if x_per_row == 0.0 && y_per_column == 0.0 && x_per_column != 0.0 && y_per_row != 0.0 {
        return Some([
            -x_origin / x_per_column,
            1.0 / x_per_column,
            0.0,
            -y_origin / y_per_row,
            0.0,
            1.0 / y_per_row,
        ]);
    }
    let determinant = x_per_column * y_per_row - x_per_row * y_per_column;
    let magnitude = x_per_column
        .abs()
        .max(x_per_row.abs())
        .max(y_per_column.abs().max(y_per_row.abs()));
    if determinant.abs() <= 1e-10 * magnitude * magnitude {
        return None;
    }
    let inverse_determinant = 1.0 / determinant;
    Some([
        (x_per_row * y_origin - x_origin * y_per_row) * inverse_determinant,
        y_per_row * inverse_determinant,
        -x_per_row * inverse_determinant,
        (-x_per_column * y_origin + x_origin * y_per_column) * inverse_determinant,
        -y_per_column * inverse_determinant,
        x_per_column * inverse_determinant,
    ])
}

pub(crate) struct KeywordText<'a> {
    text: &'a [u8],
    next: usize,
    keywords: Vec<(String, String)>,
}

// gdal's CPLKeywordParser stops at this group depth
const KEYWORD_GROUP_DEPTH_LIMIT: usize = 100;

impl<'a> KeywordText<'a> {
    pub(crate) fn parse(text: &'a str) -> std::result::Result<Self, String> {
        let mut parsed = KeywordText {
            text: text.as_bytes(),
            next: 0,
            keywords: Vec::new(),
        };
        parsed
            .read_group("", 0)
            .ok_or_else(|| "is no keyword file gdal's CPLKeywordParser reads".to_string())?;
        Ok(parsed)
    }

    pub(crate) fn get(&self, path: &str) -> Option<&str> {
        self.keywords
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(path))
            .map(|(_, value)| value.as_str())
    }

    pub(crate) fn names(&self) -> impl Iterator<Item = &str> {
        self.keywords.iter().map(|(name, _)| name.as_str())
    }

    fn peek(&self) -> u8 {
        self.text.get(self.next).copied().unwrap_or(0)
    }

    fn read_group(&mut self, prefix: &str, depth: usize) -> Option<()> {
        if depth == KEYWORD_GROUP_DEPTH_LIMIT {
            return None;
        }
        loop {
            let (name, value) = self.read_pair()?;
            if name.eq_ignore_ascii_case("BEGIN_GROUP") || name.eq_ignore_ascii_case("GROUP") {
                self.read_group(&format!("{prefix}{value}."), depth + 1)?;
            } else if name
                .get(..3)
                .is_some_and(|start| start.eq_ignore_ascii_case("END"))
            {
                return Some(());
            } else {
                let path = format!("{prefix}{name}");
                // gdal's CSLSetNameValue replaces a name already set, without regard to case
                match self
                    .keywords
                    .iter_mut()
                    .find(|(known, _)| known.eq_ignore_ascii_case(&path))
                {
                    Some(known) => known.1 = value,
                    None => self.keywords.push((path, value)),
                }
            }
        }
    }

    fn read_pair(&mut self) -> Option<(String, String)> {
        let name = self.read_word()?;
        self.skip_white();
        if name.eq_ignore_ascii_case("END") {
            return Some((name, String::new()));
        }
        if self.peek() != b'=' {
            // isis3 writes nothing after its end group and end object keywords
            let ends =
                name.eq_ignore_ascii_case("End_Group") || name.eq_ignore_ascii_case("End_Object");
            return ends.then_some((name, String::new()));
        }
        self.next += 1;
        self.skip_white();
        let mut value = String::new();
        if self.peek() == b'(' {
            let mut depth = 0;
            let mut last = self.next;
            while let Some(word) = self.read_word() {
                if last == self.next {
                    break;
                }
                self.skip_white();
                last = self.next;
                value.push_str(&word);
                let mut in_quote = false;
                let mut closed = false;
                for byte in word.bytes() {
                    match byte {
                        b'"' => in_quote = !in_quote,
                        b'(' if !in_quote => depth += 1,
                        b')' if !in_quote => {
                            depth -= 1;
                            if depth == 0 {
                                closed = true;
                                break;
                            }
                        }
                        _ => {}
                    }
                }
                if closed {
                    break;
                }
            }
        } else if let Some(line_value) = self.unquoted_line_value() {
            value = line_value;
            return Some((name, value));
        } else {
            value = self.read_word()?;
        }
        self.skip_white();
        if self.peek() != b'<' {
            return Some((name, value));
        }
        value.push(' ');
        while let Some(word) = self.read_word() {
            self.skip_white();
            value.push_str(&word);
            if word.ends_with('>') {
                break;
            }
        }
        Some((name, value))
    }

    fn unquoted_line_value(&mut self) -> Option<String> {
        // gdal reads `key = value with spaces;` to the line end, as older gdal wrote .IMD values without quotes
        let rest = &self.text[self.next..];
        let line_feed = rest.iter().position(|&byte| byte == b'\n')?;
        let line = String::from_utf8_lossy(&rest[..line_feed]).into_owned();
        let semicolon = line.find(';')?;
        let carriage_return = line.find('\r');
        let ends_after_semicolon = match carriage_return {
            Some(position) => position + 1 == line.len() && semicolon + 1 == position,
            None => semicolon + 1 == line.len(),
        };
        let quoted = line.starts_with('\'') || line.starts_with('"');
        let bracketed = line.contains('<') && line.contains('>');
        if !ends_after_semicolon || quoted || bracketed {
            return None;
        }
        self.next += line_feed;
        Some(line[..semicolon].trim_end_matches(' ').to_string())
    }

    fn read_word(&mut self) -> Option<String> {
        self.skip_white();
        if matches!(self.peek(), 0 | b'=') {
            return None;
        }
        let start = self.next;
        while !matches!(self.peek(), 0 | b'=' | b';') && !is_c_space(self.peek()) {
            let quote = self.peek();
            self.next += 1;
            if matches!(quote, b'"' | b'\'') {
                while self.peek() != quote {
                    if self.peek() == 0 {
                        return None;
                    }
                    self.next += 1;
                }
                self.next += 1;
            }
        }
        let word = String::from_utf8_lossy(&self.text[start..self.next]).into_owned();
        if self.peek() == b';' {
            self.next += 1;
        }
        Some(word)
    }

    fn skip_white(&mut self) {
        loop {
            let rest = &self.text[self.next..];
            match rest {
                [byte, ..] if is_c_space(*byte) => self.next += 1,
                [b'/', b'*', ..] => match rest[2..].windows(2).position(|pair| pair == b"*/") {
                    Some(end) => self.next += 2 + end + 2,
                    None => {
                        self.next = self.text.len();
                        return;
                    }
                },
                [b'#', ..] => {
                    let line_end = rest
                        .iter()
                        .position(|&byte| matches!(byte, b'\n' | b'\r'))
                        .unwrap_or(rest.len());
                    self.next += line_end;
                }
                _ => return,
            }
        }
    }
}

fn is_c_space(byte: u8) -> bool {
    // c's isspace also takes the vertical tab, which rust's is_ascii_whitespace leaves out
    byte.is_ascii_whitespace() || byte == 0x0b
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Crs;
    use crate::caps::ValueKind;
    use crate::elements::RasterSrc;
    use crate::elements::reproject::suggested_warp_output;
    use crate::window::Bbox;
    use terrano_core::{BandedRaster, Raster};

    const MD_DG_RPB: &str = include_str!("../../tests/rpc_fixture/md_dg.RPB");

    fn md_dg() -> RpcCoefficients {
        coefficients_from_metadata(&rpb_metadata(MD_DG_RPB).unwrap()).unwrap()
    }

    #[test]
    fn rpb_files_read_as_gdal_reads_them() {
        // gdalinfo -json on an image beside gdal's md_dg.RPB
        let rpc = md_dg();
        assert_eq!((rpc.line_offset, rpc.sample_offset), (812.0, 850.0));
        assert_eq!(
            (rpc.latitude_offset, rpc.longitude_offset),
            (41.8791, 12.5798)
        );
        assert_eq!((rpc.height_offset, rpc.height_scale), (95.0, 501.0));
        assert_eq!(rpc.error_bias, 1.49);
        assert_eq!(rpc.line_numerator[..2], [-6.181087e-3, 3.510113e-2]);
        assert_eq!(rpc.sample_denominator[19], 0.0);
    }

    #[test]
    fn the_model_transforms_as_gdal_does_at_a_constant_height() {
        // gdal 3.13.3 Transformer with METHOD=RPC and RPC_HEIGHT=100 on an image beside md_dg.RPB
        let heights = RpcHeights::Constant(100.0);
        let model = RpcModel::new(md_dg(), &heights).unwrap();
        let cases = [
            (
                (0.5, 0.5),
                (12.56301968319009, 41.89035081723098),
                (0.5000080113762806, 0.49997018098747503),
            ),
            (
                (100.0, 200.0),
                (12.565046052043085, 41.887519124744685),
                (100.00000056055376, 199.9999828714059),
            ),
            (
                (1600.25, 1500.75),
                (12.594655873902557, 41.869400219459905),
                (1600.2499952323287, 1500.7500200082172),
            ),
        ];
        for ((pixel, line), longitude_latitude, back) in cases {
            let found = model
                .longitude_latitude(pixel, line, &heights)
                .unwrap()
                .unwrap();
            assert_eq!(found, longitude_latitude);
            let found_back = model.pixel_line(found.0, found.1, &heights).unwrap();
            assert_eq!(found_back, Some(back));
        }
    }

    const GDAL_RPC: &str = include_str!("../../tests/rpc_fixture/gdal_rpc.json");

    fn number(value: &serde_json::Value) -> f64 {
        value.as_str().unwrap().parse().unwrap()
    }

    fn pair(value: &serde_json::Value) -> Option<(f64, f64)> {
        let pair = value.as_array()?;
        Some((number(&pair[0]), number(&pair[1])))
    }

    fn synthetic_dem_cell(column: usize, row: usize, nodata: f64) -> f64 {
        let in_block = |columns: Range<usize>, rows: Range<usize>| {
            columns.contains(&column) && rows.contains(&row)
        };
        let nodata_cell = matches!((column, row), (10, 10) | (11, 10) | (30, 20))
            || in_block(44..48, 4..8)
            || in_block(40..42, 30..32);
        if nodata_cell {
            return nodata;
        }
        50.0 + 4.0 * column as f64 + 2.5 * row as f64 + ((7 * column + 3 * row) % 11) as f64 * 0.5
    }

    #[test]
    fn compound_dem_crs_without_its_geoid_grid_is_refused() {
        let crs = Crs::parse_projicio("EPSG:4326+5773").unwrap();
        let error = transform_from_wgs84(&crs, &md_dg()).err().unwrap();
        assert!(error.to_string().contains("us_nga_egm96_15.tif"), "{error}");
    }

    fn fixture_dem_source(fixture: &serde_json::Value, name: &str) -> RasterSrc {
        let nodata = number(&fixture["nodata"]);
        let dem_fixture = &fixture["dems"][name];
        let columns = dem_fixture["columns"].as_u64().unwrap() as usize;
        let rows = dem_fixture["rows"].as_u64().unwrap() as usize;
        let geotransform: Vec<f64> = dem_fixture["geotransform"]
            .as_array()
            .unwrap()
            .iter()
            .map(number)
            .collect();
        let values = (0..rows)
            .flat_map(|row| (0..columns).map(move |column| synthetic_dem_cell(column, row, nodata)))
            .collect();
        let band = Raster::from_vec(columns, rows, values, geotransform[1], nodata).unwrap();
        let epsg = dem_fixture["epsg"].as_u64().unwrap() as u32;
        RasterSrc::new(
            BandedRaster::new(vec![band]).unwrap(),
            geotransform[0],
            geotransform[3],
            Crs::from_epsg(epsg).unwrap(),
            ValueKind::Continuous,
        )
    }

    fn fixture_dem(fixture: &serde_json::Value, case: &serde_json::Value) -> (Dem, RasterSrc) {
        let name = case["dem"].as_str().unwrap();
        let source = fixture_dem_source(fixture, name);
        let interpolation = match case["interpolation"].as_str().unwrap() {
            "near" => DemInterpolation::Near,
            "bilinear" => DemInterpolation::Bilinear,
            "cubic" => DemInterpolation::Cubic,
            other => panic!("the fixture names interpolation {other}"),
        };
        let options = DemOptions {
            interpolation,
            missing_value: case["missing_value"]
                .as_str()
                .map(|value| value.parse().unwrap()),
            height: number(&fixture["height"]),
            height_scale: number(&fixture["height_scale"]),
        };
        let crs = match case["dem_crs"].as_str() {
            Some(dem_crs) => Crs::parse_projicio(dem_crs).unwrap(),
            None => {
                let epsg = fixture["dems"][name]["epsg"].as_u64().unwrap() as u32;
                create_coordinate_reference_system(epsg).unwrap()
            }
        };
        let grid = DemGrid::of_source(&source).unwrap();
        let dem = Dem::new(grid, &crs, options, &md_dg()).unwrap();
        (dem, source)
    }

    #[test]
    fn source_dem_cells_read_every_cell_of_a_dem_wider_than_a_chunk() {
        let fixture: serde_json::Value = serde_json::from_str(GDAL_RPC).unwrap();
        let source = fixture_dem_source(&fixture, "world");
        assert!(source.grid().chunk_px < 360);
        let cells = SourceDemCells::new(&source).unwrap();
        let nodata = number(&fixture["nodata"]);
        for row in 0..180 {
            for column in 0..360 {
                let expected = match synthetic_dem_cell(column, row, nodata) {
                    value if value == nodata => f64::NAN,
                    value => value,
                };
                let found = cells.cell(column, row).unwrap();
                assert!(
                    found == expected || (found.is_nan() && expected.is_nan()),
                    "column {column}, row {row}: {found}, expected {expected}"
                );
            }
        }
    }

    #[test]
    fn dem_heights_match_gdal() {
        // a 30 by 26 cell window of proj-data's EGM2008 grid, cut with gdal_translate -srcwin 4608 1142 30 26
        projicio_core::horizontal_shift_grid::register_from_directory(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture"),
            "us_nga_egm08_25.tif",
        )
        .unwrap();
        // gdal 3.13.3's Transformer over the same synthetic DEMs
        let fixture: serde_json::Value = serde_json::from_str(GDAL_RPC).unwrap();
        let mut mismatches = Vec::new();
        for case in fixture["cases"].as_array().unwrap() {
            let (dem, source) = fixture_dem(&fixture, case);
            let cells = SourceDemCells::new(&source).unwrap();
            let heights = RpcHeights::Dem {
                dem: &dem,
                cells: &cells,
            };
            let model = RpcModel::new(md_dg(), &heights).unwrap();
            let points: Vec<(f64, f64)> = case["points"]
                .as_array()
                .unwrap()
                .iter()
                .map(|point| pair(point).unwrap())
                .collect();
            let expected: Vec<Option<(f64, f64)>> = case["expected"]
                .as_array()
                .unwrap()
                .iter()
                .map(pair)
                .collect();
            let found: Vec<Option<(f64, f64)>> = match case["direction"].as_str().unwrap() {
                "forward" => points
                    .iter()
                    .map(|&(longitude, latitude)| {
                        model.pixel_line(longitude, latitude, &heights).unwrap()
                    })
                    .collect(),
                "forward_row" => model.pixel_lines(&points, &heights).unwrap(),
                "inverse" => points
                    .iter()
                    .map(|&(pixel, line)| model.longitude_latitude(pixel, line, &heights).unwrap())
                    .collect(),
                other => panic!("the fixture names direction {other}"),
            };
            // projicio and PROJ give UTM coordinates and geoid heights a few ulps apart, which moves heights over a DEM read through a transform
            let reads_through_transform = case["dem"] == "utm" || case["dem_crs"].is_string();
            let tolerance = if reads_through_transform { 1e-9 } else { 0.0 };
            let agrees =
                |found: Option<(f64, f64)>, expected: Option<(f64, f64)>| match (found, expected) {
                    (Some(found), Some(expected)) => {
                        (found.0 - expected.0).abs() <= tolerance
                            && (found.1 - expected.1).abs() <= tolerance
                    }
                    (found, expected) => found == expected,
                };
            for ((point, found), expected) in points.iter().zip(found).zip(expected) {
                if !agrees(found, expected) {
                    mismatches.push(format!(
                        "{} {} {} {} {} at {point:?}: {found:?}, gdal {expected:?}",
                        case["dem"],
                        case["dem_crs"],
                        case["interpolation"],
                        case["missing_value"],
                        case["direction"]
                    ));
                }
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    fn window_past_the_dem(source: &RasterSrc) -> DemWindow {
        let grid = DemGrid::of_source(source).unwrap();
        let extent = source.extent().unwrap();
        let resolution = grid.geotransform[1];
        let request = WindowReq {
            bbox: Bbox::new(
                extent.min_x - 3.0 * resolution,
                extent.min_y - resolution,
                extent.max_x + 2.0 * resolution,
                extent.max_y + 2.0 * resolution,
            ),
            resolution,
            time: None,
        };
        let chunk = block_on(source.read(&request)).unwrap();
        DemWindow::from_chunk(chunk.raster().unwrap(), &grid).unwrap()
    }

    #[test]
    fn the_suggested_grid_over_the_model_matches_gdal() {
        // gdal 3.13.3's SuggestedWarpOutput over a Transformer with METHOD=RPC, on an image beside md_dg.RPB
        let fixture: serde_json::Value = serde_json::from_str(GDAL_RPC).unwrap();
        let image_columns = fixture["image_columns"].as_f64().unwrap();
        let image_rows = fixture["image_rows"].as_f64().unwrap();
        let mut mismatches = Vec::new();
        for case in fixture["grids"].as_array().unwrap() {
            let dem = case["dem"].is_string().then(|| {
                let (dem, source) = fixture_dem(&fixture, case);
                (dem, window_past_the_dem(&source))
            });
            let heights = match &dem {
                Some((dem, cells)) => RpcHeights::Dem { dem, cells },
                None => RpcHeights::Constant(number(&fixture["height"])),
            };
            let model = RpcModel::new(md_dg(), &heights).unwrap();
            let crs = Crs::parse(case["crs"].as_str().unwrap()).unwrap();
            let transform = |from: &Crs, to: &Crs| {
                projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
                    .unwrap()
            };
            let pixels = RpcImagePixels {
                model: &model,
                heights: &heights,
                wgs84_to_output: &transform(&Crs::wgs84(), &crs),
                output_to_wgs84: &transform(&crs, &Crs::wgs84()),
            };
            let found = suggested_warp_output(&pixels, image_columns, image_rows).unwrap();
            // utm coordinates go through libm's trig, whose last bit differs between glibc and macos
            let utm = case["crs"] != "EPSG:4326" || case["dem"] == "utm";
            let (coordinate_tolerance, resolution_tolerance) = match utm {
                true => (1e-9, 1e-13),
                false => (0.0, 0.0),
            };
            let resolution = number(&case["resolution"]);
            let counts = |length: f64| (length / found.resolution + 0.5) as u64;
            let within =
                |found: f64, key: &str| (found - number(&case[key])).abs() <= coordinate_tolerance;
            let agrees = within(found.extent.min_x, "min_x")
                && within(found.extent.max_y, "max_y")
                && (found.resolution - resolution).abs() <= resolution_tolerance * resolution
                && counts(found.extent.width()) == case["columns"].as_u64().unwrap()
                && counts(found.extent.height()) == case["rows"].as_u64().unwrap();
            if !agrees {
                mismatches.push(format!(
                    "{} {}: min_x {} max_y {} resolution {} {} x {} pixels, gdal {case}",
                    case["dem"],
                    case["crs"],
                    found.extent.min_x,
                    found.extent.max_y,
                    found.resolution,
                    counts(found.extent.width()),
                    counts(found.extent.height())
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    fn orthorectified_windows_match_gdalwarp() {
        // windows of gdal 3.13.3's gdalwarp -rpc -et 0 over the whole of rpc_scene.tif beside md_dg.RPB, which has overviews at 3 and 9
        let fixture: serde_json::Value = serde_json::from_str(GDAL_RPC).unwrap();
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        fs::copy(
            fixtures.join("md_dg.RPB"),
            directory.path().join("scene.RPB"),
        )
        .unwrap();
        let mut mismatches = Vec::new();
        for warp in fixture["warps"].as_array().unwrap() {
            let bounds: Vec<f64> = warp["bounds"]
                .as_array()
                .unwrap()
                .iter()
                .map(number)
                .collect();
            let out = WindowReq {
                bbox: Bbox::new(bounds[0], bounds[1], bounds[2], bounds[3]),
                resolution: number(&warp["resolution"]),
                time: None,
            };
            let (value_kind, continuous_kernel) = match warp["resampling"].as_str().unwrap() {
                "near" => (ValueKind::Categorical, Kernel::Bilinear),
                "bilinear" => (ValueKind::Continuous, Kernel::Bilinear),
                "cubic" => (ValueKind::Continuous, Kernel::Cubic),
                other => panic!("{other}"),
            };
            let file = RpcSceneFile {
                path: scene.clone(),
                format: SceneFormat::GeoTiff,
                value_kinds: value_kind.into(),
                nodata: None,
                continuous_kernel,
                toa_reflectance: false,
                crs: Crs::parse(warp["crs"].as_str().unwrap()).unwrap(),
            };
            let chunk = match warp["dem"].as_str() {
                None => {
                    let source = RpcSource::open(file, Some(number(&fixture["height"]))).unwrap();
                    block_on(source.read(&out)).unwrap()
                }
                Some(_) => {
                    let (dem, dem_source) = fixture_dem(&fixture, warp);
                    let dem_crs = create_coordinate_reference_system(4326).unwrap();
                    let ortho = RpcOrtho::open(file, &dem_source, &dem_crs, dem.options).unwrap();
                    let pulled = block_on(dem_source.read(&ortho.plan(&out).unwrap())).unwrap();
                    ortho.compute(&out, &pulled).unwrap()
                }
            };
            let found = chunk
                .raster()
                .unwrap()
                .bands
                .band(0)
                .unwrap()
                .to_raster()
                .unwrap();
            let expected: Vec<f64> = warp["values"]
                .as_array()
                .unwrap()
                .iter()
                .map(|value| value.as_f64().unwrap())
                .collect();
            let differing = found
                .data()
                .iter()
                .zip(&expected)
                .filter(|(found, expected)| found != expected)
                .count();
            if differing > 0 {
                mismatches.push(format!(
                    "{} {} {}: {differing} of {} pixels differ, first row {:?}, gdal {:?}",
                    warp["dem"],
                    warp["crs"],
                    warp["resampling"],
                    expected.len(),
                    &found.data()[..12],
                    &expected[..12]
                ));
            }
        }
        assert!(mismatches.is_empty(), "{}", mismatches.join("\n"));
    }

    #[test]
    fn a_pixel_is_nodata_only_where_every_band_is() {
        let dtype = Dtype::U16 { nodata: Some(0) };
        let raster =
            |values: &[f64]| Raster::from_vec(values.len(), 1, values.to_vec(), 1.0, f64::NAN);
        let narrowed_samples = |bands: Vec<TypedBand>| -> Vec<Vec<u16>> {
            narrowed_with_partial_nodata(bands, dtype, 0.0)
                .unwrap()
                .iter()
                .map(|band| match band {
                    TypedBand::U16 { samples, .. } => samples.values().to_vec(),
                    other => panic!("{:?}", other.format()),
                })
                .collect()
        };

        let scene = [[f64::NAN, f64::NAN, 8.0], [f64::NAN, 40.0, 9.0]]
            .map(|values| narrowed_raster(dtype, &raster(&values).unwrap()).unwrap());
        let resampled = resampled_bands(
            Resampling::Kernel(Kernel::Bilinear),
            &with_partial_nodata_as_values(&scene, 0.0).unwrap(),
            (3, 1),
            1.0,
            || (1.0, 1.0),
            |column, row| Some((if column < 2.0 { column + 0.25 } else { column }, row)),
        );
        assert_eq!(
            narrowed_samples(resampled.unwrap()),
            [[0, 2, 8], [0, 32, 9]]
        );

        let one_cell = |value: f64| TypedBand::F64(raster(&[value]).unwrap());
        assert_eq!(
            narrowed_samples(vec![one_cell(0.2), one_cell(3.0)]),
            [[0], [3]]
        );
        assert_eq!(
            narrowed_samples(vec![one_cell(0.2), one_cell(0.3)]),
            [[1], [1]]
        );
        assert_eq!(
            narrowed_samples(vec![one_cell(-4.0), one_cell(3.0)]),
            [[0], [3]]
        );
        assert_eq!(
            narrowed_samples(vec![one_cell(-4.0), one_cell(0.3)]),
            [[1], [1]]
        );
    }

    #[test]
    fn a_window_past_the_last_overview_equals_its_part_of_a_larger_one() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        fs::copy(
            fixtures.join("md_dg.RPB"),
            directory.path().join("scene.RPB"),
        )
        .unwrap();
        for continuous_kernel in [Kernel::Bilinear, Kernel::Cubic] {
            let file = RpcSceneFile {
                path: scene.clone(),
                format: SceneFormat::GeoTiff,
                value_kinds: ValueKind::Continuous.into(),
                nodata: None,
                continuous_kernel,
                toa_reflectance: false,
                crs: Crs::wgs84(),
            };
            let source = RpcSource::open(file, Some(0.0)).unwrap();
            // rpc_scene.tif's last overview is at 9
            let resolution = source.grid().base_resolution * 64.0;
            let extent = source.extent().unwrap();
            let (left, top) = (
                extent.min_x + 8.0 * resolution,
                extent.max_y - 8.0 * resolution,
            );
            let values = |first: usize, size: usize| {
                let min_x = left + first as f64 * resolution;
                let max_y = top - first as f64 * resolution;
                let length = size as f64 * resolution;
                let out = WindowReq {
                    bbox: Bbox::new(min_x, max_y - length, min_x + length, max_y),
                    resolution,
                    time: None,
                };
                let chunk = block_on(source.read(&out)).unwrap();
                let band = chunk
                    .raster()
                    .unwrap()
                    .bands
                    .band(0)
                    .unwrap()
                    .to_raster()
                    .unwrap();
                band.data().to_vec()
            };
            let larger = values(0, 8);
            let part: Vec<f64> = (2..6)
                .flat_map(|row| larger[row * 8 + 2..row * 8 + 6].to_vec())
                .collect();
            assert!(part.iter().all(|value| *value > 0.0), "{part:?}");
            assert_eq!(values(2, 4), part, "{continuous_kernel:?}");
        }
    }

    #[test]
    fn rpc_text_files_skip_units_after_values() {
        let mut text = "LINE_OFF: 16201.00 pixels\r\nSAMP_OFF: 15184.00 pixels\nLAT_OFF: +39.1366 degrees\nLONG_OFF: -084.4997 degrees\nHEIGHT_OFF: 243.000 meters\nLINE_SCALE: 16202.00 pixels\nSAMP_SCALE: 15185.00 pixels\nLAT_SCALE: 0.1259 degrees\nLONG_SCALE: 0.1729 degrees\nHEIGHT_SCALE: 500.000 meters\n".to_string();
        for name in [
            "LINE_NUM_COEFF",
            "LINE_DEN_COEFF",
            "SAMP_NUM_COEFF",
            "SAMP_DEN_COEFF",
        ] {
            for index in 1..=20 {
                text.push_str(&format!("{name}_{index}: {}\n", index as f64 / 100.0));
            }
        }
        let rpc = coefficients_from_metadata(&rpc_text_metadata(&text).unwrap()).unwrap();
        assert_eq!((rpc.line_offset, rpc.height_offset), (16201.0, 243.0));
        assert_eq!(rpc.error_bias, -1.0);
        assert_eq!(rpc.line_numerator[0], 0.01);
        assert_eq!(rpc.line_numerator[9], 0.1);
        assert_eq!(rpc.sample_denominator[19], 0.2);
    }

    #[test]
    fn a_scene_or_rpb_rewritten_in_place_has_another_identity() {
        let directory = tempfile::tempdir().unwrap();
        let scene = directory.path().join("scene.tif");
        let rpb = directory.path().join("scene.RPB");
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture");
        fs::copy(fixtures.join("rpc_scene.tif"), &scene).unwrap();
        fs::write(&rpb, MD_DG_RPB).unwrap();
        let identity = || {
            let file = RpcSceneFile {
                path: scene.clone(),
                format: SceneFormat::GeoTiff,
                value_kinds: ValueKind::Continuous.into(),
                nodata: None,
                continuous_kernel: Kernel::Bilinear,
                toa_reflectance: false,
                crs: Crs::wgs84(),
            };
            RpcSource::open(file, Some(0.0)).unwrap().identity()
        };
        let first = identity();
        assert_eq!(identity(), first);

        let an_hour_ago = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        let file = File::options().write(true).open(&scene).unwrap();
        file.set_modified(an_hour_ago).unwrap();
        let rewritten_scene = identity();
        assert_ne!(rewritten_scene, first);

        let shifted = MD_DG_RPB.replace("lineOffset = 812;", "lineOffset = 813;");
        assert_ne!(shifted, MD_DG_RPB);
        fs::write(&rpb, shifted).unwrap();
        assert_ne!(identity(), rewritten_scene);
    }

    #[test]
    fn an_rpb_beside_the_image_comes_before_its_rpc_text() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("scene.tif");
        fs::write(directory.path().join("scene.rpb"), MD_DG_RPB).unwrap();
        fs::write(directory.path().join("scene_RPC.TXT"), "LINE_OFF: 1\n").unwrap();
        let rpc = sidecar_rpc_coefficients(&image).unwrap().unwrap();
        assert_eq!(rpc.line_offset, 812.0);
    }

    #[test]
    fn an_isd_xml_beside_the_image_gives_its_rpb_node_over_rpc_text() {
        let directory = tempfile::tempdir().unwrap();
        let image = directory.path().join("scene.tif");
        fs::write(
            directory.path().join("scene.XML"),
            include_str!("../../tests/rpc_fixture/md_dg_2.XML"),
        )
        .unwrap();
        fs::write(directory.path().join("scene_rpc.txt"), "LINE_OFF: 1\n").unwrap();
        let rpc = sidecar_rpc_coefficients(&image).unwrap().unwrap();
        // gdal 3.13.3's gdalinfo on gdal's md_dg_2.tif beside md_dg_2.XML
        assert_eq!((rpc.error_bias, rpc.error_random), (1.49, 0.58));
        assert_eq!((rpc.line_offset, rpc.sample_offset), (812.0, 850.0));
        assert_eq!(
            (rpc.latitude_offset, rpc.longitude_offset),
            (41.8791, 12.5798)
        );
        assert_eq!((rpc.line_scale, rpc.height_scale), (938.0, 501.0));
        assert_eq!(rpc.line_numerator[0], -6.181087e-3);
        assert_eq!(rpc.line_numerator[19], -9.876_127e-8);
    }

    #[test]
    fn tag_values_round_as_printf_15g_rounds() {
        assert_eq!(
            fifteen_significant_digits(0.123_456_789_012_345_67),
            0.123_456_789_012_346
        );
    }
}
