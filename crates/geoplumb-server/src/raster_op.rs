use std::fs::File;
use std::sync::Arc;
use std::time::Duration;

use geoplumb::element::CellsHeldByRead;
use geoplumb::elements::{BandMath, Reproject, RuggednessAlgorithm, projected_envelope};
use geoplumb::export::{COG_TILE_PX, ExportGrid, TiffOptions, overview_levels, write_geotiff};
use geoplumb::window::GridSpec;
use geoplumb::{Bbox, Caps, CapsSet, Crs, Engine, Graph, NodeId, Source};
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::config::{
    ClassRange, CrsConfig, FocalOpConfig, OpConfig, UnaryOpConfig, WorkAreaConfig,
};
use crate::export::{MAX_EXPORT_VALUES, stored_values};
use crate::{ChainFiles, OpChain, add_ops, add_work_area};

// a request can name only these ops, and none of them may take a path, a url or a layer name
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum PublishedOp {
    #[schemars(
        title = "Slope",
        description = "How steep the ground is, in degrees.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Slope,
    #[schemars(
        title = "Aspect",
        description = "The compass direction a slope faces, in degrees from north. Flat ground has no value.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Aspect,
    #[schemars(
        title = "Hillshade",
        description = "The ground lit by a sun at a chosen place in the sky, from 1 for dark to 255 for bright.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Hillshade {
        #[serde(default = "default_azimuth")]
        #[schemars(title = "Direction of the sun", range(min = 0.0, max = 360.0), extend("x-unit" = "°"))]
        azimuth: f64,
        #[serde(default = "default_altitude")]
        #[schemars(title = "Height of the sun", range(min = 0.0, max = 90.0), extend("x-unit" = "°"))]
        altitude: f64,
    },
    #[schemars(
        title = "Ruggedness",
        description = "How much a cell differs from its eight neighbours, in metres.",
        extend("x-input" = "elevation")
    )]
    Tri {
        #[serde(default)]
        #[schemars(title = "Formula")]
        algorithm: RuggednessAlgorithm,
    },
    #[schemars(
        title = "Topographic position",
        description = "The height of a cell above the mean of its eight neighbours, in metres.",
        extend("x-input" = "elevation")
    )]
    Tpi,
    #[schemars(
        title = "Roughness",
        description = "The largest height difference between a cell and its eight neighbours, in metres.",
        extend("x-input" = "elevation")
    )]
    Roughness,
    #[schemars(
        title = "Neighbourhood statistics",
        description = "The mean, median, lowest or highest value of the square around each cell.",
        extend("x-input" = "raster")
    )]
    Focal {
        #[serde(default = "default_statistic")]
        #[schemars(title = "Statistic")]
        op: FocalOpConfig,
        #[serde(default = "default_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 50), extend("x-unit" = "cells"))]
        radius: u32,
    },
    #[schemars(
        title = "Band math",
        description = "One band from a formula over the raster's bands, b0 for the first, such as (b1 - b0) / (b1 + b0).",
        extend("x-input" = "raster")
    )]
    Bandmath {
        #[schemars(title = "Formula", length(min = 1, max = 500))]
        expr: String,
    },
    #[schemars(
        title = "Reclassify",
        description = "A new value for each range of values. Cells in no range have no value.",
        extend("x-input" = "raster")
    )]
    Reclassify {
        #[schemars(title = "Classes", length(min = 1, max = 256))]
        classes: Vec<ClassRange>,
    },
}

fn default_azimuth() -> f64 {
    315.0
}

fn default_altitude() -> f64 {
    45.0
}

fn default_statistic() -> FocalOpConfig {
    FocalOpConfig::Mean
}

fn default_radius() -> u32 {
    1
}

impl From<PublishedOp> for OpConfig {
    fn from(op: PublishedOp) -> OpConfig {
        match op {
            PublishedOp::Slope => OpConfig::Slope,
            PublishedOp::Aspect => OpConfig::Aspect,
            PublishedOp::Hillshade { azimuth, altitude } => {
                OpConfig::Hillshade { azimuth, altitude }
            }
            PublishedOp::Tri { algorithm } => OpConfig::Ruggedness { algorithm },
            PublishedOp::Tpi => OpConfig::TopographicPosition,
            PublishedOp::Roughness => OpConfig::Roughness,
            PublishedOp::Focal { op, radius } => OpConfig::Focal { op, radius },
            // only png tiles use the range of a bandmath
            PublishedOp::Bandmath { expr } => OpConfig::Bandmath {
                expr,
                min: 0.0,
                max: 1.0,
            },
            PublishedOp::Reclassify { classes } => OpConfig::Reclassify { classes },
        }
    }
}

pub fn published_ops() -> Vec<Value> {
    let generator = SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator();
    let mut schema = generator.into_root_schema_for::<PublishedOp>().to_value();
    let Value::Array(variants) = schema["oneOf"].take() else {
        unreachable!("schemars writes a tagged enum as oneOf")
    };
    variants
        .into_iter()
        // an op without x-input stays private
        .filter(|variant| variant["x-input"].is_string())
        .map(|mut variant| {
            let mut settings: Map<String, Value> =
                serde_json::from_value(variant["properties"].take())
                    .expect("schemars writes properties as an object");
            let kind = settings
                .remove("kind")
                .expect("every variant has the kind tag")["const"]
                .take();
            let required: Vec<&Value> = variant["required"]
                .as_array()
                .expect("every variant requires its kind")
                .iter()
                .filter(|name| *name != "kind")
                .collect();
            json!({
                "kind": kind,
                "title": variant["title"],
                "description": variant["description"],
                "x-input": variant["x-input"],
                "x-metres": variant["x-metres"] == true,
                "properties": settings,
                "required": required,
            })
        })
        .collect()
}

pub fn works_on_single_cells(op: &Value) -> bool {
    matches!(op["kind"].as_str(), Some("bandmath" | "reclassify"))
}

fn check_limits(name: &str, value: &Value, limits: &Value) -> Result<(), String> {
    let (size, lowest, highest, unit) = match value {
        Value::Number(number) => (number.as_f64(), "minimum", "maximum", ""),
        Value::String(text) => (
            Some(text.chars().count() as f64),
            "minLength",
            "maxLength",
            " characters",
        ),
        Value::Array(entries) => {
            for entry in entries {
                check_limits(name, entry, &limits["items"])?;
            }
            (
                Some(entries.len() as f64),
                "minItems",
                "maxItems",
                " entries",
            )
        }
        Value::Object(fields) => {
            for (field, value) in fields {
                check_limits(field, value, &limits["properties"][field])?;
            }
            return Ok(());
        }
        Value::Null | Value::Bool(_) => return Ok(()),
    };
    let Some(size) = size else {
        return Err(format!("{name} is not a number this server can read"));
    };
    if let Some(lowest) = limits[lowest].as_f64()
        && size < lowest
    {
        return Err(format!("{name} is {size}{unit}, the least is {lowest}"));
    }
    if let Some(highest) = limits[highest].as_f64()
        && size > highest
    {
        return Err(format!("{name} is {size}{unit}, the most is {highest}"));
    }
    Ok(())
}

struct ReadOp {
    op: PublishedOp,
    reads_elevation: bool,
    measures_ground: bool,
}

fn read_op(settings: &Value) -> Result<ReadOp, String> {
    let kind = settings["kind"]
        .as_str()
        .ok_or("the op has no kind, such as {\"kind\": \"slope\"}")?;
    let published = published_ops();
    let entry = published
        .iter()
        .find(|entry| entry["kind"] == kind)
        .ok_or_else(|| {
            let kinds: Vec<&str> = published
                .iter()
                .filter_map(|e| e["kind"].as_str())
                .collect();
            format!("no op is named {kind}, the ops are {}", kinds.join(", "))
        })?;
    // serde accepts unknown fields on the unit variants of a tagged enum
    let unknown = settings.as_object().and_then(|fields| {
        fields
            .keys()
            .find(|name| *name != "kind" && entry["properties"].get(name.as_str()).is_none())
    });
    if let Some(unknown) = unknown {
        return Err(format!("{kind} has no setting {unknown}"));
    }
    check_limits(kind, settings, entry).map_err(|reason| format!("{kind}: {reason}"))?;
    let op: PublishedOp =
        serde_json::from_value(settings.clone()).map_err(|error| format!("{kind}: {error}"))?;
    if let PublishedOp::Reclassify { classes } = &op
        && let Some(empty) = classes.iter().find(|class| class.min >= class.max)
    {
        return Err(format!(
            "reclassify: no value is in the class from {} to {}",
            empty.min, empty.max
        ));
    }
    Ok(ReadOp {
        op,
        reads_elevation: entry["x-input"] == "elevation",
        measures_ground: entry["x-metres"] == true,
    })
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RasterOpRequest {
    pub op: Value,
    // west, south, east and north in degrees
    pub region: Option<[f64; 4]>,
    pub cell_size_metres: Option<f64>,
    pub metres_per_height_unit: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RasterOpRefusal {
    Invalid(String),
    TooLarge {
        reason: String,
        finest_cell_size_metres: Option<f64>,
    },
}

impl From<String> for RasterOpRefusal {
    fn from(reason: String) -> RasterOpRefusal {
        RasterOpRefusal::Invalid(reason)
    }
}

impl std::fmt::Display for RasterOpRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            RasterOpRefusal::Invalid(reason) | RasterOpRefusal::TooLarge { reason, .. } => {
                formatter.write_str(reason)
            }
        }
    }
}

struct WorkGrid {
    crs: Crs,
    grid: ExportGrid,
    is_the_rasters: bool,
    raster_cell_size: f64,
}

// a transverse mercator stretches distances by 3.5 % 15 degrees from its middle
const WIDEST_UTM_AREA_DEGREES: f64 = 30.0;

fn utm_crs(area_in_degrees: &Bbox) -> Result<Crs, String> {
    let Bbox {
        min_x: west,
        min_y: south,
        max_x: east,
        max_y: north,
    } = *area_in_degrees;
    if south < -80.0 || north > 84.0 {
        return Err(format!(
            "the area reaches from {south:.2} to {north:.2} degrees of latitude, and the UTM zones an op measures metres in reach from -80 to 84"
        ));
    }
    if east - west > WIDEST_UTM_AREA_DEGREES {
        return Err(format!(
            "the area is {:.0} degrees of longitude wide, and metres are measured over at most {WIDEST_UTM_AREA_DEGREES}: choose a region",
            east - west
        ));
    }
    let zone = (((west + east) / 2.0 + 180.0) / 6.0).floor() as u32 + 1;
    let first_code = if south + north >= 0.0 { 32600 } else { 32700 };
    Crs::from_epsg(first_code + zone.clamp(1, 60)).map_err(|e| e.to_string())
}

fn measures_metres(crs: &Crs) -> Result<bool, String> {
    let is_projected = !crs.is_geographic().map_err(|e| e.to_string())?;
    let unit = crs.metres_per_unit().map_err(|e| e.to_string())?;
    Ok(is_projected && unit == 1.0 && *crs != Crs::web_mercator())
}

// a side that is a whole number of cells can come out a hair above it
const PART_OF_A_CELL: f64 = 1e-6;

fn grid_over(area: &Bbox, cell_size: f64) -> ExportGrid {
    let cells = |length: f64| (length / cell_size - PART_OF_A_CELL).ceil().max(1.0) as usize;
    ExportGrid {
        origin_x: area.min_x,
        origin_y: area.max_y,
        pixel_size: cell_size,
        cols: cells(area.width()),
        rows: cells(area.height()),
    }
}

fn own_cells_over(area: &Bbox, own: &GridSpec) -> ExportGrid {
    let cell_size = own.base_resolution;
    let whole_cells = |distance: f64| (distance / cell_size + PART_OF_A_CELL).floor() * cell_size;
    let snapped = Bbox {
        min_x: own.origin_x + whole_cells(area.min_x - own.origin_x),
        max_y: own.origin_y - whole_cells(own.origin_y - area.max_y),
        ..*area
    };
    grid_over(&snapped, cell_size)
}

struct OpenedRaster {
    source: Arc<dyn Source>,
    crs: Crs,
    extent: Bbox,
    bands: u16,
}

impl OpenedRaster {
    fn new(source: Arc<dyn Source>) -> Result<OpenedRaster, String> {
        let caps = source.constraint().output_set(&CapsSet::any()).fixate();
        let (Some(Caps::Raster(caps)), Some(extent)) = (caps, source.extent()) else {
            return Err("the input is not a raster with an extent".into());
        };
        Ok(OpenedRaster {
            source,
            crs: caps.crs,
            extent,
            bands: caps.bands,
        })
    }

    fn work_grid(&self, request: &RasterOpRequest, needs_metres: bool) -> Result<WorkGrid, String> {
        let region = request
            .region
            .map(|[west, south, east, north]| Bbox::new(west, south, east, north));
        let project = |from: &Crs, to: &Crs, bbox: &Bbox| {
            projected_envelope(from, to, bbox).map_err(|e| e.to_string())
        };
        let outside = || "the region does not touch the raster".to_string();
        let degrees = Crs::wgs84();
        if !needs_metres || measures_metres(&self.crs)? {
            let area = match &region {
                Some(region) => project(&degrees, &self.crs, region)?
                    .intersection(&self.extent)
                    .ok_or_else(outside)?,
                None => self.extent,
            };
            let own = self.source.grid();
            let chosen = request
                .cell_size_metres
                .filter(|cell_size| *cell_size != own.base_resolution);
            return Ok(WorkGrid {
                crs: self.crs.clone(),
                grid: match chosen {
                    Some(cell_size) => grid_over(&area, cell_size),
                    None => own_cells_over(&area, &own),
                },
                is_the_rasters: chosen.is_none(),
                raster_cell_size: own.base_resolution,
            });
        }
        let in_degrees = project(&self.crs, &degrees, &self.extent)?;
        let in_degrees = match &region {
            Some(region) => region.intersection(&in_degrees).ok_or_else(outside)?,
            None => in_degrees,
        };
        let utm = utm_crs(&in_degrees)?;
        let mut graph = Graph::new();
        let node = graph.add_shared_source(Arc::clone(&self.source));
        let node = graph.add_transform(node, Box::new(Reproject::new(utm.clone())));
        let warped = Engine::new(graph, 0).map_err(|e| e.to_string())?;
        let whole = warped
            .extent(node)
            .expect("a reprojected raster has an extent");
        let area = match &region {
            Some(_) => project(&degrees, &utm, &in_degrees)?
                .intersection(&whole)
                .ok_or_else(outside)?,
            None => whole,
        };
        let raster_cell_size = warped.grid(node).base_resolution;
        let cell_size = request.cell_size_metres.unwrap_or(raster_cell_size);
        Ok(WorkGrid {
            crs: utm,
            grid: grid_over(&area, cell_size),
            is_the_rasters: false,
            raster_cell_size,
        })
    }
}

const FINEST_CELL_SIZE_METRES: f64 = 0.001;

fn check_request(request: &RasterOpRequest) -> Result<(), String> {
    if let Some([west, south, east, north]) = request.region {
        let is_region = -180.0 <= west
            && west < east
            && east <= 180.0
            && -90.0 <= south
            && south < north
            && north <= 90.0;
        if !is_region {
            return Err(format!(
                "region [{west}, {south}, {east}, {north}] is not west, south, east and north in degrees"
            ));
        }
    }
    for (name, value) in [
        ("cell_size", request.cell_size_metres),
        ("metres_per_height_unit", request.metres_per_height_unit),
    ] {
        if let Some(value) = value
            && !(value.is_finite() && value > 0.0)
        {
            return Err(format!("{name} is {value}, and it has to be above 0"));
        }
    }
    if let Some(cell_size) = request.cell_size_metres
        && cell_size < FINEST_CELL_SIZE_METRES
    {
        return Err(format!(
            "cell_size is {cell_size}, the least is {FINEST_CELL_SIZE_METRES}"
        ));
    }
    Ok(())
}

fn bands_of_formula(expression: &str, raster_bands: u16) -> Result<u16, String> {
    let formula = BandMath::new(expression).map_err(|e| e.to_string())?;
    u16::try_from(formula.bands_read())
        .ok()
        .filter(|bands| *bands <= raster_bands)
        .ok_or_else(|| {
            format!(
                "the formula reads b{}, and the last band of the raster is b{}",
                formula.bands_read() - 1,
                raster_bands - 1
            )
        })
}

const FEWEST_CELLS: usize = 3;
const CACHE_BYTES: usize = 64 << 20;
const MEBIBYTE: f64 = 1048576.0;
const CHUNK_PX: f64 = 256.0;

#[derive(Clone, Copy)]
enum Regridding {
    None,
    SameCrs,
    OtherCrs,
}

impl Regridding {
    fn onto(crs: &Crs, raster: &OpenedRaster) -> Regridding {
        match *crs == raster.crs {
            true => Regridding::SameCrs,
            false => Regridding::OtherCrs,
        }
    }

    fn nanoseconds(self) -> f64 {
        match self {
            Regridding::None => 0.0,
            Regridding::SameCrs => 200.0,
            Regridding::OtherCrs => 1300.0,
        }
    }
}

struct NanosecondsPerCell {
    compute: f64,
    encode: f64,
}

fn nanoseconds_of_op(op: &PublishedOp, chunk_px: f64) -> NanosecondsPerCell {
    // terrain and photos of 5000 to 16000 cells a side took a third to nine tenths of these on 5 cores of an ARM server
    let (compute, encode) = match op {
        PublishedOp::Slope => (120.0, 260.0),
        PublishedOp::Aspect => (120.0, 220.0),
        PublishedOp::Hillshade { .. } => (35.0, 50.0),
        PublishedOp::Tri { .. } => (35.0, 150.0),
        PublishedOp::Tpi => (35.0, 120.0),
        PublishedOp::Roughness => (35.0, 130.0),
        PublishedOp::Focal { op, radius } => {
            let radius = f64::from(*radius);
            let window_side = 2.0 * radius + 1.0;
            let of_window = match op {
                FocalOpConfig::Median => 60.0 + 5.0 * window_side,
                FocalOpConfig::Mean | FocalOpConfig::Min | FocalOpConfig::Max => 10.0 + window_side,
            };
            // focal computes the cells around each chunk too and crops them
            let cells_per_cell_kept = ((chunk_px + 2.0 * radius) / chunk_px).powi(2);
            (40.0 + of_window * cells_per_cell_kept, 210.0)
        }
        PublishedOp::Bandmath { expr } => (30.0 + 3.0 * expr.len() as f64, 170.0),
        PublishedOp::Reclassify { classes } => (15.0 + 0.5 * classes.len() as f64, 25.0),
    };
    NanosecondsPerCell { compute, encode }
}

#[derive(Clone, Copy)]
enum FileLayout {
    AsStored,
    // blocks of 512 cells a side and an overview at every power of two
    Converted,
}

#[derive(Clone, Copy)]
struct RunCost<'a> {
    source: &'a dyn Source,
    layout: FileLayout,
    op: &'a PublishedOp,
    regridding: Regridding,
    chunk_px: u32,
    reads_neighbours: bool,
    // in the crs of the result
    raster_cell_size: f64,
    raster_bands: u16,
    bands_computed: u16,
    result_bands: u16,
}

fn processors() -> f64 {
    std::thread::available_parallelism().map_or(1, |count| count.get()) as f64
}

// the overview read for a pixel has at least half its size
fn overview_cells_per_pixel(cells_per_pixel: f64) -> f64 {
    match cells_per_pixel < 1.0 {
        true => cells_per_pixel,
        false => cells_per_pixel / cells_per_pixel.log2().floor().exp2(),
    }
}

impl RunCost<'_> {
    fn cells_held_by_read(&self, resolution: f64) -> CellsHeldByRead {
        match self.layout {
            FileLayout::AsStored => self.source.cells_held_by_read(resolution, CHUNK_PX),
            FileLayout::Converted => {
                let cells =
                    overview_cells_per_pixel(resolution / self.source.grid().base_resolution);
                CellsHeldByRead {
                    window: (CHUNK_PX * cells).powi(2),
                    decoded_block: (COG_TILE_PX * COG_TILE_PX) as f64,
                }
            }
        }
    }

    fn cells_decoded_by_read(&self, resolution: f64, columns_px: f64, rows_px: f64) -> f64 {
        match self.layout {
            FileLayout::AsStored => self
                .source
                .cells_decoded_by_read(resolution, columns_px, rows_px),
            FileLayout::Converted => {
                let cells =
                    overview_cells_per_pixel(resolution / self.source.grid().base_resolution);
                let block = COG_TILE_PX as f64;
                let decoded = |pixels: f64| (pixels * cells / block).ceil() * block;
                decoded(columns_px) * decoded(rows_px)
            }
        }
    }

    fn bytes_of_large_reads(&self, reads: f64, cells: CellsHeldByRead) -> f64 {
        // 8000 x 8000 cells without overviews took 10 bytes a cell
        const BYTES_PER_WINDOW_CELL: f64 = 12.0;
        // blocks of 2048 and 4096 cells a side took 11 bytes a cell for bandmath and 26 for focal
        let bytes_per_block_cell = match self.reads_neighbours {
            true => 28.0,
            false => 16.0,
        };
        // memory_without_large_reads was measured on files with overviews and blocks up to 512 cells a side
        let window_cells = (cells.window - CHUNK_PX * CHUNK_PX).max(0.0);
        let block_cells = (cells.decoded_block - (COG_TILE_PX * COG_TILE_PX) as f64).max(0.0);
        reads * (window_cells * BYTES_PER_WINDOW_CELL + block_cells * bytes_per_block_cell)
    }

    fn bytes_of_the_largest_reads(&self, grid: &ExportGrid) -> f64 {
        let raster_resolution = self.source.grid().base_resolution;
        (0..=overview_levels(grid.cols, grid.rows))
            .map(|level| {
                let level = grid.level(level as usize);
                let resolution = level.pixel_size / self.raster_cell_size * raster_resolution;
                let chunks_across = (level.cols as f64 / CHUNK_PX).ceil();
                let chunks_down = (level.rows as f64 / CHUNK_PX).ceil();
                self.bytes_of_large_reads(
                    (chunks_across * chunks_down).min(processors()),
                    self.cells_held_by_read(resolution),
                )
            })
            .fold(0.0, f64::max)
    }

    fn memory_bytes(&self, grid: &ExportGrid) -> u64 {
        let large_reads = self.bytes_of_the_largest_reads(grid) * f64::from(self.raster_bands);
        self.memory_without_large_reads(grid)
            .saturating_add(large_reads as u64)
    }

    fn memory_without_large_reads(&self, grid: &ExportGrid) -> u64 {
        // peaks of 1 band on 2000 to 16000 columns with 4 to 16 processors were 60 to 95 % of the sum
        const BYTES_WITHOUT_BANDS: f64 = 112.0 * MEBIBYTE;
        const BYTES_PER_BAND: f64 = 30.0 * MEBIBYTE;
        let bytes_per_column = (11.0 + processors()) * 1024.0;
        // 12 to 40 bands took up to 95 MiB a band where 1 band took 50, the chunk cache hides a part of the first
        const COST_OF_ANOTHER_BAND: f64 = 2.0;
        // bandmath over 12 to 40 bands with 5 processors took up to 23 MiB for each band it did not compute
        let bytes_per_band_only_read = 5.0 * MEBIBYTE * processors();
        let computed = f64::from(self.bands_computed);
        let bytes_per_band_computed = BYTES_PER_BAND + bytes_per_column * grid.cols as f64;
        (BYTES_WITHOUT_BANDS
            + bytes_per_band_computed * (1.0 + (computed - 1.0) * COST_OF_ANOTHER_BAND)
            + bytes_per_band_only_read * (f64::from(self.raster_bands) - computed)) as u64
    }

    fn seconds(&self, grid: &ExportGrid) -> f64 {
        // float32 cells of deflate blocks took 10 in blocks up to 512 cells a side and 40 in blocks of 4096
        const NANOSECONDS_PER_DECODED_CELL: f64 = 48.0;
        let chunk_px = f64::from(self.chunk_px);
        let of_op = nanoseconds_of_op(self.op, chunk_px);
        let raster_resolution = self.source.grid().base_resolution;
        let rows_per_read = chunk_px.min(COG_TILE_PX as f64);
        // the chunk cache is too small for chunks of large blocks, and the rows around a strip decode them again
        let decodes_per_read = match self.reads_neighbours && chunk_px > COG_TILE_PX as f64 {
            true => 2.0,
            false => 1.0,
        };
        (0..=overview_levels(grid.cols, grid.rows))
            .map(|level| {
                let level = grid.level(level as usize);
                let resolution = level.pixel_size / self.raster_cell_size * raster_resolution;
                let chunks_across = (level.cols as f64 / chunk_px).ceil();
                let reads = chunks_across * (level.rows as f64 / rows_per_read).ceil();
                let decoded_cells = self.cells_decoded_by_read(resolution, chunk_px, rows_per_read)
                    * reads
                    * decodes_per_read
                    * f64::from(self.raster_bands);
                let cells = level.cols as f64 * level.rows as f64;
                let result_cells = cells * f64::from(self.result_bands);
                let pulled = decoded_cells * NANOSECONDS_PER_DECODED_CELL
                    + cells * f64::from(self.raster_bands) * self.regridding.nanoseconds()
                    + result_cells * of_op.compute;
                // write_geotiff pulls one strip of blocks at a time
                let chunks_per_strip = chunks_across * COG_TILE_PX as f64 / rows_per_read;
                pulled / chunks_per_strip.min(processors())
                    + result_cells * of_op.encode / processors()
            })
            .sum::<f64>()
            * 1e-9
    }
}

#[derive(Debug, Clone, Copy)]
pub struct RasterOpLimits {
    pub memory_bytes: u64,
    pub time: Duration,
}

impl RasterOpLimits {
    pub const NONE: RasterOpLimits = RasterOpLimits {
        memory_bytes: u64::MAX,
        time: Duration::MAX,
    };

    fn fit_size(&self, cost: &RunCost<'_>, grid: &ExportGrid) -> bool {
        stored_values(grid, cost.result_bands) <= MAX_EXPORT_VALUES
            && cost.memory_bytes(grid) <= self.memory_bytes
    }

    fn fit(&self, cost: &RunCost<'_>, grid: &ExportGrid) -> bool {
        self.fit_size(cost, grid) && cost.seconds(grid) <= self.time.as_secs_f64()
    }
}

pub struct RasterOpRun {
    engine: Engine,
    node: NodeId,
    crs: Crs,
    grid: ExportGrid,
    memory_bytes: u64,
}

impl RasterOpRun {
    pub fn open(
        source: Arc<dyn Source>,
        request: &RasterOpRequest,
        limits: RasterOpLimits,
    ) -> Result<RasterOpRun, RasterOpRefusal> {
        check_request(request)?;
        let op = read_op(&request.op)?;
        let raster = OpenedRaster::new(source)?;
        if op.reads_elevation && raster.bands != 1 {
            return Err(RasterOpRefusal::Invalid(format!(
                "the op reads elevations from a raster with one band, and this one has {}",
                raster.bands
            )));
        }
        let needs_metres = op.measures_ground || request.cell_size_metres.is_some();
        let work = raster.work_grid(request, needs_metres)?;

        if request.cell_size_metres.is_some() && work.grid.cols.min(work.grid.rows) < FEWEST_CELLS {
            return Err(RasterOpRefusal::Invalid(format!(
                "cell_size leaves {} x {} cells, the least is {FEWEST_CELLS} a side",
                work.grid.cols, work.grid.rows
            )));
        }
        let bands_computed = match &op.op {
            PublishedOp::Bandmath { expr } => bands_of_formula(expr, raster.bands)?,
            _ => raster.bands,
        };

        let mut ops = vec![op.op.clone().into()];
        if let Some(metres) = request.metres_per_height_unit
            && op.reads_elevation
        {
            let op = UnaryOpConfig::Multiply(metres);
            ops.insert(0, OpConfig::Unary { op });
        }
        let mut graph = Graph::new();
        let node = graph.add_shared_source(Arc::clone(&raster.source));
        let node = match work.is_the_rasters {
            true => node,
            false => {
                let Bbox {
                    min_x,
                    min_y,
                    max_x,
                    max_y,
                } = work.grid.bbox();
                let work_area = WorkAreaConfig {
                    crs: CrsConfig(work.crs.clone()),
                    region: [min_x, min_y, max_x, max_y],
                    resolution: work.grid.pixel_size,
                };
                add_work_area(&mut graph, node, &work_area)
            }
        };
        let files = ChainFiles {
            layer_file: &[],
            trained_dir: None,
        };
        let (node, crs) = add_ops(&mut graph, node, work.crs, OpChain::Published(&ops), files)?;
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        let Caps::Raster(caps) = engine.caps(node) else {
            unreachable!("the published ops end in a raster")
        };
        let cost = RunCost {
            source: raster.source.as_ref(),
            layout: FileLayout::AsStored,
            op: &op.op,
            regridding: match work.is_the_rasters {
                true => Regridding::None,
                false => Regridding::onto(&crs, &raster),
            },
            chunk_px: caps.chunk_px,
            reads_neighbours: !works_on_single_cells(&request.op),
            raster_cell_size: work.raster_cell_size,
            raster_bands: raster.bands,
            bands_computed,
            result_bands: caps.bands,
        };
        if !limits.fit(&cost, &work.grid) {
            // utm covers neither the poles nor a wide raster, which then have no cell size in metres
            let finest = raster
                .work_grid(request, true)
                .ok()
                .and_then(|in_metres| finest_cell_size(&in_metres, &raster, &cost, limits));
            return Err(too_large(&work.grid, finest, cost, limits));
        }
        Ok(RasterOpRun {
            memory_bytes: cost.memory_bytes(&work.grid),
            engine,
            node,
            crs,
            grid: work.grid,
        })
    }

    pub fn crs(&self) -> &Crs {
        &self.crs
    }

    pub fn grid(&self) -> &ExportGrid {
        &self.grid
    }

    pub fn memory_bytes(&self) -> u64 {
        self.memory_bytes
    }

    pub async fn write(self, output: File) -> Result<(), String> {
        write_geotiff(
            Arc::new(self.engine),
            self.node,
            self.grid,
            None,
            TiffOptions::DEFLATE_COG,
            output,
        )
        .await
        .map(|_| ())
        .map_err(|e| e.to_string())
    }
}

fn three_digits_up(value: f64) -> f64 {
    let step = 10f64.powi(value.log10().floor() as i32 - 2);
    let digits = (value / step - PART_OF_A_CELL).ceil();
    // digits * step can end in 0000000002
    format!("{:.2e}", digits * step)
        .parse()
        .expect("a formatted number parses")
}

fn finest_cell_size(
    in_metres: &WorkGrid,
    raster: &OpenedRaster,
    cost: &RunCost<'_>,
    limits: RasterOpLimits,
) -> Option<f64> {
    const MOST_STEPS: usize = 400;
    let cost = RunCost {
        regridding: Regridding::onto(&in_metres.crs, raster),
        raster_cell_size: in_metres.raster_cell_size,
        ..*cost
    };
    let area = in_metres.grid.bbox();
    let finest_for_the_values = (area.width() * area.height() / MAX_EXPORT_VALUES).sqrt();
    let first = in_metres.grid.pixel_size.max(finest_for_the_values);
    std::iter::successors(Some(first), |size| Some(size * 1.03))
        .take(MOST_STEPS)
        .map(three_digits_up)
        .map(|cell_size| (cell_size, grid_over(&area, cell_size)))
        .take_while(|(_, grid)| grid.cols.min(grid.rows) >= FEWEST_CELLS)
        .find(|(_, grid)| limits.fit(&cost, grid))
        .map(|(cell_size, _)| cell_size)
}

fn largest_radius(grid: &ExportGrid, cost: &RunCost<'_>, limits: RasterOpLimits) -> Option<u32> {
    let PublishedOp::Focal { op, radius } = *cost.op else {
        return None;
    };
    (1..radius).rev().find(|&radius| {
        let op = &PublishedOp::Focal { op, radius };
        limits.fit(&RunCost { op, ..*cost }, grid)
    })
}

fn seconds_or_minutes(seconds: f64) -> String {
    let (count, unit) = match seconds.ceil() {
        seconds if seconds == 60.0 || seconds >= 120.0 => ((seconds / 60.0).ceil(), "minute"),
        seconds => (seconds, "second"),
    };
    let plural = if count == 1.0 { "" } else { "s" };
    format!("{count} {unit}{plural}")
}

const CONVERSION: &str = "gdal_translate -of COG -co COMPRESS=DEFLATE";

fn too_large(
    grid: &ExportGrid,
    finest: Option<f64>,
    cost: RunCost<'_>,
    limits: RasterOpLimits,
) -> RasterOpRefusal {
    let (cols, rows) = (grid.cols, grid.rows);
    let mebibytes = |bytes: u64| bytes.div_ceil(1 << 20);
    let only_takes_too_long = limits.fit_size(&cost, grid);
    let mut sentences = vec![match only_takes_too_long {
        true => format!(
            "{cols} x {rows} cells take about {}, and an op here may take {}.",
            seconds_or_minutes(cost.seconds(grid)),
            seconds_or_minutes(limits.time.as_secs_f64()),
        ),
        false => format!(
            "{cols} x {rows} cells need {} MiB of memory, and an op here gets {} MiB and writes at most {MAX_EXPORT_VALUES} values.",
            mebibytes(cost.memory_bytes(grid)),
            mebibytes(limits.memory_bytes),
        ),
    }];
    if let Some(radius) = largest_radius(grid, &cost, limits) {
        sentences.push(format!("The largest radius that fits is {radius}."));
    }
    if let Some(cell_size) = finest {
        sentences.push(format!("The finest cell size that fits is {cell_size} m."));
    }
    let one_tile = ExportGrid {
        cols: cols.min(COG_TILE_PX),
        rows: rows.min(COG_TILE_PX),
        ..*grid
    };
    let part_fits = limits.fit(&cost, &one_tile);
    if part_fits {
        sentences.push("A smaller region can fit too.".to_string());
    }
    let converted = RunCost {
        layout: FileLayout::Converted,
        // cogs are pulled in chunks of the side of their blocks
        chunk_px: COG_TILE_PX as u32,
        ..cost
    };
    if limits.fit(&converted, grid) {
        sentences.push(format!(
            "Without a change of size it fits after {CONVERSION} on its file, which writes blocks of {COG_TILE_PX} cells and overviews: upload the result."
        ));
    } else if finest.is_none() && !part_fits && limits.fit(&converted, &one_tile) {
        sentences.push(format!(
            "The blocks of its file are too large or it has no overviews: convert it with {CONVERSION} and upload the result."
        ));
    } else if finest.is_none() && !part_fits && cost.raster_bands > 1 {
        sentences.push(format!(
            "Its {} bands do not fit at any cell size: upload the bands you need as a raster of their own.",
            cost.raster_bands
        ));
    }
    RasterOpRefusal::TooLarge {
        reason: sentences.join(" "),
        finest_cell_size_metres: finest,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_time_is_in_seconds_or_whole_minutes() {
        for (seconds, text) in [
            (0.2, "1 second"),
            (45.0, "45 seconds"),
            (60.0, "1 minute"),
            (60.1, "61 seconds"),
            (120.1, "3 minutes"),
            (900.0, "15 minutes"),
        ] {
            assert_eq!(seconds_or_minutes(seconds), text);
        }
    }
}
