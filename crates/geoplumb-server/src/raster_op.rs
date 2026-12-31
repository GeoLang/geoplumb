mod base_cells;
#[cfg(feature = "onnx")]
mod buildings;
mod class_shapes;
mod class_statistics;
mod contour_plan;
pub(crate) mod cost;
mod cut_to_area;
mod examples_cost;
mod features;
mod from_examples;
mod graph_ops;
mod groundwater;
mod height_accuracy;
mod joins;
mod land_cover;
mod other_rasters;
mod patches;
mod published;
mod report;
pub(crate) mod shapes;
mod sheets;
mod smoothing;
mod suitability;
pub(crate) mod summary;
mod water_map;

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use geoplumb::caps::{BandDtypes, BandKinds, Constraint, ValueKind};
use geoplumb::element::CellsHeldByRead;
use geoplumb::elements::{
    BandMath, BandTrend, GridResampling, MOST_PATCH_POINTS, PatchSettings, Reproject,
    projected_envelope, write_rfc7946_layer,
};
use geoplumb::export::{COG_TILE_PX, ExportGrid, TiffOptions, write_geotiff};
use geoplumb::resample::Resampling;
use geoplumb::window::{GridSpec, WindowReq};
use geoplumb::{Bbox, Caps, CapsSet, Chunk, Crs, Engine, Graph, NodeId, Source, VectorFeature};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use terrano_core::SampleFormat;

use crate::config::{
    ConnectednessConfig, CrsConfig, OpConfig, UnaryOpConfig, WorkAreaConfig, default_max_samples,
};
use crate::export::{MAX_EXPORT_VALUES, refuse_vertical_part, stored_values};
use crate::kmeans::{KMeansTraining, train_kmeans_classifier};
use crate::pca::train_pca;
use crate::topographic_correction::{TopographicTraining, train_topographic_correction};
use crate::training::TrainingChain;
use crate::{ChainFiles, OpChain, add_ops, add_work_area, region_bbox};
use base_cells::without_overviews_at;
#[cfg(feature = "onnx")]
pub use buildings::{BuildingsPlan, BuildingsRun, find_buildings_op};
pub use class_shapes::ClassName;
pub use class_statistics::StatisticsOfClass;
use class_statistics::{ClassStatistic, painted, statistics_by_class};
use contour_plan::ContourPlan;
use cost::{FileLayout, Regridding, RunCost};
use features::{check_features, features_of, in_lonlat};
pub use from_examples::{CheckedClass, TrainedClass, TrainingReport};
use from_examples::{ExamplesOp, ExamplesRun, FoundFeatures, MappedClasses};
use graph_ops::{GraphOp, GraphOpInputs};
pub(crate) use groundwater::{GroundwaterConfig, PollutionConfig};
pub use other_rasters::{KnownClasses, NeededRaster, OpRasters, OtherSource, other_rasters_of_op};
use other_rasters::{OtherRasters, PreparedOthers};
use patches::reported_patches;
use published::{ChainOp, OpAfterReading, PublishedOp, ReadOp, TrainedOp, read_op};
pub use published::{published_ops, value_kind_of_input, works_on_single_cells};
pub use report::ReportValue;
pub use shapes::Outline;
use suitability::{GivenRasters, SuitabilityMap};
pub use summary::{BandValues, ClassArea, FirstBandDrawnAs, RasterOpSummary, ShownBands};
use water_map::{ThresholdOp, ThresholdRun};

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
    source: Arc<dyn Source>,
    crs: Crs,
    grid: ExportGrid,
    is_the_rasters: bool,
    raster_cell_size: f64,
    // that of the value kind when none is chosen
    resampling: Option<Resampling>,
}

impl WorkGrid {
    fn source_at(&self, cell_size: f64) -> Arc<dyn Source> {
        let in_own_units = cell_size / self.raster_cell_size * self.source.grid().base_resolution;
        without_overviews_at(Arc::clone(&self.source), in_own_units)
    }

    fn work_area(&self) -> WorkAreaConfig {
        let Bbox {
            min_x,
            min_y,
            max_x,
            max_y,
        } = self.grid.bbox();
        WorkAreaConfig {
            crs: CrsConfig(self.crs.clone()),
            region: [min_x, min_y, max_x, max_y],
            resolution: self.grid.pixel_size,
        }
    }

    fn area_in_degrees(&self) -> Result<Bbox, String> {
        projected_envelope(&self.crs, &Crs::wgs84(), &self.grid.bbox()).map_err(|e| e.to_string())
    }

    fn latitude(&self) -> Result<f64, String> {
        let area = self.area_in_degrees()?;
        Ok((area.min_y + area.max_y) / 2.0)
    }
}

// a transverse mercator stretches distances by 3.5 % 15 degrees from its middle
const WIDEST_UTM_AREA_DEGREES: f64 = 30.0;

pub(crate) fn utm_crs(area_in_degrees: &Bbox) -> Result<Crs, String> {
    let Bbox {
        min_x: west,
        min_y: south,
        max_x: east,
        max_y: north,
    } = *area_in_degrees;
    if south < -80.0 || north > 84.0 {
        return Err(format!(
            "the area reaches from {south:.2} to {north:.2} degrees of latitude, and the UTM zones an op measures metres in reach from -80 to 84: choose a region"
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

pub(crate) fn grid_over(area: &Bbox, cell_size: f64) -> ExportGrid {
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

// utm has no place for the other side of the earth, so a raster of the whole earth is cut before it is reprojected
struct PartOfSource {
    source: Arc<dyn Source>,
    extent: Bbox,
    data_bounds: Bbox,
}

impl Source for PartOfSource {
    fn constraint(&self) -> Constraint {
        self.source.constraint()
    }

    fn identity(&self) -> String {
        format!(
            "PartOfSource extent={:?} data_bounds={:?} of {}",
            self.extent,
            self.data_bounds,
            self.source.identity()
        )
    }

    fn grid(&self) -> GridSpec {
        self.source.grid()
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn data_bounds(&self) -> Option<Bbox> {
        Some(self.data_bounds)
    }

    fn cells_held_by_read(&self, resolution: f64, side_px: f64) -> CellsHeldByRead {
        self.source.cells_held_by_read(resolution, side_px)
    }

    fn cells_decoded_by_read(&self, resolution: f64, columns_px: f64, rows_px: f64) -> f64 {
        self.source
            .cells_decoded_by_read(resolution, columns_px, rows_px)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        self.source.read(req)
    }
}

const OUTSIDE: &str = "the region does not touch the raster";

struct OpenedRaster {
    source: Arc<dyn Source>,
    crs: Crs,
    // of the part an op computes, all of the source at first
    extent: Bbox,
    source_extent: Bbox,
    bands: u16,
    dtypes: BandDtypes,
    value_kinds: BandKinds,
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
            source_extent: extent,
            bands: caps.bands,
            dtypes: caps.dtypes,
            value_kinds: caps.value_kinds,
        })
    }

    fn formats(&self) -> Vec<SampleFormat> {
        let bands = 0..usize::from(self.bands);
        bands.map(|band| self.dtypes.band(band).format()).collect()
    }

    fn check_for(&self, op: &ReadOp) -> Result<(), String> {
        if op.reads_one_band && self.bands != 1 {
            return Err(format!(
                "the op reads a raster with one band, and this one has {}: pick one with bandmath, such as b0",
                self.bands
            ));
        }
        if let Some(needed) = op.op.bands_needed()
            && self.bands != needed
        {
            return Err(format!(
                "the op reads {needed} bands in the order of its description, and this raster has {}: put them in order with stack_bands",
                self.bands
            ));
        }
        let opened_as = self.value_kinds.band(0);
        if opened_as != op.value_kind {
            return Err(format!(
                "the op reads {:?} values and the raster was opened as {opened_as:?}",
                op.value_kind
            ));
        }
        if let PublishedOp::Cast {
            dtype,
            nodata: None,
        } = &op.op
            && dtype.is_whole_numbers()
            && (0..usize::from(self.bands)).any(|band| self.dtypes.band(band).marks_absent_cells())
        {
            return Err(
                "cast: the raster can have cells without a value, so set nodata, the number they get"
                    .into(),
            );
        }
        let last_band = self.bands - 1;
        match &op.op {
            PublishedOp::Mask { band, .. } if *band > usize::from(last_band) => Err(format!(
                "the quality band is b{band}, and the last band of the raster is b{last_band}"
            )),
            PublishedOp::Trend { dates } => {
                let dates = BandTrend::new(dates).map_err(|e| e.to_string())?.dates();
                match dates == usize::from(self.bands) {
                    true => Ok(()),
                    false => Err(format!(
                        "a trend needs one date for each band: the raster has {} bands and there are {dates} dates",
                        self.bands
                    )),
                }
            }
            PublishedOp::Pca { components } if *components > self.bands => Err(format!(
                "{components} bands of the result need as many in the raster, which has {}",
                self.bands
            )),
            _ => Ok(()),
        }
    }

    fn work_grid(&self, request: &RasterOpRequest, needs_metres: bool) -> Result<WorkGrid, String> {
        let region = request
            .region
            .map(|[west, south, east, north]| Bbox::new(west, south, east, north));
        let project = |from: &Crs, to: &Crs, bbox: &Bbox| {
            projected_envelope(from, to, bbox).map_err(|e| e.to_string())
        };
        let outside = || OUTSIDE.to_string();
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
                source: Arc::clone(&self.source),
                crs: self.crs.clone(),
                grid: match chosen {
                    Some(cell_size) => grid_over(&area, cell_size),
                    None => own_cells_over(&area, &own),
                },
                is_the_rasters: chosen.is_none(),
                raster_cell_size: own.base_resolution,
                resampling: None,
            });
        }
        let utm = utm_crs(&self.area_in_degrees(request)?)?;
        self.grid_in(utm, request, request.cell_size_metres)
    }

    fn area_in_degrees(&self, request: &RasterOpRequest) -> Result<Bbox, String> {
        let whole = projected_envelope(&self.crs, &Crs::wgs84(), &self.extent)
            .map_err(|e| e.to_string())?;
        match request.region {
            Some([west, south, east, north]) => Bbox::new(west, south, east, north)
                .intersection(&whole)
                .ok_or_else(|| OUTSIDE.to_string()),
            None => Ok(whole),
        }
    }

    // the cell size is in the units of the crs
    fn grid_in(
        &self,
        crs: Crs,
        request: &RasterOpRequest,
        cell_size: Option<f64>,
    ) -> Result<WorkGrid, String> {
        let project = |from: &Crs, to: &Crs, bbox: &Bbox| {
            projected_envelope(from, to, bbox).map_err(|e| e.to_string())
        };
        let outside = || OUTSIDE.to_string();
        let degrees = Crs::wgs84();
        let in_degrees = self.area_in_degrees(request)?;
        let source_in_degrees = project(&self.crs, &degrees, &self.source_extent)?;
        let source: Arc<dyn Source> = match utm_crs(&source_in_degrees) {
            Ok(_) => Arc::clone(&self.source),
            Err(_) => {
                // ops read the ground around the area too
                let with_margin = in_degrees
                    .expand(1.0)
                    .intersection(&source_in_degrees)
                    .expect("the area is a part of the raster");
                let in_raster = |part: &Bbox| {
                    project(&degrees, &self.crs, part)?
                        .intersection(&self.source_extent)
                        .ok_or_else(outside)
                };
                Arc::new(PartOfSource {
                    source: Arc::clone(&self.source),
                    extent: in_raster(&in_degrees)?,
                    data_bounds: in_raster(&with_margin)?,
                })
            }
        };
        let mut graph = Graph::new();
        let node = graph.add_shared_source(Arc::clone(&source));
        let node = graph.add_transform(node, Box::new(Reproject::new(crs.clone())));
        let warped = Engine::new(graph, 0).map_err(|e| {
            format!("the raster cannot be put into {crs}, or only a region of it: {e}")
        })?;
        let whole = match self.extent == self.source_extent {
            true => warped
                .extent(node)
                .expect("a reprojected raster has an extent"),
            false => project(&self.crs, &crs, &self.extent)?,
        };
        let area = match request.region {
            Some(_) => project(&degrees, &crs, &in_degrees)?
                .intersection(&whole)
                .ok_or_else(outside)?,
            None => whole,
        };
        let raster_cell_size = warped.grid(node).base_resolution;
        let cell_size = cell_size.unwrap_or(raster_cell_size);
        Ok(WorkGrid {
            source,
            crs,
            grid: grid_over(&area, cell_size),
            is_the_rasters: false,
            raster_cell_size,
            resampling: None,
        })
    }
}

fn crs_of_raster_file(epsg: u32) -> Result<Crs, String> {
    let crs = Crs::from_epsg(epsg).map_err(|e| e.to_string())?;
    refuse_vertical_part(&crs.transform_input())?;
    match crs.geo_keys() {
        Ok(Some(_)) => Ok(crs),
        _ => Err(format!("a GeoTIFF has no place for EPSG:{epsg}")),
    }
}

const FINEST_CELL_SIZE_METRES: f64 = 0.001;

pub(crate) fn check_region([west, south, east, north]: [f64; 4]) -> Result<(), String> {
    let is_region = -180.0 <= west
        && west < east
        && east <= 180.0
        && -90.0 <= south
        && south < north
        && north <= 90.0;
    match is_region {
        true => Ok(()),
        false => Err(format!(
            "region [{west}, {south}, {east}, {north}] is not west, south, east and north in degrees"
        )),
    }
}

fn check_request(request: &RasterOpRequest) -> Result<(), String> {
    if let Some(region) = request.region {
        check_region(region)?;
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

const FEWEST_CELLS: usize = 3;
// a side, so an average or a most common class is that of 16 cells or more, and of all cells up to a cell four times as large
const CELLS_PER_RESAMPLED_PIXEL: f64 = 4.0;
const METRES_PER_DEGREE: f64 = 111_320.0;
const CACHE_BYTES: usize = 64 << 20;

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

// the raster on its work grid, with the changes an op needs before it
struct PreparedRaster {
    source: Arc<dyn Source>,
    work_area: WorkAreaConfig,
    is_the_rasters: bool,
    resampling: Option<Resampling>,
    ops: Vec<OpConfig>,
    others: PreparedOthers,
    // of each band of the raster
    formats: Vec<SampleFormat>,
    before_training: Option<GraphOp>,
    contour_plan: Option<ContourPlan>,
}

impl PreparedRaster {
    fn new(
        raster: &OpenedRaster,
        work: &WorkGrid,
        op: &ReadOp,
        metres_per_height_unit: Option<f64>,
        others: PreparedOthers,
    ) -> PreparedRaster {
        let mut ops = Vec::new();
        if let Some(metres) = metres_per_height_unit
            && op.reads_elevation
        {
            let op = UnaryOpConfig::Multiply(metres);
            ops.push(OpConfig::Unary { op });
        }
        if let Some(format) = op.op.format_read(raster.dtypes.band(0)) {
            ops.push(OpConfig::Cast {
                dtype: format.name().to_string(),
                nodata: format.is_whole_numbers().then_some(f64::from(i32::MIN)),
            });
        }
        PreparedRaster {
            source: Arc::clone(&work.source),
            work_area: work.work_area(),
            is_the_rasters: work.is_the_rasters,
            resampling: work.resampling,
            ops,
            others,
            formats: raster.formats(),
            before_training: None,
            contour_plan: None,
        }
    }

    const FILES: ChainFiles<'static> = ChainFiles {
        layer_file: &[],
        trained_dir: None,
    };

    fn add_to(&self, graph: &mut Graph, last_op: Option<OpConfig>) -> Result<NodeId, String> {
        let node = graph.add_shared_source(Arc::clone(&self.source));
        let node = match (self.is_the_rasters, self.resampling) {
            (true, _) => node,
            (false, None) => add_work_area(graph, node, &self.work_area),
            (false, Some(method)) => {
                let [min_x, _, _, max_y] = self.work_area.region;
                let resampling = GridResampling {
                    method,
                    scale_extent: region_bbox(self.work_area.region),
                };
                let onto_grid = Reproject::onto_grid(
                    self.work_area.crs.0.clone(),
                    min_x,
                    max_y,
                    self.work_area.resolution,
                    Some(resampling),
                )
                .reading_cells_per_pixel(CELLS_PER_RESAMPLED_PIXEL);
                graph.add_transform(node, Box::new(onto_grid))
            }
        };
        let ops: Vec<OpConfig> = self.ops.iter().cloned().chain(last_op).collect();
        let chain = OpChain::Published {
            ops: &ops,
            work_area: &self.work_area,
        };
        add_ops(graph, node, &self.work_area.crs.0, chain, Self::FILES)
    }

    fn graph_op_inputs(&self, graph: &mut Graph) -> Result<GraphOpInputs<'_>, String> {
        Ok(GraphOpInputs {
            first: self.add_to(graph, None)?,
            others: &self.others,
            work_area: &self.work_area,
            formats: self.formats.clone(),
            first_source: &self.source,
            is_the_rasters: self.is_the_rasters,
            contour_plan: self.contour_plan,
        })
    }

    fn add_graph_op_to(&self, graph: &mut Graph, op: &GraphOp) -> Result<NodeId, String> {
        let inputs = self.graph_op_inputs(graph)?;
        op.add_to(graph, &inputs)
    }

    fn given_to(&self, map: &SuitabilityMap) -> Result<GivenRasters, String> {
        let mut graph = Graph::new();
        let inputs = self.graph_op_inputs(&mut graph)?;
        let raster_of_band = map.raster_of_each_band(&inputs)?;
        let node = map.add_stacked_to(&mut graph, &inputs)?;
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        Ok(GivenRasters {
            engine,
            node,
            raster_of_band,
        })
    }

    fn solved(&self) -> Result<SolvedChain, String> {
        let mut graph = Graph::new();
        let node = self.add_to(&mut graph, None)?;
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        Ok(SolvedChain { engine, node })
    }

    fn add_training_image_to(&self, graph: &mut Graph) -> Result<NodeId, String> {
        match &self.before_training {
            Some(op) => self.add_graph_op_to(graph, op),
            None => self.add_to(graph, None),
        }
    }

    fn painted(
        &self,
        classes: &[StatisticsOfClass],
        statistic: ClassStatistic,
    ) -> Result<SolvedChain, String> {
        let mut graph = Graph::new();
        let image = self.add_training_image_to(&mut graph)?;
        let node = graph.add_transform(image, Box::new(painted(classes, statistic)));
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        Ok(SolvedChain { engine, node })
    }

    fn trained(&self, op: TrainedOp) -> Result<SolvedChain, String> {
        let mut graph = Graph::new();
        let image = self.add_training_image_to(&mut graph)?;
        let chain = TrainingChain::on_grid(graph, image, "raster op", Self::FILES, CACHE_BYTES)?;
        let [min_x, min_y, max_x, max_y] = self.work_area.region;
        let region = Bbox::new(min_x, min_y, max_x, max_y);
        let mut graph = Graph::new();
        let image = self.add_training_image_to(&mut graph)?;
        let node = match op {
            TrainedOp::TopographicCorrection { sun, image_bands } => {
                let training = TopographicTraining {
                    image_bands,
                    region,
                    sun,
                };
                let trained = train_topographic_correction(&chain, &training)?;
                graph.add_transform(image, Box::new(trained.element))
            }
            TrainedOp::PrincipalComponents { components } => {
                let trained = train_pca(&chain, region, components)?;
                graph.add_transform(image, Box::new(trained.element))
            }
            TrainedOp::KMeans { clusters } => {
                let training = KMeansTraining {
                    region,
                    clusters,
                    max_samples: default_max_samples(),
                    seed: 0,
                };
                let trained = train_kmeans_classifier(&chain, &training)?;
                // a classifier has no value on cells twice as large as those it was trained on, and overviews have such cells
                let every_level = trained.element.at_every_resolution();
                graph.add_transform(image, Box::new(every_level))
            }
        };
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        Ok(SolvedChain { engine, node })
    }
}

struct SolvedChain {
    engine: Engine,
    node: NodeId,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterOpResult {
    Raster { is_categorical: bool, bands: u16 },
    Features,
}

pub struct RasterOpRun {
    op: PublishedOp,
    prepared: PreparedRaster,
    chain: SolvedChain,
    // the chain ends before this op, which has not read the raster yet
    untrained: Option<OpAfterReading>,
    from_examples: Option<ExamplesOp>,
    by_threshold: Option<ThresholdOp>,
    known: KnownClasses,
    kind: String,
    result: RasterOpResult,
    crs: Crs,
    grid: ExportGrid,
    memory_bytes: u64,
    estimated_seconds: f64,
}

impl RasterOpRun {
    pub fn open(
        rasters: impl Into<OpRasters>,
        request: &RasterOpRequest,
        limits: RasterOpLimits,
    ) -> Result<RasterOpRun, RasterOpRefusal> {
        check_request(request)?;
        let op = read_op(&request.op)?;
        let rasters = rasters.into();
        let mut raster = OpenedRaster::new(Arc::clone(&rasters.input))?;
        raster.check_for(&op)?;
        let known = rasters.known.clone();
        let others = OtherRasters::open(&request.op, rasters)?;
        let chain_op = op.op.clone().chain_op(raster.bands);
        if let ChainOp::Graph(graph_op) | ChainOp::GraphThen { graph_op, .. } = &chain_op {
            raster.extent = graph_op.extent(&raster, &others)?;
        }
        if let ChainOp::FromExamples(op) = &chain_op {
            op.check(&raster)?;
        }
        if let ChainOp::ByThreshold(op) = &chain_op {
            op.check_bands(raster.bands)?;
        }
        let needs_metres = op.measures_ground || request.cell_size_metres.is_some();
        let mut work = match &op.op {
            _ if op.sets_cells && request.cell_size_metres.is_some() => {
                return Err(RasterOpRefusal::Invalid(
                    "the op has cells of its own, so leave cell_size out of the request: reproject takes one in its settings"
                        .to_string(),
                ));
            }
            PublishedOp::Reproject {
                epsg,
                cell_size,
                resampling,
            } => WorkGrid {
                resampling: Some((*resampling).into()),
                ..raster.grid_in(crs_of_raster_file(*epsg)?, request, *cell_size)?
            },
            _ => raster.work_grid(request, needs_metres)?,
        };
        // rasters are compared cell by cell, so none may lie off its place
        let compares_places = matches!(chain_op, ChainOp::Graph(_) | ChainOp::GraphThen { .. });
        if compares_places {
            work.source = work.source_at(work.grid.pixel_size);
        }

        if request.cell_size_metres.is_some() && work.grid.cols.min(work.grid.rows) < FEWEST_CELLS {
            return Err(RasterOpRefusal::Invalid(format!(
                "cell_size leaves {} x {} cells, the least is {FEWEST_CELLS} a side",
                work.grid.cols, work.grid.rows
            )));
        }
        let bands_computed = match &op.op {
            PublishedOp::Bandmath { expr } => bands_of_formula(expr, raster.bands)?,
            // the curve numbers are held once between its two elements and once in its result
            PublishedOp::CurveNumberRunoff { .. } => 3,
            // 1000 x 1000 cells took 222 MiB, as much as the estimate with one
            PublishedOp::FireSpreadRate { .. } => 3,
            // the trees read all bands and write one, 13 bands of 3000 x 3000 cells took 213 MiB
            PublishedOp::LandCover { .. } => 1,
            _ => raster.bands,
        };

        let mut prepared = PreparedRaster::new(
            &raster,
            &work,
            &op,
            request.metres_per_height_unit,
            PreparedOthers::new(&others, &work)?,
        );
        if let PublishedOp::HeightsFromContours {
            contours,
            spot_heights,
            ..
        } = &op.op
        {
            let area = work.grid.bbox();
            let plan = ContourPlan::new(contours, spot_heights.as_ref(), &work.crs, &area)?;
            prepared.contour_plan = Some(plan);
        }
        let mut graph = Graph::new();
        let (mut from_examples, mut by_threshold) = (None, None);
        let (node, untrained) = match chain_op {
            ChainOp::Layer(layer_op) => (prepared.add_to(&mut graph, Some(*layer_op))?, None),
            ChainOp::Trained(trained) => (
                prepared.add_to(&mut graph, None)?,
                Some(OpAfterReading::Trained(trained)),
            ),
            ChainOp::FromExamples(op) => {
                from_examples = Some(op);
                (prepared.add_to(&mut graph, None)?, None)
            }
            ChainOp::ByThreshold(op) => {
                by_threshold = Some(op);
                (prepared.add_to(&mut graph, None)?, None)
            }
            ChainOp::GraphThen { graph_op, then } => {
                let node = prepared.add_graph_op_to(&mut graph, &graph_op)?;
                prepared.before_training = Some(graph_op);
                (node, Some(then))
            }
            ChainOp::Graph(graph_op) => (prepared.add_graph_op_to(&mut graph, &graph_op)?, None),
        };
        let cache_bytes = match op.op.bands_of_region() {
            // the engine refuses a region over its cache
            Some(bands) => {
                let cells = (work.grid.cols + 1) as f64 * (work.grid.rows + 1) as f64;
                CACHE_BYTES.max(Engine::region_bytes(cells, bands).ceil() as usize)
            }
            None => CACHE_BYTES,
        };
        let engine = Engine::new(graph, cache_bytes).map_err(|e| e.to_string())?;
        let whole = WindowReq {
            bbox: work.grid.bbox(),
            resolution: work.grid.pixel_size,
            time: None,
        };
        // write pulls the overviews first, whose larger cells allow a longer search
        if let Err(error @ geoplumb::Error::SearchTooLong { .. }) =
            engine.planned_inputs(node, &whole)
        {
            return Err(RasterOpRefusal::Invalid(error.to_string()));
        }
        let (chunk_px, result) = match (engine.caps(node), &untrained) {
            (Caps::Raster(caps), Some(then)) => (caps.chunk_px, then.result()),
            (Caps::Raster(caps), None) => (
                caps.chunk_px,
                RasterOpResult::Raster {
                    is_categorical: (0..usize::from(caps.bands))
                        .all(|band| caps.value_kinds.band(band) == ValueKind::Categorical),
                    bands: caps.bands,
                },
            ),
            (Caps::Vector(caps), None) => (caps.chunk_px, RasterOpResult::Features),
            _ => unreachable!("the published ops end in a raster or in features"),
        };
        let result = from_examples.as_ref().map_or(result, ExamplesOp::result);
        let result = by_threshold.as_ref().map_or(result, ThresholdOp::result);
        let reads_of_others = prepared.others.reads_at(work.grid.pixel_size);
        let cost = RunCost {
            source: work.source.as_ref(),
            layout: FileLayout::AsStored,
            op: &op.op,
            regridding: match work.is_the_rasters {
                true => Regridding::None,
                false => Regridding::onto(&work.crs, &raster.crs),
            },
            chunk_px,
            reads_neighbours: !works_on_single_cells(&request.op),
            raster_cell_size: work.raster_cell_size,
            raster_bands: raster.bands,
            raster_dtype: raster.dtypes.band(0),
            bands_computed,
            result_bands: match result {
                RasterOpResult::Raster { bands, .. } => bands,
                RasterOpResult::Features => 1,
            },
            makes_features: result == RasterOpResult::Features,
            latitude: match op.op {
                PublishedOp::SolarEnergy { .. } | PublishedOp::SolarEnergyOfPeriod { .. } => {
                    Some(work.latitude()?)
                }
                _ => None,
            },
            crossings: match &op.op {
                PublishedOp::BlockedCrossings { roads, streams, .. } => {
                    Some(roads.crossings_with(streams, &work.area_in_degrees()?))
                }
                _ => None,
            },
            contour_plan: prepared.contour_plan,
            others: &reads_of_others,
            cells_per_pixel: match work.resampling {
                Some(_) => CELLS_PER_RESAMPLED_PIXEL,
                None => 1.0,
            },
            metres_per_crs_unit: match work.crs.is_geographic().map_err(|e| e.to_string())? {
                true => METRES_PER_DEGREE,
                false => work.crs.metres_per_unit().map_err(|e| e.to_string())?,
            },
        };
        if !limits.fit(&cost, &work.grid) {
            // utm covers neither the poles nor a wide raster, which then have no cell size in metres
            let in_metres = match op.sets_cells {
                true => None,
                false => raster.work_grid(request, true).ok(),
            };
            let finest = in_metres.as_ref().and_then(|in_metres| {
                let others = PreparedOthers::new(&others, in_metres).ok()?;
                let source_at = |cell_size: f64| match compares_places {
                    true => in_metres.source_at(cell_size),
                    false => Arc::clone(&in_metres.source),
                };
                let regridding = Regridding::onto(&in_metres.crs, &raster.crs);
                finest_cell_size(in_metres, |cell_size: f64, grid: &ExportGrid| {
                    let source = source_at(cell_size);
                    let reads_of_others = others.reads_at(cell_size);
                    let cost = RunCost {
                        source: source.as_ref(),
                        regridding,
                        raster_cell_size: in_metres.raster_cell_size,
                        others: &reads_of_others,
                        ..cost
                    };
                    limits.fit(&cost, grid)
                })
            });
            let cell_metres = in_metres.map(|in_metres| in_metres.grid.pixel_size);
            return Err(too_large(&work.grid, cell_metres, finest, cost, limits));
        }
        Ok(RasterOpRun {
            memory_bytes: cost.memory_bytes(&work.grid),
            estimated_seconds: cost.seconds(&work.grid),
            op: op.op,
            prepared,
            chain: SolvedChain { engine, node },
            untrained,
            from_examples,
            by_threshold,
            known,
            kind: request.op["kind"].as_str().unwrap_or_default().to_string(),
            result,
            crs: work.crs,
            grid: work.grid,
        })
    }

    pub fn crs(&self) -> &Crs {
        &self.crs
    }

    pub fn grid(&self) -> &ExportGrid {
        &self.grid
    }

    pub fn result(&self) -> RasterOpResult {
        self.result
    }

    pub fn transparent_class(&self) -> Option<f64> {
        self.op.transparent_class()
    }

    pub fn memory_bytes(&self) -> u64 {
        self.memory_bytes
    }

    pub fn estimated_time(&self) -> Duration {
        Duration::from_secs_f64(self.estimated_seconds)
    }

    // a geotiff in the crs of the run, or geojson in longitude and latitude
    pub async fn write(mut self, output: &Path) -> Result<RasterOpSummary, String> {
        if let Some(op) = self.from_examples.take() {
            return self.write_from_examples(op, output).await;
        }
        if let Some(op) = self.by_threshold.take() {
            let run = ThresholdRun {
                prepared: &self.prepared,
                crs: &self.crs,
                grid: self.grid,
                kind: &self.kind,
                output,
            };
            return run.write(&op).await;
        }
        let RasterOpResult::Raster {
            is_categorical,
            bands,
        } = self.result
        else {
            return self.write_features(output).await;
        };
        if let PublishedOp::Suitability(map) = &self.op {
            let given = self.prepared.given_to(map)?;
            let written = write_raster(self.chain, self.grid, output).await?;
            return suitability::report_of_suitability(
                written,
                &map.tables,
                &given,
                &self.crs,
                &self.grid,
            )
            .await;
        }
        if let PublishedOp::SmoothTerrain {
            largest_change_metres,
            ..
        } = self.op
        {
            return self.write_smoothed(largest_change_metres, output).await;
        }
        let without_fuel = self.classes_without_fuel().await?;
        let mut classes = None;
        let chain = match self.untrained {
            None => self.chain,
            Some(OpAfterReading::ClassStatistics(statistic)) => {
                let SolvedChain { engine, node } = self.chain;
                let found = statistics_by_class(&engine, node, &self.crs, &self.grid).await?;
                let painted = self.prepared.painted(&found, statistic)?;
                classes = Some(found);
                painted
            }
            Some(OpAfterReading::Groundwater(op)) => {
                let found = groundwater::computed(self.chain, &op, &self.crs, &self.grid).await?;
                write_raster(found.chain, self.grid, output).await?;
                return Ok(found.report);
            }
            Some(OpAfterReading::Trained(op)) => {
                tokio::task::spawn_blocking(move || self.prepared.trained(op))
                    .await
                    .map_err(|e| e.to_string())??
            }
        };
        let written = write_raster(chain, self.grid, output).await?;
        if let Some(classes) = classes {
            return Ok(RasterOpSummary::ClassStatistics { classes });
        }
        match &self.op {
            PublishedOp::CurveNumberRunoff { storm_depth_mm, .. } => {
                report::report_of_runoff(written, *storm_depth_mm, &self.crs, &self.grid)
            }
            PublishedOp::LandslideRain { .. } => {
                report::report_of_landslides(written, self.op.shown_bands(), &self.crs, &self.grid)
            }
            PublishedOp::FireSpreadRate { conditions, .. } => report::report_of_fire_spread(
                written,
                conditions,
                without_fuel,
                &self.crs,
                &self.grid,
            ),
            PublishedOp::FireArrivalTime { conditions, .. } => report::report_of_fire_arrival(
                written,
                conditions,
                without_fuel,
                &self.crs,
                &self.grid,
            ),
            PublishedOp::HeightsFromContours {
                contours,
                spot_heights,
                height_unit,
            } => {
                let measured = report::MeasuredShapes {
                    contours,
                    spot_heights: spot_heights.as_ref(),
                    metres_per_height_unit: height_unit.metres(),
                };
                report::report_of_contours(written, &measured, &self.crs, &self.grid)
            }
            PublishedOp::HeightChange { .. } => {
                summary::summary_of_height_change(written, &self.crs, &self.grid)
            }
            _ if is_categorical => {
                let name = |value: f64| name_of_class(&self.op, &self.known, value);
                summary::summary_of_classes(written, name, &self.crs, &self.grid, None)
            }
            _ => summary::summary_of_values(written, bands, self.op.shown_bands()),
        }
    }

    async fn classes_without_fuel(&self) -> Result<Vec<ReportValue>, String> {
        let (PublishedOp::FireSpreadRate {
            fuel, conditions, ..
        }
        | PublishedOp::FireArrivalTime {
            fuel, conditions, ..
        }
        | PublishedOp::FirePath {
            fuel, conditions, ..
        }) = &self.op
        else {
            return Ok(Vec::new());
        };
        let mut graph = Graph::new();
        let classes = self.prepared.others.get(fuel)?;
        let node = classes.add_to(&mut graph, &self.prepared.work_area);
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        report::classes_without_fuel(&engine, node, &conditions.fuels()?, &self.crs, &self.grid)
            .await
    }

    async fn write_from_examples(
        self,
        op: ExamplesOp,
        output: &Path,
    ) -> Result<RasterOpSummary, String> {
        let run = ExamplesRun {
            prepared: &self.prepared,
            known: &self.known,
            crs: &self.crs,
            grid: &self.grid,
            output,
        };
        let FoundFeatures { features, summary } = match op {
            ExamplesOp::LandCover { examples } => {
                let MappedClasses {
                    chain,
                    names,
                    training,
                } = run.land_cover(&examples).await?;
                let written = write_raster(chain, self.grid, output).await?;
                let name = |value: f64| {
                    let class = names.iter().find(|class| class.value == value);
                    class.map(|class| class.name.clone())
                };
                return summary::summary_of_classes(
                    written,
                    name,
                    &self.crs,
                    &self.grid,
                    Some(training),
                );
            }
            ExamplesOp::ClassAccuracy { checks } => run.class_accuracy(&checks).await?,
            ExamplesOp::HeightAccuracy {
                points,
                points_unit,
            } => run.height_accuracy(&points, points_unit).await?,
            ExamplesOp::Objects {
                range,
                smallest,
                radius,
                examples,
            } => {
                run.objects(range, smallest, radius, examples.as_ref())
                    .await?
            }
        };
        write_layer(output, &self.kind, features)?;
        Ok(summary)
    }

    async fn write_smoothed(
        self,
        largest_change: f64,
        output: &Path,
    ) -> Result<RasterOpSummary, String> {
        let written = write_raster(self.chain, self.grid, output).await?;
        let before = self.prepared.solved()?;
        smoothing::summary_of_smoothing(written, &before, largest_change, &self.crs, &self.grid)
            .await
    }

    async fn write_features(self, output: &Path) -> Result<RasterOpSummary, String> {
        let raster = self.prepared.solved()?;
        let (mut features, report) = match self.op {
            PublishedOp::Patches {
                connectedness,
                smallest_drawn_square_metres,
            } => {
                let settings = PatchSettings {
                    connectedness: ConnectednessConfig::from(connectedness).into(),
                    smallest_drawn_square_metres,
                    most_points: MOST_PATCH_POINTS,
                };
                let name = |value: f64| name_of_class(&self.op, &self.known, value);
                let found = reported_patches(raster, &self.crs, &self.grid, settings, name).await?;
                (found.features, Some(found.report))
            }
            _ => {
                check_features(&self.op, &raster.engine, raster.node, &self.grid).await?;
                drop(raster);
                let SolvedChain { engine, node } = &self.chain;
                (features_of(engine, *node, &self.grid).await?, None)
            }
        };
        for feature in &mut features {
            let value = feature.properties.get("value").and_then(Value::as_f64);
            if let Some(name) = value.and_then(|value| name_of_class(&self.op, &self.known, value))
            {
                feature.properties.insert("name".to_string(), name.into());
            }
        }
        let summary = match (report, &self.op) {
            (Some(report), _) => report,
            (None, PublishedOp::BasinReport { .. }) => report::report_of_basin(&features),
            (None, PublishedOp::StreamLines { .. }) => report::report_of_streams(&features),
            (None, PublishedOp::RaindropPath { .. }) => report::report_of_raindrop(&features),
            (
                None,
                PublishedOp::BestAreas {
                    total_square_metres,
                    ..
                },
            ) => suitability::report_of_best_areas(&features, *total_square_metres),
            (None, PublishedOp::WaterHollows { .. }) => report::report_of_hollows(&features),
            (None, PublishedOp::HorizonReport { .. }) => report::report_of_horizon(&features),
            (None, PublishedOp::FirePath { conditions, .. }) => {
                let without_fuel = self.classes_without_fuel().await?;
                report::report_of_fire_path(&features, conditions, without_fuel, &self.crs)?
            }
            _ => summary::summary_of_features(&features, &self.crs)?,
        };
        let features = in_lonlat(features, &self.crs)?;
        write_layer(output, &self.kind, features)?;
        Ok(summary)
    }
}

fn name_of_class(op: &PublishedOp, known: &KnownClasses, value: f64) -> Option<String> {
    if let Some(name) = op.class_name(value) {
        return Some(name.to_string());
    }
    let mut known = known.names.iter().filter(|_| op.keeps_classes());
    let class = known.find(|class| class.value == value)?;
    Some(class.name.clone())
}

async fn write_raster(chain: SolvedChain, grid: ExportGrid, output: &Path) -> Result<File, String> {
    let not_written = |e: std::io::Error| format!("{}: {e}", output.display());
    let file = File::create(output).map_err(not_written)?;
    let options = TiffOptions::DEFLATE_COG;
    write_geotiff(
        Arc::new(chain.engine),
        chain.node,
        grid,
        None,
        options,
        file,
    )
    .await
    .map_err(|e| e.to_string())?;
    File::open(output).map_err(not_written)
}

fn write_layer(output: &Path, name: &str, features: Vec<VectorFeature>) -> Result<(), String> {
    let not_written = |e: std::io::Error| format!("{}: {e}", output.display());
    let mut file = BufWriter::new(File::create(output).map_err(not_written)?);
    write_rfc7946_layer(&mut file, name, features).map_err(|e| e.to_string())?;
    file.flush().map_err(not_written)
}

fn three_digits(value: f64) -> f64 {
    format!("{value:.2e}")
        .parse()
        .expect("a formatted number parses")
}

fn three_digits_up(value: f64) -> f64 {
    let step = 10f64.powi(value.log10().floor() as i32 - 2);
    let digits = (value / step - PART_OF_A_CELL).ceil();
    // digits * step can end in 0000000002
    three_digits(digits * step)
}

fn finest_cell_size(in_metres: &WorkGrid, fits: impl Fn(f64, &ExportGrid) -> bool) -> Option<f64> {
    const MOST_STEPS: usize = 400;
    let area = in_metres.grid.bbox();
    let finest_for_the_values = (area.width() * area.height() / MAX_EXPORT_VALUES).sqrt();
    let first = in_metres.grid.pixel_size.max(finest_for_the_values);
    std::iter::successors(Some(first), |size| Some(size * 1.03))
        .take(MOST_STEPS)
        .map(three_digits_up)
        .map(|cell_size| (cell_size, grid_over(&area, cell_size)))
        .take_while(|(_, grid)| grid.cols.min(grid.rows) >= FEWEST_CELLS)
        .find(|(cell_size, grid)| fits(*cell_size, grid))
        .map(|(cell_size, _)| cell_size)
}

fn radius_of(op: &mut PublishedOp) -> Option<&mut u32> {
    match op {
        PublishedOp::Focal { radius, .. }
        | PublishedOp::MostCommonClass { radius, .. }
        | PublishedOp::ClassDiversity { radius, .. }
        | PublishedOp::ForestFragmentation { radius, .. }
        | PublishedOp::Objects { radius, .. } => Some(radius),
        _ => None,
    }
}

fn largest_radius(grid: &ExportGrid, cost: &RunCost<'_>, limits: RasterOpLimits) -> Option<u32> {
    let mut op = cost.op.clone();
    let asked = *radius_of(&mut op)?;
    (1..asked).rev().find(|&radius| {
        *radius_of(&mut op).expect("the op has a radius") = radius;
        limits.fit(&RunCost { op: &op, ..*cost }, grid)
    })
}

pub(crate) fn seconds_or_minutes(seconds: f64) -> String {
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
    cell_metres: Option<f64>,
    finest: Option<f64>,
    cost: RunCost<'_>,
    limits: RasterOpLimits,
) -> RasterOpRefusal {
    let (cols, rows) = (grid.cols, grid.rows);
    let one_tile = ExportGrid {
        cols: cols.min(COG_TILE_PX),
        rows: rows.min(COG_TILE_PX),
        ..*grid
    };
    let part_fits = limits.fit(&cost, &one_tile);
    let mut sentences = vec![match (finest.is_some() || part_fits, cell_metres) {
        (true, Some(metres)) => {
            format!(
                "The area is too large for cells of {} m.",
                three_digits(metres)
            )
        }
        (true, None) => format!("The area is too large: {cols} x {rows} cells."),
        (false, _) => "The raster is too large for this tool.".to_string(),
    }];
    let only_takes_too_long = limits.fit_size(&cost, grid);
    if only_takes_too_long {
        sentences.push(format!(
            "It takes about {}, and {} is the most.",
            seconds_or_minutes(cost.seconds(grid)),
            seconds_or_minutes(limits.time.as_secs_f64()),
        ));
    }
    if let Some(radius) = largest_radius(grid, &cost, limits) {
        sentences.push(format!("The largest radius that fits is {radius}."));
    }
    if let Some(cell_size) = finest {
        sentences.push(format!("The finest cell size that fits is {cell_size} m."));
    }
    if part_fits {
        sentences.push("A smaller area can fit too.".to_string());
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
