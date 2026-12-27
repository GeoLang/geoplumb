use std::fs::File;
use std::sync::Arc;

use geoplumb::elements::{Reproject, RuggednessAlgorithm, projected_envelope};
use geoplumb::export::{COG_TILE_PX, ExportGrid, TiffOptions, write_geotiff};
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
#[derive(Debug, Deserialize, JsonSchema)]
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
    config: OpConfig,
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
    Ok(ReadOp {
        config: op.into(),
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
        let cell_size = request
            .cell_size_metres
            .unwrap_or(warped.grid(node).base_resolution);
        Ok(WorkGrid {
            crs: utm,
            grid: grid_over(&area, cell_size),
            is_the_rasters: false,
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

const CACHE_BYTES: usize = 64 << 20;

// slope, focal and hillshade on 2000 to 16000 columns with 4 and 16 processors peaked at 60 to 95 % of this
fn bytes_needed(grid: &ExportGrid, bands: u16) -> u64 {
    const PROGRAM_BYTES: usize = 48 << 20;
    const BYTES_PER_TILE_CELL: f64 = 24.0;
    const BYTES_PER_STRIP_CELL: f64 = 40.0;
    let processors = std::thread::available_parallelism().map_or(1, |count| count.get()) as f64;
    let tile_side = COG_TILE_PX as f64;
    let tile_cells = tile_side * tile_side * processors;
    // the columns of a file with a huge extent overflow a u64 product
    let strip_cells = tile_side * grid.cols as f64;
    let bytes_per_band = tile_cells * BYTES_PER_TILE_CELL + strip_cells * BYTES_PER_STRIP_CELL;
    ((CACHE_BYTES + PROGRAM_BYTES) as f64 + bytes_per_band * f64::from(bands)) as u64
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
        most_memory_bytes: u64,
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

        let mut ops = vec![op.config];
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
        let bands = raster.bands.max(caps.bands);
        let fits = |grid: &ExportGrid| {
            stored_values(grid, bands) <= MAX_EXPORT_VALUES
                && bytes_needed(grid, bands) <= most_memory_bytes
        };
        if !fits(&work.grid) {
            let in_metres = raster.work_grid(request, true)?.grid;
            return Err(too_large(
                &work.grid,
                bands,
                most_memory_bytes,
                &in_metres,
                fits,
            ));
        }
        Ok(RasterOpRun {
            memory_bytes: bytes_needed(&work.grid, bands),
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

fn too_large(
    grid: &ExportGrid,
    bands: u16,
    most_memory_bytes: u64,
    in_metres: &ExportGrid,
    fits: impl Fn(&ExportGrid) -> bool,
) -> RasterOpRefusal {
    const MOST_STEPS: usize = 400;
    let area = in_metres.bbox();
    let finest_for_the_values = (area.width() * area.height() / MAX_EXPORT_VALUES).sqrt();
    let first = in_metres.pixel_size.max(finest_for_the_values);
    let finest = std::iter::successors(Some(first), |size| Some(size * 1.03))
        .take(MOST_STEPS)
        .map(three_digits_up)
        .find(|cell_size| fits(&grid_over(&area, *cell_size)));
    let mebibytes = |bytes: u64| bytes.div_ceil(1 << 20);
    let advice = match finest {
        Some(cell_size) => format!("The finest cell size that fits is {cell_size} m."),
        None => "No cell size fits.".to_string(),
    };
    RasterOpRefusal::TooLarge {
        reason: format!(
            "{} x {} cells need {} MiB of memory, and an op here gets {} MiB and writes at most {MAX_EXPORT_VALUES} values. {advice} Or choose a smaller region.",
            grid.cols,
            grid.rows,
            mebibytes(bytes_needed(grid, bands)),
            mebibytes(most_memory_bytes),
        ),
        finest_cell_size_metres: finest,
    }
}
