//! http tile server over geoplumb. one engine per configured layer, xyz
//! tiles as png or, where the path ends in `.tif`, as geotiff, or as
//! mapbox vector tiles for a layer ending in features, and a
//! per-request time interval wherever the layer's source resolves one.
//! layers come from the toml named by `GEOPLUMB_LAYERS`, the service
//! invents none of its own.
//!
//! the endpoints are public by decision: these are tiles rendered from
//! public collections, the same policy tiletopia's public tiles follow

// proving Send for geoplumb's wgpu chunks exceeds the default limit
#![recursion_limit = "256"]

pub mod accuracy;
pub mod build_vrt;
pub mod chips;
mod classifier;
pub mod cli;
pub mod config;
mod export;
mod fire;
pub mod image_periods;
pub mod info;
mod kmeans;
mod mvt;
mod output;
mod pca;
pub mod pixel_info;
pub mod raster_op;
pub mod segment;
mod suitability;
mod threshold;
pub mod tile_index;
mod topographic_correction;
mod training;
pub mod translate;
mod zonal;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use geoplumb::caps::{BandDtypes, ValueKind};
#[cfg(feature = "geoparquet")]
use geoplumb::elements::GeoparquetSrc;
use geoplumb::elements::Jp2Src;
use geoplumb::elements::algebra::AlgebraOp;
use geoplumb::elements::curvature::{Curvature, CurvatureBand};
use geoplumb::elements::geomorphon::Geomorphon;
use geoplumb::elements::plant_water_use::PlantWaterUse;
use geoplumb::elements::sensor_heights::{DemInterpolation, DemOptions};
use geoplumb::elements::sensor_ortho::{
    SceneGrid, SceneProduct, SensorOrtho, SensorSceneOptions, SensorSource,
};
use geoplumb::elements::stac::format_rfc3339;
use geoplumb::elements::tasseled_cap::TasseledCapBands;
use geoplumb::elements::terrain_position::{TerrainPosition, TerrainPositionBands};
use geoplumb::elements::{
    Aspect, BandMath, BandTrend, BasinReport, BasinReportSettings, BestAreas, BestAreasGoal,
    BlockedCrossings, BlockedCrossingsSettings, CarveLines, Cast, ClassBand, ClassValues,
    ClipRaster, CogSrc, Combine, Contours, CopcSrc, CumulativeCost, CurveNumberRunoff, DesignStorm,
    Despeckle, Expression, FeatureQuery, FillNodata, FlatgeobufSrc, FloodDepth, FlowAccumulation,
    FlowDirection, Focal, ForestFragmentation, GpkgSrc, HeightAboveDrainage, HeightsFromContours,
    Hillshade, HollowDepth, HollowSearch, HorizonReport, HorizonReportSettings, IdwGrid, LasSrc,
    LeastCostPath, LeastCostSearch, LiveSource, LsFactor, MOST_PATCH_POINTS, MapAlgebra, MeanShift,
    Mosaic, NetcdfFile, NetcdfLayer, NetcdfSrc, NumberedLine, Observer, OpenedSource, Pansharpen,
    PatchSettings, Patches, Polygonize, PostgisLayer, PostgisRasterSrc, PostgisSrc, Proximity,
    ProximityOptions, QualityMask, RaindropPath, RaindropSettings, RaiseWalls, RasterFileFormat,
    RasterFileSrc, RasterSrc, Rasterize, RemoteRange, Reproject, Runoff, Sentinel2Src, Sieve,
    Slope, SmoothTerrain, SolarEnergy, SolarEnergyOfPeriod, StacSrc, StoredRaster, StreamBasins,
    StreamLines, StreamOrder, StreamSettings, SunIncidence, SunIncidenceBand, TensorConv,
    TerrainIndex, TerrainIndexBand, Texture, TileServiceSrc, ToRaster, ToTensor, TravelCost,
    ValleyFlatness, VecClip, VecExpression, VecFilter, VecSchema, VecSrc, VectorTileFormat,
    VectorTileSrc, Viewshed, VrtSrc, WaterHollows, Watershed, WcsCoverage, WcsSrc, WideLine,
    WmsSrc, WmtsLayer, ZarrLayer, ZarrSrc, ZarrStore, file_stamp, geojson_crs, read_dxf,
    read_esrijson, read_esrijson_url,
};
#[cfg(feature = "onnx")]
use geoplumb::elements::{BoxOutputs, ModelHead, OnnxModel, OnnxModelConfig, Provider, ToClasses};
use geoplumb::elements::{LandslideRain, WetnessIndex};
use geoplumb::resample::Kernel;
use geoplumb::tile::{XyzTile, render_tile_at};
use geoplumb::two_groups::at_threshold;
use geoplumb::{Bbox, Caps, CapsSet, Crs, Engine, Graph, NodeId, Source, TimeInterval};
use terrano_core::{ClearSky, DespeckleFilter, HillsideSoil, Storm, SunPosition};
use topoi_core::Coord;

use config::{
    ClassValue, Config, DemInterpolationConfig, DespeckleConfig, FaninConfig, InputConfig,
    LayerConfig, LayerShape, LonLat, OpConfig, OrthoConfig, OrthoResamplingConfig, PngEncoding,
    SourceConfig, WorkAreaConfig,
};
use fire::{FireArea, FireConditions, FireResult, add_fire};
use raster_op::shapes::{ValuedLine, ValuedShapes};
use topographic_correction::{TopographicTraining, train_topographic_correction};
use training::{Trained, TrainingChain, TrainingGrid};

pub use export::ExportQuery;

pub const DEFAULT_CACHE_BYTES: usize = 256 << 20;
pub const DEFAULT_GPU_CACHE_BYTES: usize = 1 << 30;

#[cfg(feature = "cuda")]
#[derive(Debug, Clone)]
pub struct CudaGraphs {
    device: Arc<geoplumb::cuda::CudaDevice>,
    gpu_budget_bytes: usize,
}

#[cfg(not(feature = "cuda"))]
#[derive(Debug, Clone)]
pub enum CudaGraphs {}

#[cfg(feature = "cuda")]
pub fn open_cuda_graphs(
    layer_file: &[LayerConfig],
    gpu_budget_bytes: usize,
) -> Result<Option<CudaGraphs>, String> {
    if !config::uses_cuda(layer_file) {
        return Ok(None);
    }
    let device = geoplumb::cuda::CudaDevice::open(0).map_err(|e| e.to_string())?;
    Ok(Some(CudaGraphs {
        device: Arc::new(device),
        gpu_budget_bytes,
    }))
}

#[cfg(not(feature = "cuda"))]
pub fn open_cuda_graphs(
    layer_file: &[LayerConfig],
    _gpu_budget_bytes: usize,
) -> Result<Option<CudaGraphs>, String> {
    match config::uses_cuda(layer_file) {
        false => Ok(None),
        true => Err(config::CUDA_NOT_BUILT.into()),
    }
}

fn new_graph(cuda_graphs: Option<&CudaGraphs>) -> Graph {
    match cuda_graphs {
        None => Graph::new(),
        #[cfg(feature = "cuda")]
        Some(cuda) => Graph::with_cuda(cuda.device.clone(), cuda.gpu_budget_bytes),
        #[cfg(not(feature = "cuda"))]
        Some(never) => match *never {},
    }
}

#[cfg(feature = "cuda")]
fn graph_on_the_same_device(graph: &Graph) -> Graph {
    match (graph.cuda_device(), graph.gpu_budget_bytes()) {
        (Some(device), Some(gpu_budget_bytes)) => {
            Graph::with_cuda(device.clone(), gpu_budget_bytes)
        }
        _ => Graph::new(),
    }
}

#[cfg(not(feature = "cuda"))]
fn graph_on_the_same_device(_graph: &Graph) -> Graph {
    Graph::new()
}

/// past this a tile index stops fitting the zoom arithmetic, and no
/// viewer asks for it
const MAX_ZOOM: u8 = 24;

/// disk tier size per layer, derived from the memory budget rather than
/// given its own knob: the tier only exists when a disk dir is set
const DISK_BUDGET_FACTOR: usize = 8;

/// one served layer: the graph is solved once at startup and the engine
/// caches every chunk it computes for the process's life
pub struct Layer {
    engine: Arc<Engine>,
    node: NodeId,
    output: LayerOutput,
    info: LayerInfo,
    config: LayerConfig,
    layer_file: Arc<[LayerConfig]>,
    chain_crs: Crs,
    budget_bytes: usize,
    disk: Option<PathBuf>,
    cuda_graphs: Option<CudaGraphs>,
}

enum LayerOutput {
    Raster { png: PngEncoding },
    Vector,
}

/// what `/layers` publishes about a layer
#[derive(Debug, Clone, Serialize)]
pub struct LayerInfo {
    pub name: String,
    /// `stac`, `cog`, `geojson`, `gpkg`, `geoparquet`, `shapefile`, `flatgeobuf`, `esrijson`, `kml`, `osm`, `gpx`, `gml`, `sqlite`, `mapinfo`, `dxf`, `csv`, `las`, `copc`, `netcdf`, `zarr`, `vrt`, `jp2`, `sentinel2`, `grib`, `xyz_tiles`, `wmts`, `wms`, `wcs`, `mbtiles_raster`, `postgis`, `postgis_raster`, `mvt`, `mbtiles`, `pmtiles`, or
    /// `composite` for a fan-in layer
    pub source: &'static str,
    pub collection: Option<String>,
    /// the interval pulls take when they name none
    pub default_datetime: Option<String>,
    pub temporal_extent: Option<TemporalExtent>,
}

/// a stac collection's advertised temporal extent, either end open
#[derive(Debug, Clone, Serialize)]
pub struct TemporalExtent {
    pub start: Option<String>,
    pub end: Option<String>,
}

impl Layer {
    /// build every layer, or fail naming the one that broke. blocking: a
    /// stac layer searches its anchor bbox and a cog layer reads a file
    /// header, so callers under a runtime want `spawn_blocking`
    pub fn build_all(
        config: Config,
        budget_bytes: usize,
        disk: Option<&Path>,
        cuda_graphs: Option<&CudaGraphs>,
    ) -> Result<Vec<Layer>, String> {
        let layer_file: Arc<[LayerConfig]> = config.layers.clone().into();
        config
            .layers
            .into_iter()
            .map(|layer| {
                let name = layer.name.clone();
                Layer::build(
                    layer,
                    Arc::clone(&layer_file),
                    budget_bytes,
                    disk,
                    cuda_graphs.cloned(),
                )
                .map_err(|e| format!("layer {name}: {e}"))
            })
            .collect()
    }

    fn build(
        cfg: LayerConfig,
        layer_file: Arc<[LayerConfig]>,
        budget_bytes: usize,
        disk: Option<&Path>,
        cuda_graphs: Option<CudaGraphs>,
    ) -> Result<Layer, String> {
        let LayerGraph {
            mut graph,
            node: chain_tip,
            info,
            chain_crs,
        } = build_layer_graph(&cfg, &layer_file, disk, cuda_graphs.as_ref())?;
        let node = graph.add_transform(chain_tip, Box::new(Reproject::new(Crs::web_mercator())));
        let engine = match disk {
            None => Engine::new(graph, budget_bytes),
            Some(dir) => {
                Engine::with_disk_cache(graph, budget_bytes, dir, budget_bytes * DISK_BUDGET_FACTOR)
            }
        }
        .map_err(|e| e.to_string())?;
        let output = match engine.caps(node) {
            Caps::Vector(_) if cfg.gray.is_some() || cfg.ramp.is_some() => {
                return Err("the chain ends in features, served as vector tiles, \
                            so the layer takes no gray or ramp"
                    .into());
            }
            Caps::Vector(_) => LayerOutput::Vector,
            Caps::Raster(raster)
                if cfg.ramp.is_some()
                    && raster.bands != 1
                    && !(raster.bands == 2 && cfg.ends_in_a_days_band()) =>
            {
                return Err(format!(
                    "a ramp colours one band, the chain ends in {}",
                    raster.bands
                ));
            }
            Caps::Raster(_) => LayerOutput::Raster {
                png: cfg.png_encoding()?,
            },
            Caps::PointCloud(_) | Caps::Tensor(_) => {
                unreachable!("a reproject outputs raster or vector caps")
            }
        };
        Ok(Layer {
            engine: Arc::new(engine),
            node,
            output,
            info,
            config: cfg,
            layer_file,
            chain_crs,
            budget_bytes,
            disk: disk.map(Path::to_path_buf),
            cuda_graphs,
        })
    }

    pub fn info(&self) -> &LayerInfo {
        &self.info
    }

    pub fn source_refresh(&self) -> Option<impl Future<Output = ()> + Send + 'static> {
        let interval = Duration::from_secs(self.config.poll_seconds(&self.layer_file)?);
        let engine = Arc::clone(&self.engine);
        let name = self.info.name.clone();
        Some(async move {
            loop {
                tokio::time::sleep(interval).await;
                if let Err(e) = engine.refresh_sources().await {
                    eprintln!("layer {name}: {e}");
                }
            }
        })
    }
}

pub struct LayerGraph {
    pub graph: Graph,
    pub node: NodeId,
    pub info: LayerInfo,
    pub chain_crs: Crs,
}

pub fn build_layer_graph(
    layer: &LayerConfig,
    layer_file: &[LayerConfig],
    trained_dir: Option<&Path>,
    cuda_graphs: Option<&CudaGraphs>,
) -> Result<LayerGraph, String> {
    let mut graph = new_graph(cuda_graphs);
    let LayerChain {
        node,
        chain_crs,
        info,
    } = add_layer_chain(
        &mut graph,
        layer,
        ChainFiles {
            layer_file,
            trained_dir,
        },
    )?;
    Ok(LayerGraph {
        graph,
        node,
        info,
        chain_crs,
    })
}

#[cfg(feature = "onnx")]
fn add_onnx(
    graph: &mut Graph,
    onnx: &config::OnnxConfig,
    inputs: &[NodeId],
) -> Result<NodeId, String> {
    use config::ModelOutputConfig;

    let head = match onnx.output {
        ModelOutputConfig::Boxes => {
            let names = onnx
                .box_outputs
                .as_ref()
                .ok_or(config::BOXES_NEED_OUTPUTS)?;
            ModelHead::Boxes(BoxOutputs {
                boxes: names.boxes.clone(),
                scores: names.scores.clone(),
                labels: names.labels.clone(),
                masks: names.masks.clone(),
                threshold: onnx.threshold.ok_or(config::BOXES_NEED_A_THRESHOLD)?,
            })
        }
        ModelOutputConfig::Classes | ModelOutputConfig::Values => ModelHead::Raster {
            output_name: onnx.model_output.clone(),
        },
    };
    let model = OnnxModel::open(OnnxModelConfig {
        path: onnx.model.clone(),
        provider: match onnx.provider {
            config::ProviderConfig::Cpu => Provider::Cpu,
            #[cfg(feature = "cuda")]
            config::ProviderConfig::Cuda => Provider::Cuda(
                graph
                    .cuda_device()
                    .ok_or("provider = \"cuda\" needs a graph opened on a CUDA device")?
                    .clone(),
            ),
            #[cfg(not(feature = "cuda"))]
            config::ProviderConfig::Cuda => return Err(config::CUDA_NOT_BUILT.into()),
        },
        mean: onnx.mean.clone(),
        standard_deviation: onnx.standard_deviation.clone(),
        halo: onnx.halo,
        overlap: onnx.overlap,
        resolution: onnx.resolution,
        head,
        most_sessions: None,
    })
    .map_err(|e| e.to_string())?;
    let to_raster: Option<Box<dyn geoplumb::Transform>> = match onnx.output {
        ModelOutputConfig::Classes => Some(Box::new(ToClasses {
            rule: model
                .class_rule(onnx.threshold)
                .map_err(|e| e.to_string())?,
        })),
        ModelOutputConfig::Values => Some(Box::new(ToRaster)),
        ModelOutputConfig::Boxes => None,
    };
    let output = model.add_to(graph, inputs).map_err(|e| e.to_string())?;
    Ok(match to_raster {
        Some(element) => graph.add_transform(output, element),
        None => output,
    })
}

struct LayerChain {
    node: NodeId,
    chain_crs: Crs,
    info: LayerInfo,
}

#[derive(Clone, Copy)]
pub(crate) struct ChainFiles<'a> {
    pub(crate) layer_file: &'a [LayerConfig],
    pub(crate) trained_dir: Option<&'a Path>,
}

fn add_work_area(graph: &mut Graph, node: NodeId, work_area: &WorkAreaConfig) -> NodeId {
    let [min_x, _, _, max_y] = work_area.region;
    let crs = work_area.crs.0.clone();
    let onto_grid = Reproject::onto_grid(crs, min_x, max_y, work_area.resolution, None);
    graph.add_transform(node, Box::new(onto_grid))
}

fn has_the_cells_of(work_area: &WorkAreaConfig, source: &dyn Source, crs: &Crs) -> bool {
    let grid = source.grid();
    let [min_x, _, _, max_y] = work_area.region;
    let whole_cells = |distance: f64| {
        let cells = distance / work_area.resolution;
        (cells - cells.round()).abs() < 1e-6
    };
    *crs == work_area.crs.0
        && grid.base_resolution == work_area.resolution
        && whole_cells(min_x - grid.origin_x)
        && whole_cells(max_y - grid.origin_y)
}

fn add_layer_chain(
    graph: &mut Graph,
    layer: &LayerConfig,
    files: ChainFiles<'_>,
) -> Result<LayerChain, String> {
    let (node, crs, info) = match layer.shape()? {
        LayerShape::Single(source) => add_source_node(graph, layer, source, &layer.ops, files)?,
        LayerShape::Fanin(fanin, inputs) => {
            let mut tips = Vec::with_capacity(inputs.len());
            let mut infos = Vec::with_capacity(inputs.len());
            let mut input_crs = Vec::with_capacity(inputs.len());
            for input in inputs {
                let (head, crs, info) =
                    add_source_node(graph, layer, &input.source, &input.ops, files)?;
                let chain = OpChain::Input { input, layer };
                tips.push(add_ops(graph, head, &crs, chain, files)?);
                infos.push(info);
                input_crs.push(crs);
            }
            let joined = match fanin {
                FaninConfig::Mosaic => graph.add_fanin(&tips, Box::new(Mosaic::default())),
                FaninConfig::Combine { op } => tips
                    .iter()
                    .copied()
                    .reduce(|joined, next| {
                        graph.add_fanin(&[joined, next], Box::new(Combine::new((*op).into())))
                    })
                    .expect("combine has two or more inputs"),
                FaninConfig::Pansharpen => {
                    let bands = graph.raster_bands(tips[1]).map_err(|e| e.to_string())?;
                    graph.add_fanin(&tips, Box::new(Pansharpen::new(bands)))
                }
                #[cfg(feature = "onnx")]
                FaninConfig::Onnx(onnx) => add_onnx(graph, onnx, &tips)?,
                #[cfg(not(feature = "onnx"))]
                FaninConfig::Onnx(_) => return Err(config::ONNX_NOT_BUILT.into()),
            };
            // the solver reprojects every later fan-in input onto the first one's crs
            (
                joined,
                input_crs.swap_remove(0),
                composite_info(&layer.name, infos),
            )
        }
    };
    Ok(LayerChain {
        node: add_ops(graph, node, &crs, OpChain::Layer(layer), files)?,
        chain_crs: crs,
        info,
    })
}

fn source_caps(source: &dyn Source) -> Result<Caps, String> {
    source
        .constraint()
        .output_set(&CapsSet::any())
        .fixate()
        .ok_or_else(|| "the source names no crs".to_string())
}

fn region_bbox([min_x, min_y, max_x, max_y]: [f64; 4]) -> Bbox {
    Bbox::new(min_x, min_y, max_x, max_y)
}

fn add_curvature(
    graph: &mut Graph,
    node: NodeId,
    curvature: Curvature,
    distance_metres: Option<f64>,
) -> NodeId {
    let band = CurvatureBand::new(curvature);
    let band = match distance_metres {
        Some(distance) => band.within_distance(distance),
        None => band,
    };
    graph.add_transform(node, Box::new(band))
}

fn add_terrain_position(
    graph: &mut Graph,
    node: NodeId,
    position: TerrainPosition,
) -> Result<NodeId, String> {
    let bands = TerrainPositionBands::new(position).map_err(|e| e.to_string())?;
    Ok(graph.add_transform(node, Box::new(bands)))
}

fn add_trained<Element: geoplumb::Transform + 'static>(
    graph: &mut Graph,
    node: NodeId,
    chain: &TrainingChain,
    trained: Trained<Element>,
) -> NodeId {
    eprintln!("layer {}: {}", chain.layer_name, trained.report);
    graph.add_transform(node, Box::new(trained.element))
}

fn scene_sun_position(graph: &Graph, image: NodeId) -> Result<SunPosition, String> {
    match graph.sun_positions(image)[..] {
        [sun] => Ok(sun),
        [] => Err("the layer's source has no sun angles, so set sun_zenith and sun_azimuth".into()),
        [first, second, ..] => Err(format!(
            "the layer's inputs have different sun angles, {first:?} and {second:?}, and one correction takes one scene"
        )),
    }
}

struct ShadedImage {
    node: NodeId,
    image_bands: u16,
}

fn add_sun_incidence(
    graph: &mut Graph,
    image: NodeId,
    dem: &str,
    classes: Option<&str>,
    sun: SunPosition,
    files: ChainFiles<'_>,
) -> Result<ShadedImage, String> {
    let dem_layer = config::dem_layer(files.layer_file, dem)?;
    let heights =
        add_layer_chain(graph, dem_layer, files).map_err(|e| format!("dem layer {dem}: {e}"))?;
    let incidence = graph.add_transform(heights.node, Box::new(SunIncidence::new(sun)));
    let image_bands = graph.raster_bands(image).map_err(|e| e.to_string())?;
    let mut node = graph.add_fanin(
        &[image, incidence],
        Box::new(SunIncidenceBand::new(image_bands)),
    );
    if let Some(classes) = classes {
        let class_layer = config::class_layer(files.layer_file, classes)?;
        let codes = add_layer_chain(graph, class_layer, files)
            .map_err(|e| format!("class layer {classes}: {e}"))?;
        node = graph.add_fanin(
            &[node, codes.node],
            Box::new(ClassBand::new(image_bands + 1)),
        );
    }
    Ok(ShadedImage { node, image_bands })
}

enum OpChain<'a> {
    Layer(&'a LayerConfig),
    Input {
        input: &'a InputConfig,
        layer: &'a LayerConfig,
    },
    Published {
        ops: &'a [OpConfig],
        work_area: &'a WorkAreaConfig,
    },
}

fn projected_point(crs: &Crs, point: LonLat, role: &str) -> Result<Coord, String> {
    let LonLat {
        longitude,
        latitude,
    } = point;
    projicio_core::Transform::new(&Crs::wgs84().transform_input(), &crs.transform_input())
        .and_then(|transform| {
            transform.convert(projicio_core::Coord3d::new(longitude, latitude, 0.0))
        })
        .map(|point| Coord::new(point.x, point.y))
        .map_err(|e| format!("{role} {longitude}, {latitude} into {crs}: {e}"))
}

pub(crate) fn wide_lines(
    lines: &ValuedShapes,
    crs: &Crs,
    least_width_metres: f64,
) -> Result<Vec<WideLine>, String> {
    // of the setting for the least width too
    const MOST_WIDTH_METRES: f64 = 100.0;
    let wide = |ValuedLine { shape, value, line }: ValuedLine| {
        let width_metres = value.max(least_width_metres);
        if !(width_metres > 0.0 && width_metres <= MOST_WIDTH_METRES) {
            return Err(format!(
                "shape {shape} is {width_metres} m wide, and a width is above 0 and at most {MOST_WIDTH_METRES}: the numbers are taken as metres"
            ));
        }
        Ok(WideLine { line, width_metres })
    };
    lines.lines_in(crs)?.into_iter().map(wide).collect()
}

pub(crate) fn numbered_lines(lines: &ValuedShapes, crs: &Crs) -> Result<Vec<NumberedLine>, String> {
    let numbered = |of: ValuedLine| NumberedLine {
        line: of.line,
        number: of.value,
    };
    Ok(lines.lines_in(crs)?.into_iter().map(numbered).collect())
}

fn class_values(values: &[ClassValue]) -> ClassValues {
    ClassValues::new(values.iter().map(|row| (row.class, row.value)).collect())
}

fn stream_settings(crs: &Crs, region: Bbox, threshold: f64) -> StreamSettings {
    StreamSettings {
        crs: crs.clone(),
        region,
        stream_square_metres: threshold,
    }
}

fn least_cost_search(
    crs: &Crs,
    region: Bbox,
    starts: &[LonLat],
    travel_cost: TravelCost,
) -> Result<LeastCostSearch, String> {
    Ok(LeastCostSearch {
        crs: crs.clone(),
        region,
        starts: starts
            .iter()
            .map(|start| projected_point(crs, *start, "start"))
            .collect::<Result<_, _>>()?,
        travel_cost,
    })
}

/// one op chain over `node`, the translation a layer's own ops and a
/// fan-in input's both take
fn add_ops(
    graph: &mut Graph,
    node: NodeId,
    crs: &Crs,
    chain: OpChain<'_>,
    files: ChainFiles<'_>,
) -> Result<NodeId, String> {
    let (ops, work_area): (&[OpConfig], Option<&WorkAreaConfig>) = match chain {
        OpChain::Layer(layer) => (&layer.ops, layer.work_area.as_ref()),
        OpChain::Input { input, layer } => (&input.ops, layer.work_area.as_ref()),
        OpChain::Published { ops, work_area } => (ops, Some(work_area)),
    };
    let region = work_area.map(|work_area| region_bbox(work_area.region));
    let region_of = |op: &str| {
        region.ok_or_else(|| {
            format!(
                "{op} computes one region as a whole, so the layer needs a work_area = {{ crs = .., region = [min_x, min_y, max_x, max_y], resolution = .. }}"
            )
        })
    };
    let add_fire_over = |graph: &mut Graph,
                         heights: NodeId,
                         fuel: &str,
                         conditions: &FireConditions,
                         result: &FireResult| {
        let fuel_layer = config::class_layer(files.layer_file, fuel)?;
        let classes = add_layer_chain(graph, fuel_layer, files)
            .map_err(|e| format!("class layer {fuel}: {e}"))?;
        let area = FireArea { crs, region };
        add_fire(graph, [heights, classes.node], area, conditions, result)
    };
    let mut node = node;
    for (index, op) in ops.iter().enumerate() {
        let training_image = || {
            let OpChain::Layer(layer) = chain else {
                return Err(config::TRAINED_OP_IN_INPUT.to_string());
            };
            let image_layer = LayerConfig {
                ops: ops[..index].to_vec(),
                ..layer.clone()
            };
            let mut graph = graph_on_the_same_device(graph);
            let image = add_layer_chain(&mut graph, &image_layer, files)?;
            Ok((graph, image.node, layer.name.as_str()))
        };
        let training_chain = |grid: TrainingGrid| {
            let (graph, image, layer_name) = training_image()?;
            TrainingChain::new(graph, image, layer_name, grid, files)
        };
        node = match op {
            OpConfig::Classifier {
                labels,
                property,
                crs: training_crs,
                resolution,
                max_samples_per_class,
                trees,
                seed,
            } => {
                let chain = training_chain(TrainingGrid {
                    crs: training_crs.0.clone(),
                    origin_x: 0.0,
                    origin_y: 0.0,
                    resolution: *resolution,
                })?;
                let training = classifier::ClassifierTraining {
                    labels,
                    property,
                    crs: training_crs.0.clone(),
                    max_samples_per_class: *max_samples_per_class,
                    trees: *trees,
                    seed: *seed,
                };
                let trained = classifier::train_classifier(&chain, &training)?;
                add_trained(graph, node, &chain, trained)
            }
            OpConfig::PrincipalComponents {
                crs: training_crs,
                region,
                resolution,
                components,
            } => {
                let region = region_bbox(*region);
                let chain = training_chain(TrainingGrid::of_region(
                    &training_crs.0,
                    region,
                    *resolution,
                ))?;
                let trained = pca::train_pca(&chain, region, *components)?;
                add_trained(graph, node, &chain, trained)
            }
            OpConfig::KMeans {
                crs: training_crs,
                region,
                resolution,
                clusters,
                max_samples,
                seed,
            } => {
                let region = region_bbox(*region);
                let chain = training_chain(TrainingGrid::of_region(
                    &training_crs.0,
                    region,
                    *resolution,
                ))?;
                let training = kmeans::KMeansTraining {
                    region,
                    clusters: *clusters,
                    max_samples: *max_samples,
                    seed: *seed,
                };
                let trained = kmeans::train_kmeans_classifier(&chain, &training)?;
                add_trained(graph, node, &chain, trained)
            }
            OpConfig::TasseledCap { reflectance } => graph.add_transform(
                node,
                Box::new(TasseledCapBands {
                    reflectance: *reflectance,
                }),
            ),
            OpConfig::PlantWaterUse { date, weather } => {
                let water_use = PlantWaterUse::new(*weather, date).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(water_use))
            }
            OpConfig::WaterMap(training) | OpConfig::AutomaticThreshold(training) => {
                let region = region_bbox(training.region);
                let chain = training_chain(TrainingGrid::of_region(
                    &training.crs.0,
                    region,
                    training.resolution,
                ))?;
                let splits = match op {
                    OpConfig::WaterMap(_) => threshold::SplitCellsInto::WaterAndLand,
                    _ => threshold::SplitCellsInto::TwoGroups,
                };
                let trained = threshold::find_threshold(&chain, region, splits)?;
                eprintln!("layer {}: {}", chain.layer_name, trained.report);
                graph.add_transform(node, Box::new(at_threshold(trained.element.threshold)))
            }
            OpConfig::TopographicCorrection {
                dem,
                classes,
                sun_zenith,
                sun_azimuth,
                crs: training_crs,
                region,
                resolution,
            } => {
                let sun = match (sun_zenith, sun_azimuth) {
                    (Some(zenith), Some(azimuth)) => SunPosition {
                        zenith_degrees: *zenith,
                        azimuth_degrees: *azimuth,
                    },
                    _ => scene_sun_position(graph, node)?,
                };
                let classes = classes.as_deref();
                let region = region_bbox(*region);
                let (mut training_graph, image, layer_name) = training_image()?;
                let shaded =
                    add_sun_incidence(&mut training_graph, image, dem, classes, sun, files)?;
                let grid = TrainingGrid::of_region(&training_crs.0, region, *resolution);
                let chain =
                    TrainingChain::new(training_graph, shaded.node, layer_name, grid, files)?;
                let training = TopographicTraining {
                    image_bands: shaded.image_bands,
                    region,
                    sun,
                };
                let trained = train_topographic_correction(&chain, &training)?;
                let shaded = add_sun_incidence(graph, node, dem, classes, sun, files)?;
                add_trained(graph, shaded.node, &chain, trained)
            }
            #[cfg(feature = "onnx")]
            OpConfig::Onnx(onnx) => add_onnx(graph, onnx, &[node])?,
            #[cfg(not(feature = "onnx"))]
            OpConfig::Onnx(_) => return Err(config::ONNX_NOT_BUILT.into()),
            OpConfig::Hillshade { azimuth, altitude } => {
                graph.add_transform(node, Box::new(Hillshade::new(*azimuth, *altitude)))
            }
            OpConfig::Bandmath { expr, .. } => {
                let math = BandMath::new(expr).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(math))
            }
            OpConfig::Trend { dates } => {
                let trend = BandTrend::new(dates).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(trend))
            }
            OpConfig::Slope { unit } => graph.add_transform(node, Box::new(Slope::new(*unit))),
            OpConfig::Aspect => graph.add_transform(node, Box::new(Aspect::default())),
            OpConfig::Ruggedness { algorithm } => graph.add_transform(
                node,
                Box::new(TerrainIndexBand::new(TerrainIndex::Ruggedness(*algorithm))),
            ),
            OpConfig::TopographicPosition => graph.add_transform(
                node,
                Box::new(TerrainIndexBand::new(TerrainIndex::TopographicPosition)),
            ),
            OpConfig::Roughness => graph.add_transform(
                node,
                Box::new(TerrainIndexBand::new(TerrainIndex::Roughness)),
            ),
            OpConfig::Focal { op, radius } => {
                graph.add_transform(node, Box::new(Focal::new((*op).into(), *radius)))
            }
            OpConfig::Despeckle(despeckle) => {
                let (filter, radius) = match *despeckle {
                    DespeckleConfig::Lee { radius, looks } => {
                        (DespeckleFilter::Lee { looks }, radius)
                    }
                    DespeckleConfig::Kuan { radius, looks } => {
                        (DespeckleFilter::Kuan { looks }, radius)
                    }
                    DespeckleConfig::Frost { radius, deramp } => {
                        (DespeckleFilter::Frost { deramp }, radius)
                    }
                    DespeckleConfig::GammaMap { radius, looks } => {
                        (DespeckleFilter::GammaMap { looks }, radius)
                    }
                };
                let despeckle = Despeckle::new(filter, radius).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(despeckle))
            }
            OpConfig::ProfileCurvature { distance_metres } => {
                add_curvature(graph, node, Curvature::Profile, *distance_metres)
            }
            OpConfig::TangentialCurvature { distance_metres } => {
                add_curvature(graph, node, Curvature::Tangential, *distance_metres)
            }
            OpConfig::ForestFragmentation {
                forest_classes,
                radius,
            } => {
                let element = ForestFragmentation::new(forest_classes.clone(), *radius);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::Geomorphon {
                search_metres,
                flatness_degrees,
            } => {
                let geomorphon = Geomorphon::new(*search_metres, *flatness_degrees)
                    .map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(geomorphon))
            }
            OpConfig::SmoothTerrain {
                strength,
                largest_change_metres,
            } => {
                let smooth_terrain = SmoothTerrain::new(*strength, *largest_change_metres)
                    .map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(smooth_terrain))
            }
            OpConfig::SlopePosition {
                distance_metres,
                flatness_degrees,
            } => add_terrain_position(
                graph,
                node,
                TerrainPosition::SlopePosition {
                    distance_metres: *distance_metres,
                    flatness_degrees: *flatness_degrees,
                },
            )?,
            OpConfig::LargestDeviation {
                smallest_distance_metres,
                largest_distance_metres,
            } => add_terrain_position(
                graph,
                node,
                TerrainPosition::LargestDeviation {
                    smallest_distance_metres: *smallest_distance_metres,
                    largest_distance_metres: *largest_distance_metres,
                },
            )?,
            OpConfig::HeightPercentile { distance_metres } => add_terrain_position(
                graph,
                node,
                TerrainPosition::HeightPercentile {
                    distance_metres: *distance_metres,
                },
            )?,
            OpConfig::MeanShift { radius, range } => {
                let mean_shift = MeanShift::new(*radius, *range).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(mean_shift))
            }
            OpConfig::Texture {
                min,
                max,
                bins,
                radius,
                offset,
            } => {
                let texture =
                    Texture::new(*min, *max, *bins, *radius, *offset).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(texture))
            }
            OpConfig::Mask { band, valid_values } => graph.add_transform(
                node,
                Box::new(QualityMask::new(*band, valid_values.clone())),
            ),
            OpConfig::Reclassify { classes } => {
                let ranges = classes.iter().map(|c| (c.min, c.max, c.value)).collect();
                let algebra = MapAlgebra::new(AlgebraOp::Reclassify(ranges));
                graph.add_transform(node, Box::new(algebra))
            }
            OpConfig::Unary { op } => {
                let algebra = MapAlgebra::new(AlgebraOp::Unary((*op).into()));
                graph.add_transform(node, Box::new(algebra))
            }
            OpConfig::Cast { dtype, nodata } => {
                let to = config::cast_dtype(dtype, *nodata)?;
                graph.add_transform(node, Box::new(Cast::new(BandDtypes::from(to))))
            }
            OpConfig::ClipRaster { cutline, nodata } => {
                let cutline_layer = config::cutline_layer(files.layer_file, cutline)?;
                let polygons = add_layer_chain(graph, cutline_layer, files)
                    .map_err(|e| format!("cutline layer {cutline}: {e}"))?;
                graph.add_fanin(&[node, polygons.node], Box::new(ClipRaster::new(*nodata)))
            }
            OpConfig::CarveLines {
                lines,
                width_property,
                least_width_metres,
                extra_depth_metres,
            } => {
                let region = region_of("carve_lines")?;
                let shapes = ValuedShapes::of_file(lines, width_property.as_deref())?;
                let lines = wide_lines(&shapes, crs, *least_width_metres)?;
                shapes.check_two_ends()?;
                let element = CarveLines::new(crs.clone(), region, lines, *extra_depth_metres);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::RaiseWalls {
                lines,
                width_property,
                least_width_metres,
                top_metres,
                top_measured_from,
            } => {
                let region = region_of("raise_walls")?;
                let lines = ValuedShapes::of_file(lines, width_property.as_deref())?;
                let lines = wide_lines(&lines, crs, *least_width_metres)?;
                let crest = top_measured_from.crest(*top_metres);
                let element = RaiseWalls::new(crs.clone(), region, lines, crest);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::BlockedCrossings {
                roads,
                road_property,
                streams,
                stream_property,
                road_width_metres,
                least_dam_metres,
            } => {
                let numbered = |path: &Path, property: &Option<String>| {
                    let lines = ValuedShapes::of_file(path, property.as_deref())?;
                    numbered_lines(&lines, crs)
                };
                let settings = BlockedCrossingsSettings {
                    crs: crs.clone(),
                    region: region_of("blocked_crossings")?,
                    roads: numbered(roads, road_property)?,
                    streams: numbered(streams, stream_property)?,
                    road_width_metres: *road_width_metres,
                    least_height: *least_dam_metres,
                };
                graph.add_transform(node, Box::new(BlockedCrossings::new(settings)))
            }
            OpConfig::Rasterize { burn } => {
                graph.add_transform(node, Box::new(Rasterize { burn: burn.into() }))
            }
            OpConfig::Convolve {
                kernel,
                scales,
                offsets,
            } => {
                let to_tensor = ToTensor {
                    scales: scales.clone(),
                    offsets: offsets.clone(),
                };
                let tensor = graph.add_transform(node, Box::new(to_tensor));
                let convolved =
                    graph.add_transform(tensor, Box::new(TensorConv { kernel: *kernel }));
                graph.add_transform(convolved, Box::new(ToRaster))
            }
            OpConfig::VecFilter { where_clause } => {
                let filter = VecFilter::new(where_clause).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(filter))
            }
            OpConfig::VecSchema {
                select,
                drop,
                rename,
                add,
            } => graph.add_transform(
                node,
                Box::new(VecSchema {
                    select: select.clone(),
                    drop: drop.clone(),
                    rename: rename.clone(),
                    add: add.clone(),
                }),
            ),
            OpConfig::VecExpression { expressions } => {
                let columns = expressions
                    .iter()
                    .map(|(column, text)| (column.clone(), Expression::parse(text)))
                    .collect();
                let expression = VecExpression::new(columns).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(expression))
            }
            OpConfig::VecClip { boundary } => {
                let boundary = config::read_boundary(boundary)?;
                graph.add_transform(node, Box::new(VecClip { boundary }))
            }
            OpConfig::Idw {
                power,
                radius_px,
                min_points,
            } => {
                let default = IdwGrid::default();
                let idw = IdwGrid {
                    power: power.unwrap_or(default.power),
                    radius_px: radius_px.unwrap_or(default.radius_px),
                    min_points: min_points.unwrap_or(default.min_points),
                };
                graph.add_transform(node, Box::new(idw))
            }
            OpConfig::Spline {
                tension,
                smoothing,
                resolution,
            } => graph.add_transform(
                node,
                Box::new(config::spline_element(*tension, *smoothing, *resolution)?),
            ),
            OpConfig::Grid(grid) => graph.add_transform(node, config::grid_element(*grid)?),
            OpConfig::Contours { interval, base } => {
                graph.add_transform(node, Box::new(Contours::new(*interval, *base)))
            }
            OpConfig::HeightsFromContours { property } => {
                let region = region_of("heights_from_contours")?;
                let resolution = work_area.expect("region_of needs one").resolution;
                let element =
                    HeightsFromContours::new(property.clone(), crs.clone(), region, resolution)
                        .map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::Polygonize => graph.add_transform(node, Box::new(Polygonize::default())),
            OpConfig::Viewshed {
                observer,
                height,
                radius,
            } => {
                let observer = projected_point(crs, *observer, "viewshed observer")?;
                let observer = Observer {
                    x: observer.x,
                    y: observer.y,
                    height: *height,
                };
                let viewshed = Viewshed::new(observer, *radius);
                let viewshed = match region {
                    Some(region) => viewshed.within(region),
                    None => viewshed,
                };
                graph.add_transform(node, Box::new(viewshed))
            }
            OpConfig::FlowDirection { depressions } => {
                let element = FlowDirection::new(crs.clone(), region_of("flow_direction")?)
                    .with_depressions(*depressions);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::FlowAccumulation {
                depressions,
                partition,
            } => {
                let element = FlowAccumulation::new(crs.clone(), region_of("flow_accumulation")?)
                    .with_depressions(*depressions)
                    .with_partition(*partition);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::Watershed { depressions } => {
                let element = Watershed::new(crs.clone(), region_of("watershed")?)
                    .with_depressions(*depressions);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::StreamOrder {
                depressions,
                threshold,
            } => {
                let element = StreamOrder::new(crs.clone(), region_of("stream_order")?, *threshold)
                    .with_depressions(*depressions);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::HeightAboveDrainage { threshold } => {
                let element = HeightAboveDrainage::new(
                    crs.clone(),
                    region_of("height_above_drainage")?,
                    *threshold,
                );
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::StreamLines { threshold } => {
                let settings = stream_settings(crs, region_of("stream_lines")?, *threshold);
                graph.add_transform(node, Box::new(StreamLines::new(settings)))
            }
            OpConfig::StreamBasins { threshold } => {
                let settings = stream_settings(crs, region_of("stream_basins")?, *threshold);
                graph.add_transform(node, Box::new(StreamBasins::new(settings)))
            }
            OpConfig::RaindropPath { start, ends_at } => {
                let settings = RaindropSettings {
                    crs: crs.clone(),
                    region: region_of("raindrop_path")?,
                    start: projected_point(crs, *start, "raindrop_path start")?,
                    ends_at: *ends_at,
                };
                graph.add_transform(node, Box::new(RaindropPath::new(settings)))
            }
            OpConfig::BasinReport {
                outlet,
                snap_metres,
                threshold,
                storm_depth_mm,
                curve_number,
            } => {
                let storm = match (*storm_depth_mm, *curve_number) {
                    (Some(rain_mm), Some(curve_number)) => Some(DesignStorm {
                        rain_mm,
                        curve_number,
                    }),
                    (None, None) => None,
                    _ => {
                        return Err(
                            "the runoff of a basin needs both its rain and its curve number, storm_depth_mm and curve_number"
                                .into(),
                        );
                    }
                };
                let settings = BasinReportSettings {
                    crs: crs.clone(),
                    region: region_of("basin_report")?,
                    outlet: projected_point(crs, *outlet, "basin_report outlet")?,
                    snap_metres: *snap_metres,
                    stream_square_metres: *threshold,
                    storm,
                };
                graph.add_transform(node, Box::new(BasinReport::new(settings)))
            }
            OpConfig::WaterHollows {
                smallest_cubic_metres,
            } => {
                let search = HollowSearch {
                    crs: crs.clone(),
                    region: region_of("water_hollows")?,
                    smallest_cubic_metres: *smallest_cubic_metres,
                };
                graph.add_transform(node, Box::new(WaterHollows::new(search)))
            }
            OpConfig::HollowDepth {
                smallest_cubic_metres,
            } => {
                let search = HollowSearch {
                    crs: crs.clone(),
                    region: region_of("hollow_depth")?,
                    smallest_cubic_metres: *smallest_cubic_metres,
                };
                graph.add_transform(node, Box::new(HollowDepth::new(search)))
            }
            OpConfig::CurveNumberRunoff {
                storm_depth_mm,
                curve_numbers,
            } => {
                let is_curve_number = |value: f64| value > 0.0 && value <= 100.0;
                if let Some(ClassValue { class, value }) =
                    curve_numbers.iter().find(|row| !is_curve_number(row.value))
                {
                    return Err(format!(
                        "class {class} has the curve number {value}, and they go from above 0 to 100"
                    ));
                }
                let node = graph.add_transform(node, Box::new(class_values(curve_numbers)));
                graph.add_transform(node, Box::new(CurveNumberRunoff::new(*storm_depth_mm)))
            }
            OpConfig::ClassValues { values } => {
                graph.add_transform(node, Box::new(class_values(values)))
            }
            OpConfig::BestAreas {
                smallest_square_metres,
                lowest_score,
                total_square_metres,
            } => {
                let goal = match (*lowest_score, *total_square_metres) {
                    (Some(lowest), None) => BestAreasGoal::LowestScore(lowest),
                    (None, Some(total)) => BestAreasGoal::TotalSquareMetres(total),
                    _ => {
                        return Err(
                            "best_areas takes either the lowest score or the total area, one of the two: lowest_score or total_square_metres"
                                .into(),
                        );
                    }
                };
                let region = region_of("best_areas")?;
                let element = BestAreas::new(crs.clone(), region, *smallest_square_metres, goal);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::Suitability(tables) => graph.add_transform(node, Box::new(tables.element()?)),
            OpConfig::FloodDepth {
                water_level,
                starting_points,
            } => {
                let points = starting_points
                    .iter()
                    .map(|point| projected_point(crs, *point, "flood_depth starting point"))
                    .collect::<Result<_, _>>()?;
                let element = FloodDepth::new(*water_level, points, region);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::CumulativeCost { starts } => {
                let region = region_of("cumulative_cost")?;
                let search = least_cost_search(crs, region, starts, TravelCost::PerCrsUnit)?;
                graph.add_transform(node, Box::new(CumulativeCost::new(search)))
            }
            OpConfig::WalkingTime { starts } => {
                let region = region_of("walking_time")?;
                let search = least_cost_search(crs, region, starts, TravelCost::WalkingTime)?;
                graph.add_transform(node, Box::new(CumulativeCost::new(search)))
            }
            OpConfig::LeastCostPath {
                starts,
                destination,
                minimize,
            } => {
                let region = region_of("least_cost_path")?;
                let search = least_cost_search(crs, region, starts, (*minimize).into())?;
                let destination = projected_point(crs, *destination, "destination")?;
                graph.add_transform(node, Box::new(LeastCostPath::new(search, destination)))
            }
            OpConfig::FireSpreadRate { fuel, conditions } => {
                add_fire_over(graph, node, fuel, conditions, &FireResult::SpreadRate)?
            }
            OpConfig::FireArrivalTime {
                fuel,
                start,
                hours,
                conditions,
            } => {
                let result = FireResult::ArrivalTime {
                    start: start.clone(),
                    hours: *hours,
                };
                add_fire_over(graph, node, fuel, conditions, &result)?
            }
            OpConfig::FirePath {
                fuel,
                start,
                destination,
                conditions,
            } => {
                let result = FireResult::Path {
                    start: start.clone(),
                    destination: *destination,
                };
                add_fire_over(graph, node, fuel, conditions, &result)?
            }
            OpConfig::ValleyFlatness => {
                let element = ValleyFlatness::new(crs.clone(), region_of("valley_flatness")?);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::LsFactor {
                longest_slope_metres,
            } => {
                let element =
                    LsFactor::new(crs.clone(), region_of("ls_factor")?, *longest_slope_metres);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::WetnessIndex => {
                let element = WetnessIndex::new(crs.clone(), region_of("wetness_index")?);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::LandslideRain {
                soil_depth_metres,
                soil_kilograms_per_cubic_metre,
                friction_angle_degrees,
                cohesion_kilopascals,
                conductivity_metres_per_day,
            } => {
                let soil = HillsideSoil {
                    depth_metres: *soil_depth_metres,
                    kilograms_per_cubic_metre: *soil_kilograms_per_cubic_metre,
                    friction_angle_degrees: *friction_angle_degrees,
                    cohesion_pascals: cohesion_kilopascals * 1000.0,
                    conductivity_metres_per_day: *conductivity_metres_per_day,
                };
                let element = LandslideRain::new(crs.clone(), region_of("landslide_rain")?, soil);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::HorizonReport { point, date } => {
                let settings = HorizonReportSettings {
                    crs: crs.clone(),
                    region: region_of("horizon_report")?,
                    point: projected_point(crs, *point, "horizon_report point")?,
                    date: date.clone(),
                };
                graph.add_transform(node, Box::new(HorizonReport::new(settings)))
            }
            OpConfig::SolarEnergy {
                date,
                linke_turbidity,
                albedo,
                output,
            } => {
                let sky = ClearSky {
                    linke_turbidity: *linke_turbidity,
                    albedo: *albedo,
                };
                let element = SolarEnergy::new(
                    crs.clone(),
                    region_of("solar_energy")?,
                    date.clone(),
                    sky,
                    *output,
                );
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::SolarEnergyOfPeriod {
                first_date,
                last_date,
                linke_turbidity,
                albedo,
            } => {
                let sky = ClearSky {
                    linke_turbidity: *linke_turbidity,
                    albedo: *albedo,
                };
                let element = SolarEnergyOfPeriod::new(
                    crs.clone(),
                    region_of("solar_energy_of_period")?,
                    first_date.clone()..=last_date.clone(),
                    sky,
                );
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::Runoff {
                rainfall_mm_per_hour,
                infiltration_mm_per_hour,
                duration_minutes,
                roughness,
            } => {
                let metres_per_second = |mm_per_hour: f64| mm_per_hour / 1000.0 / 3600.0;
                let storm = Storm {
                    rainfall_metres_per_second: metres_per_second(*rainfall_mm_per_hour),
                    infiltration_metres_per_second: metres_per_second(*infiltration_mm_per_hour),
                    duration_seconds: duration_minutes * 60.0,
                    manning_roughness: *roughness,
                };
                let element = Runoff::new(crs.clone(), region_of("runoff")?, storm);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::GroundwaterLevel(water) => {
                let region = region_of("groundwater_level")?;
                let work_area = work_area.expect("region_of found it");
                water.add_to(graph, node, work_area, region)?
            }
            OpConfig::GroundwaterPollution(pollution) => {
                let region = region_of("groundwater_pollution")?;
                let work_area = work_area.expect("region_of found it");
                pollution.add_to(graph, node, work_area, region)?
            }
            OpConfig::FillNodata {
                maximum_distance,
                smoothing_iterations,
            } => graph.add_transform(
                node,
                Box::new(FillNodata::new(*maximum_distance, *smoothing_iterations)),
            ),
            OpConfig::Sieve {
                threshold,
                connectedness,
            } => graph.add_transform(
                node,
                Box::new(Sieve::new(*threshold, (*connectedness).into(), region)),
            ),
            OpConfig::Patches {
                connectedness,
                smallest_drawn_square_metres,
            } => {
                let settings = PatchSettings {
                    connectedness: (*connectedness).into(),
                    smallest_drawn_square_metres: *smallest_drawn_square_metres,
                    most_points: MOST_PATCH_POINTS,
                };
                let element = Patches::new(crs.clone(), region_of("patches")?, settings);
                graph.add_transform(node, Box::new(element))
            }
            OpConfig::Proximity {
                values,
                distance_units,
                maximum_distance,
                nodata,
                use_input_nodata,
                fixed_buffer_value,
            } => {
                let options = ProximityOptions {
                    target_values: values.clone(),
                    distance_units: (*distance_units).into(),
                    maximum_distance: *maximum_distance,
                    nodata: *nodata,
                    use_input_nodata: *use_input_nodata,
                    fixed_buffer_value: *fixed_buffer_value,
                };
                graph.add_transform(node, Box::new(Proximity::new(options, region)))
            }
            OpConfig::ColorRelief {
                color_file,
                selection,
                range,
            } => {
                let relief = config::color_relief(color_file, *selection, *range)?;
                graph.add_transform(node, Box::new(relief))
            }
        };
        if let Some(work_area) = work_area
            && config::grids_points(op)
        {
            node = add_work_area(graph, node, work_area);
        }
    }
    Ok(node)
}

/// what `/layers` publishes about a fan-in layer: no collection of its
/// own, and the time fields of the first input that has any
fn composite_info(name: &str, inputs: Vec<LayerInfo>) -> LayerInfo {
    let timed = inputs
        .into_iter()
        .find(|i| i.default_datetime.is_some() || i.temporal_extent.is_some());
    LayerInfo {
        name: name.to_string(),
        source: "composite",
        collection: None,
        default_datetime: timed.as_ref().and_then(|i| i.default_datetime.clone()),
        temporal_extent: timed.and_then(|i| i.temporal_extent),
    }
}

fn step_extent(steps: &[i64]) -> Option<TemporalExtent> {
    steps
        .iter()
        .min()
        .zip(steps.iter().max())
        .map(|(start, end)| TemporalExtent {
            start: Some(format_rfc3339(*start)),
            end: Some(format_rfc3339(*end)),
        })
}

fn open_cog_file(
    path: &Path,
    value_kind: ValueKind,
    nodata: Option<f64>,
) -> Result<Box<dyn Source>, String> {
    CogSrc::open_file_cells(path, value_kind, nodata)
        .and_then(StoredRaster::on_square_grid)
        .map_err(|e| format!("{}: {e}", path.display()))
}

fn opened_cog(source: Box<dyn Source>) -> OpenedSource {
    OpenedSource {
        extent: source.extent().expect("cog sources have an extent"),
        source,
    }
}

fn open_vector_tiles(
    name: String,
    format: VectorTileFormat,
    tiles: &config::VectorTileConfig,
) -> Result<(Box<dyn Source>, LayerInfo), String> {
    let src = VectorTileSrc::open(&tiles.path, format, tiles.layer.as_deref())
        .map_err(|e| e.to_string())?;
    let kind = match format {
        VectorTileFormat::Mvt => "mvt",
        VectorTileFormat::Mbtiles => "mbtiles",
        VectorTileFormat::Pmtiles => "pmtiles",
    };
    Ok((
        Box::new(src),
        LayerInfo {
            name,
            source: kind,
            collection: None,
            default_datetime: None,
            temporal_extent: None,
        },
    ))
}

fn open_raster_file(
    name: String,
    format: RasterFileFormat,
    file: &config::RasterFileConfig,
) -> Result<(Box<dyn Source>, LayerInfo), String> {
    let crs = file.crs.as_ref().map(|crs| crs.0.clone());
    let src = RasterFileSrc::open_cells(&file.path, format, crs, ValueKind::from(file.value_kind))
        .and_then(StoredRaster::on_square_grid)
        .map_err(|e| e.to_string())?;
    let kind = match format {
        RasterFileFormat::Aaigrid => "aaigrid",
        RasterFileFormat::Xyz => "xyz",
        RasterFileFormat::Envi => "envi",
        RasterFileFormat::Hfa => "hfa",
        RasterFileFormat::Srtmhgt => "srtmhgt",
        RasterFileFormat::Ehdr => "ehdr",
    };
    Ok((
        src,
        LayerInfo {
            name,
            source: kind,
            collection: None,
            default_datetime: None,
            temporal_extent: None,
        },
    ))
}

fn add_source_node(
    graph: &mut Graph,
    layer: &LayerConfig,
    source: &SourceConfig,
    ops: &[OpConfig],
    files: ChainFiles<'_>,
) -> Result<(NodeId, Crs, LayerInfo), String> {
    if let Some(scene) = source.sensor_scene()? {
        let ortho = scene.ortho;
        let location = scene.product.to_string();
        let source = match scene.product {
            SceneProduct::GeoTiff(_) => "cog",
            SceneProduct::Dimap(_) => "dimap",
            SceneProduct::Til(_) => "til",
            SceneProduct::Sentinel1(_) => "sentinel1",
        };
        let options = SensorSceneOptions {
            product: scene.product,
            value_kinds: ValueKind::from(scene.value_kind).into(),
            nodata: scene.nodata,
            continuous_kernel: match ortho.resampling {
                Some(OrthoResamplingConfig::Bilinear) | None => Kernel::Bilinear,
                Some(OrthoResamplingConfig::Cubic) => Kernel::Cubic,
            },
            toa_reflectance: scene.toa_reflectance,
            crs: match &ortho.crs {
                Some(crs) => Crs::parse(crs).map_err(|e| e.to_string())?,
                None => Crs::wgs84(),
            },
            grid: ortho
                .resolution
                .map_or(SceneGrid::Suggested, SceneGrid::Resolution),
        };
        let crs = options.crs.clone();
        let node = add_sensor_scene(graph, options, ortho, files)
            .map_err(|e| format!("{location}: {e}"))?;
        let info = LayerInfo {
            name: layer.name.clone(),
            source,
            collection: None,
            default_datetime: None,
            temporal_extent: None,
        };
        return Ok(match &layer.work_area {
            Some(area) => (add_work_area(graph, node, area), area.crs.0.clone(), info),
            None => (node, crs, info),
        });
    }
    let (source, info) = open_source(&layer.name, source)?;
    let caps = source_caps(source.as_ref())?;
    let Some(area) = &layer.work_area else {
        return Ok((graph.add_source(source), caps.crs().clone(), info));
    };
    // resampling turns infinite cells into nodata, so a source on the grid keeps its cells
    let keeps_cells = has_the_cells_of(area, source.as_ref(), caps.crs());
    let node = graph.add_source(source);
    let node = match caps {
        // points get cells from the op that grids them
        Caps::PointCloud(_) => node,
        Caps::Vector(_) if ops.iter().any(config::grids_contours) => node,
        _ if keeps_cells => node,
        _ => add_work_area(graph, node, area),
    };
    Ok((node, area.crs.0.clone(), info))
}

fn add_sensor_scene(
    graph: &mut Graph,
    scene: SensorSceneOptions,
    ortho: &OrthoConfig,
    files: ChainFiles<'_>,
) -> Result<NodeId, String> {
    let (Some(dem), Some(dem_crs)) = (&ortho.dem, &ortho.dem_crs) else {
        let source = SensorSource::open(scene, ortho.height).map_err(|e| e.to_string())?;
        return Ok(graph.add_source(Box::new(source)));
    };
    let dem_layer = config::dem_layer(files.layer_file, dem)?;
    let LayerShape::Single(dem_config) = dem_layer.shape()? else {
        unreachable!("dem_layer refuses a dem layer that joins inputs")
    };
    let (dem_source, _) = open_source(dem, dem_config)?;
    let dem_source: Arc<dyn Source> = Arc::from(dem_source);
    let options = DemOptions {
        interpolation: match ortho.dem_interpolation {
            Some(DemInterpolationConfig::Near) => DemInterpolation::Near,
            Some(DemInterpolationConfig::Bilinear) | None => DemInterpolation::Bilinear,
            Some(DemInterpolationConfig::Cubic) => DemInterpolation::Cubic,
        },
        missing_value: ortho.dem_missing_value,
        height: ortho.height.unwrap_or(0.0),
        height_scale: ortho.height_scale.unwrap_or(1.0),
    };
    let dem_crs = Crs::parse_projicio(dem_crs).map_err(|e| e.to_string())?;
    let transform = SensorOrtho::open(scene, dem_source.as_ref(), &dem_crs, options)
        .map_err(|e| format!("over the dem layer {dem}: {e}"))?;
    let dem_node = graph.add_shared_source(dem_source);
    Ok(graph.add_transform(dem_node, Box::new(transform)))
}

fn open_source(layer: &str, source: &SourceConfig) -> Result<(Box<dyn Source>, LayerInfo), String> {
    let name = layer.to_string();
    match source {
        SourceConfig::Cog { rpc: Some(_), .. }
        | SourceConfig::Dimap { .. }
        | SourceConfig::Til { .. }
        | SourceConfig::Sentinel1 { .. } => {
            unreachable!("add_source_node opens sensor scenes")
        }
        SourceConfig::Cog {
            path,
            url,
            value_kind,
            nodata,
            poll_seconds,
            rpc: None,
        } => {
            let value_kind = ValueKind::from(*value_kind);
            let nodata = *nodata;
            let src: Box<dyn Source> = match (path.clone(), url.clone(), poll_seconds) {
                (Some(path), None, None) => open_cog_file(&path, value_kind, nodata)?,
                (None, Some(url), None) => CogSrc::open_url_cells(&url, value_kind, nodata)
                    .and_then(StoredRaster::on_square_grid)
                    .map_err(|e| format!("{url}: {e}"))?,
                (Some(path), None, Some(_)) => {
                    let watched = path.clone();
                    let live = LiveSource::open(
                        move || Ok(file_stamp(&watched)),
                        move || {
                            open_cog_file(&path, value_kind, nodata)
                                .map(opened_cog)
                                .map_err(geoplumb::Error::Source)
                        },
                    );
                    Box::new(live.map_err(|e| e.to_string())?)
                }
                (None, Some(url), Some(_)) => {
                    let watched = RemoteRange::new(&url).map_err(|e| e.to_string())?;
                    let live = LiveSource::open(
                        move || watched.version(),
                        move || {
                            CogSrc::open_url_cells(&url, value_kind, nodata)?
                                .on_square_grid()
                                .map(opened_cog)
                        },
                    );
                    Box::new(live.map_err(|e| e.to_string())?)
                }
                _ => return Err(config::COG_NEEDS_ONE_LOCATION.into()),
            };
            Ok((
                src,
                LayerInfo {
                    name,
                    source: "cog",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Geojson { path } => {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let in_file = |e: geoplumb::Error| format!("{}: {e}", path.display());
            let crs = geojson_crs(&text).map_err(in_file)?;
            let src = VecSrc::from_geojson(&text, crs).map_err(in_file)?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "geojson",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Gpkg { path, table, crs } => {
            let src = GpkgSrc::open(
                path,
                table.as_deref(),
                crs.as_ref().map(|crs| crs.0.clone()),
            )
            .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "gpkg",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        #[cfg(feature = "geoparquet")]
        SourceConfig::Geoparquet { path, url, crs } => {
            let crs = crs.as_ref().map(|crs| crs.0.clone());
            let src = match (path, url) {
                (Some(path), None) => GeoparquetSrc::open_path(path, crs),
                (None, Some(url)) => GeoparquetSrc::open_url(url, crs),
                _ => return Err(config::GEOPARQUET_NEEDS_ONE_LOCATION.into()),
            }
            .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "geoparquet",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        #[cfg(not(feature = "geoparquet"))]
        SourceConfig::Geoparquet { .. } => Err(config::GEOPARQUET_NOT_BUILT.into()),
        SourceConfig::Shapefile { path, crs } => {
            let src = VecSrc::from_shapefile(path, crs.as_ref().map(|crs| crs.0.clone()))
                .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "shapefile",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Filegdb { path, layer, crs } => {
            let src = VecSrc::from_filegdb(
                path,
                layer.as_deref(),
                crs.as_ref().map(|crs| crs.0.clone()),
            )
            .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "filegdb",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Flatgeobuf { path, url, crs } => {
            let crs = crs.as_ref().map(|crs| crs.0.clone());
            let src = match (path, url) {
                (Some(path), None) => FlatgeobufSrc::open_path(path, crs),
                (None, Some(url)) => FlatgeobufSrc::open_url(url, crs),
                _ => return Err(config::FLATGEOBUF_NEEDS_ONE_LOCATION.into()),
            }
            .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "flatgeobuf",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Esrijson { path, url, crs } => {
            let (read, source) = match (path, url) {
                (Some(path), None) => (read_esrijson(path), path.display().to_string()),
                (None, Some(url)) => (read_esrijson_url(url), url.clone()),
                _ => return Err(config::ESRIJSON_NEEDS_ONE_LOCATION.into()),
            };
            let read = read.map_err(|e| e.to_string())?;
            let crs = crs.as_ref().map(|crs| crs.0.clone());
            let src = VecSrc::from_esrijson(read, crs, &source).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "esrijson",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Kml { path, layer } => {
            let src = VecSrc::from_kml(path, layer.as_deref()).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "kml",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Osm { path, layer } => {
            let src = VecSrc::from_osm(path, *layer).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "osm",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Gpx { path, layer } => {
            let src = VecSrc::from_gpx(path, layer).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "gpx",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Gml { path, layer, crs } => {
            let src = VecSrc::from_gml(
                path,
                layer.as_deref(),
                crs.as_ref().map(|crs| crs.0.clone()),
            )
            .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "gml",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Sqlite { path, layer, crs } => {
            let src = VecSrc::from_sqlite(
                path,
                layer.as_deref(),
                crs.as_ref().map(|crs| crs.0.clone()),
            )
            .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "sqlite",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Mapinfo { path, crs } => {
            let src = VecSrc::from_mapinfo(path, crs.as_ref().map(|crs| crs.0.clone()))
                .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "mapinfo",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Dxf { path, crs } => {
            let drawing = read_dxf(path).map_err(|e| e.to_string())?;
            if let Some(skipped) = drawing.skipped_text() {
                eprintln!("layer {name}: entities geoplumb does not read: {skipped}");
            }
            let src = VecSrc::from_dxf(drawing, crs.0.clone())
                .map_err(|e| format!("{}: {e}", path.display()))?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "dxf",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Csv { path, x, y, crs } => {
            let src = VecSrc::from_csv(path, x, y, crs.0.clone()).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "csv",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Las { path, crs } => {
            let file = std::fs::File::open(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let src = LasSrc::from_las(std::io::BufReader::new(file), crs.0.clone())
                .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "las",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Copc { path, url, crs } => {
            let crs = crs.as_ref().map(|crs| crs.0.clone());
            let src: Box<dyn Source> = match (path, url) {
                (Some(path), None) => {
                    Box::new(CopcSrc::open_path(path, crs).map_err(|e| e.to_string())?)
                }
                (None, Some(url)) => {
                    Box::new(CopcSrc::open_url(url, crs).map_err(|e| e.to_string())?)
                }
                _ => return Err(config::COPC_NEEDS_ONE_LOCATION.into()),
            };
            Ok((
                src,
                LayerInfo {
                    name,
                    source: "copc",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Netcdf {
            path,
            url,
            variable,
            crs,
            datetime,
            select,
            value_kind,
        } => {
            let file = match (path, url) {
                (Some(path), None) => NetcdfFile::Path(path.clone()),
                (None, Some(url)) => NetcdfFile::Url(url.clone()),
                _ => return Err(config::NETCDF_NEEDS_ONE_LOCATION.into()),
            };
            let layer = NetcdfLayer {
                variable: variable.clone(),
                select: select.clone(),
                crs: crs.as_ref().map(|crs| crs.0.clone()),
                datetime: datetime
                    .as_deref()
                    .map(TimeInterval::parse)
                    .transpose()
                    .map_err(|e| e.to_string())?,
                value_kind: (*value_kind).into(),
            };
            let stored = NetcdfSrc::open_cells(&file, &layer).map_err(|e| e.to_string())?;
            let temporal_extent = step_extent(&stored.cells.step_instants_ms());
            Ok((
                stored.on_square_grid().map_err(|e| e.to_string())?,
                LayerInfo {
                    name,
                    source: "netcdf",
                    collection: None,
                    default_datetime: datetime.clone(),
                    temporal_extent,
                },
            ))
        }
        SourceConfig::Zarr {
            path,
            url,
            array,
            x_coordinate,
            y_coordinate,
            crs,
            datetime,
            select,
            value_kind,
        } => {
            let store = match (path, url) {
                (Some(path), None) => ZarrStore::Path(path.clone()),
                (None, Some(url)) => ZarrStore::Url(url.clone()),
                _ => return Err(config::ZARR_NEEDS_ONE_LOCATION.into()),
            };
            let layer = ZarrLayer {
                array: array.clone(),
                x_coordinate: x_coordinate.clone(),
                y_coordinate: y_coordinate.clone(),
                select: select.clone(),
                crs: crs.as_ref().map(|crs| crs.0.clone()),
                datetime: datetime
                    .as_deref()
                    .map(TimeInterval::parse)
                    .transpose()
                    .map_err(|e| e.to_string())?,
                value_kind: (*value_kind).into(),
            };
            let stored = ZarrSrc::open_cells(&store, &layer).map_err(|e| e.to_string())?;
            let temporal_extent = step_extent(&stored.cells.step_instants_ms());
            Ok((
                stored.on_square_grid().map_err(|e| e.to_string())?,
                LayerInfo {
                    name,
                    source: "zarr",
                    collection: None,
                    default_datetime: datetime.clone(),
                    temporal_extent,
                },
            ))
        }
        SourceConfig::Vrt { path, value_kind } => {
            let src = VrtSrc::open_cells(path, ValueKind::from(*value_kind))
                .and_then(StoredRaster::on_square_grid)
                .map_err(|e| e.to_string())?;
            Ok((
                src,
                LayerInfo {
                    name,
                    source: "vrt",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Jp2 { path, value_kind } => {
            let src =
                Jp2Src::open(path, ValueKind::from(*value_kind)).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "jp2",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Sentinel2 { path, bands } => {
            let src = Sentinel2Src::open(path, bands).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "sentinel2",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::XyzTiles {
            url,
            max_zoom,
            bands,
        } => {
            let src = TileServiceSrc::xyz(url, *max_zoom, bands.unwrap_or(3))
                .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "xyz_tiles",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Wmts {
            url,
            layer,
            tile_matrix_set,
            style,
            bands,
        } => {
            let wmts = WmtsLayer {
                capabilities_url: url.clone(),
                layer: layer.clone(),
                tile_matrix_set: tile_matrix_set.clone(),
                style: style.clone(),
                bands: bands.unwrap_or(4),
            };
            let src = TileServiceSrc::wmts(&wmts).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "wmts",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Wms { url } => {
            let src = WmsSrc::open(url).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "wms",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::MbtilesRaster { path, bands } => {
            let src = TileServiceSrc::mbtiles(path, bands.unwrap_or(config::MBTILES_RASTER_BANDS))
                .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "mbtiles_raster",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Wcs {
            url,
            coverage,
            nodata,
            value_kind,
        } => {
            let src = WcsSrc::open_cells(&WcsCoverage {
                url: url.clone(),
                coverage: coverage.clone(),
                nodata: *nodata,
                value_kind: ValueKind::from(*value_kind),
            })
            .and_then(StoredRaster::on_square_grid)
            .map_err(|e| e.to_string())?;
            Ok((
                src,
                LayerInfo {
                    name,
                    source: "wcs",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Postgis {
            connection,
            table,
            sql,
            geometry_column,
            crs,
        } => {
            let query = match (table, sql) {
                (Some(table), None) => FeatureQuery::Table(table.clone()),
                (None, Some(sql)) => FeatureQuery::Sql(sql.clone()),
                _ => return Err(config::POSTGIS_NEEDS_ONE_QUERY.into()),
            };
            let src = PostgisSrc::open(&PostgisLayer {
                connection: connection.clone(),
                query,
                geometry_column: geometry_column.clone(),
                crs: crs.as_ref().map(|crs| crs.0.clone()),
            })
            .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "postgis",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::PostgisRaster {
            connection,
            table,
            column,
            value_kind,
        } => {
            let src = PostgisRasterSrc::open(
                connection,
                table,
                column.as_deref(),
                ValueKind::from(*value_kind),
            )
            .map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "postgis_raster",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Grib {
            path,
            message,
            value_kind,
        } => {
            let src = RasterSrc::from_grib_cells(path, *message, (*value_kind).into())
                .and_then(StoredRaster::on_square_grid)
                .map_err(|e| e.to_string())?;
            Ok((
                src,
                LayerInfo {
                    name,
                    source: "grib",
                    collection: None,
                    default_datetime: None,
                    temporal_extent: None,
                },
            ))
        }
        SourceConfig::Aaigrid(file) => open_raster_file(name, RasterFileFormat::Aaigrid, file),
        SourceConfig::Xyz(file) => open_raster_file(name, RasterFileFormat::Xyz, file),
        SourceConfig::Envi(file) => open_raster_file(name, RasterFileFormat::Envi, file),
        SourceConfig::Hfa(file) => open_raster_file(name, RasterFileFormat::Hfa, file),
        SourceConfig::Srtmhgt(file) => open_raster_file(name, RasterFileFormat::Srtmhgt, file),
        SourceConfig::Ehdr(file) => open_raster_file(name, RasterFileFormat::Ehdr, file),
        SourceConfig::Mvt(tiles) => open_vector_tiles(name, VectorTileFormat::Mvt, tiles),
        SourceConfig::Mbtiles(tiles) => open_vector_tiles(name, VectorTileFormat::Mbtiles, tiles),
        SourceConfig::Pmtiles(tiles) => open_vector_tiles(name, VectorTileFormat::Pmtiles, tiles),
        SourceConfig::Stac {
            api,
            collection,
            datetime,
            ..
        } => {
            let search = source.stac_search().expect("a stac source has a search");
            let src = StacSrc::open(&search).map_err(|e| e.to_string())?;
            Ok((
                Box::new(src),
                LayerInfo {
                    name,
                    source: "stac",
                    collection: Some(collection.clone()),
                    default_datetime: datetime.clone(),
                    temporal_extent: temporal_extent(api, collection),
                },
            ))
        }
    }
}

/// the collection's advertised temporal extent, so a client knows what
/// `t` can ask for. one short probe at startup, and `None` whenever the
/// api does not answer it: a layer that serves tiles should not fail
/// over a metadata nicety, and no request ever probes again
fn temporal_extent(api: &str, collection: &str) -> Option<TemporalExtent> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .ok()?;
    let text = client
        .get(format!("{api}/collections/{collection}"))
        .send()
        .and_then(|r| r.error_for_status())
        .and_then(|r| r.text())
        .ok()?;
    let body: serde_json::Value = serde_json::from_str(&text).ok()?;
    let interval = body["extent"]["temporal"]["interval"][0].as_array()?;
    let at = |i: usize| interval.get(i).and_then(|v| v.as_str()).map(str::to_string);
    Some(TemporalExtent {
        start: at(0),
        end: at(1),
    })
}

/// the `t` query parameter: an rfc 3339 `start/end` interval, absent
/// meaning the layer source's own configured time
pub fn parse_time(t: Option<&str>) -> Result<Option<TimeInterval>, String> {
    let Some(text) = t else { return Ok(None) };
    // the engine phrases its parse errors as source failures, which is
    // the wrong thing to tell someone who mistyped a query parameter
    TimeInterval::parse(text).map(Some).map_err(|e| match e {
        geoplumb::Error::Source(detail) => format!("bad t parameter: {detail}"),
        other => format!("bad t parameter: {other}"),
    })
}

struct ServerState {
    layers: Vec<Layer>,
    reductions: Arc<Semaphore>,
    exports: Arc<Semaphore>,
    export_dir: Option<PathBuf>,
}

pub fn router(layers: Vec<Layer>, export_dir: Option<PathBuf>) -> Router {
    let state = Arc::new(ServerState {
        layers,
        reductions: Arc::new(Semaphore::new(zonal::MAX_CONCURRENT_REDUCTIONS)),
        exports: Arc::new(Semaphore::new(export::MAX_CONCURRENT_EXPORTS)),
        export_dir,
    });
    Router::new()
        .route("/health", get(health))
        .route("/layers", get(list_layers))
        .route("/tiles/{layer}/{z}/{x}/{y}", get(tile))
        .route("/zonal/{layer}", post(zonal::statistics))
        .route("/zonal/{layer}/series", post(zonal::series))
        .route("/export/{layer}", get(export::cog))
        .with_state(state)
}

async fn health() -> axum::Json<serde_json::Value> {
    axum::Json(serde_json::json!({ "status": "ok" }))
}

#[derive(Serialize)]
struct ListedLayer {
    #[serde(flatten)]
    info: LayerInfo,
    kind: &'static str,
}

async fn list_layers(State(state): State<Arc<ServerState>>) -> axum::Json<Vec<ListedLayer>> {
    let listed = state.layers.iter().map(|l| ListedLayer {
        info: l.info.clone(),
        kind: match l.output {
            LayerOutput::Raster { .. } => "raster",
            LayerOutput::Vector => "vector",
        },
    });
    axum::Json(listed.collect())
}

#[derive(Deserialize)]
struct TileQuery {
    t: Option<String>,
}

#[derive(Clone, Copy)]
enum TileFormat {
    Png,
    GeoTiff,
    Mvt,
}

async fn tile(
    State(state): State<Arc<ServerState>>,
    UrlPath((name, z, x, y)): UrlPath<(String, u8, u32, String)>,
    Query(query): Query<TileQuery>,
) -> Response {
    let Some(layer) = state.layers.iter().find(|l| l.info.name == name) else {
        return (StatusCode::NOT_FOUND, format!("unknown layer {name}")).into_response();
    };
    let (row, format) = match (y.strip_suffix(".tif"), y.strip_suffix(".mvt")) {
        (Some(row), _) => (row, TileFormat::GeoTiff),
        (None, Some(row)) => (row, TileFormat::Mvt),
        (None, None) => (y.trim_end_matches(".png"), TileFormat::Png),
    };
    let Ok(y) = row.parse::<u32>() else {
        return bad_request(format!("tile y {y} is not a number"));
    };
    if z > MAX_ZOOM {
        return bad_request(format!("zoom {z} is past the {MAX_ZOOM} cap"));
    }
    let side = 1u32 << z;
    if x >= side || y >= side {
        return bad_request(format!("tile {x}/{y} is outside zoom {z}"));
    }
    let time = match parse_time(query.t.as_deref()) {
        Ok(time) => time,
        Err(e) => return bad_request(e),
    };
    let tile = XyzTile { z, x, y };
    match encode_tile(layer, tile, time, format).await {
        Ok((content_type, bytes)) => {
            ([(header::CONTENT_TYPE, content_type)], bytes).into_response()
        }
        Err(TileError::WrongFormat(message)) => bad_request(message),
        Err(TileError::Engine(e)) => engine_failure(&e),
    }
}

enum TileError {
    WrongFormat(String),
    Engine(geoplumb::Error),
}

async fn encode_tile(
    layer: &Layer,
    tile: XyzTile,
    time: Option<TimeInterval>,
    format: TileFormat,
) -> Result<(&'static str, Vec<u8>), TileError> {
    let name = &layer.info.name;
    let encoded = match (&layer.output, format) {
        (LayerOutput::Raster { png }, TileFormat::Png) => {
            render_tile_at(&layer.engine, layer.node, tile, time)
                .await
                .and_then(|chunk| match png {
                    PngEncoding::Gray { min, max } => {
                        geoplumb::encode::png_gray(&chunk, *min, *max)
                    }
                    PngEncoding::Ramp(relief) => geoplumb::encode::png_color_relief(&chunk, relief),
                    PngEncoding::Rgba => geoplumb::encode::png_rgba(&chunk),
                })
                .map(|bytes| ("image/png", bytes))
        }
        (LayerOutput::Raster { .. }, TileFormat::GeoTiff) => {
            render_tile_at(&layer.engine, layer.node, tile, time)
                .await
                .and_then(|chunk| {
                    geoplumb::encode::geotiff(&chunk, layer.engine.palette(layer.node))
                })
                .map(|bytes| ("image/tiff", bytes))
        }
        (LayerOutput::Vector, TileFormat::Mvt) => mvt::tile_layer(layer, tile, time)
            .await
            .map(|mvt_layer| (jung_mvt::MVT_MEDIA_TYPE, mvt::encoded_tile(mvt_layer, tile))),
        (LayerOutput::Raster { .. }, TileFormat::Mvt) => {
            return Err(TileError::WrongFormat(format!(
                "layer {name} is a raster layer, its tiles are .png or .tif"
            )));
        }
        (LayerOutput::Vector, TileFormat::Png | TileFormat::GeoTiff) => {
            return Err(TileError::WrongFormat(format!(
                "layer {name} is a vector layer, its tiles are .mvt"
            )));
        }
    };
    encoded.map_err(TileError::Engine)
}

fn bad_request(message: String) -> Response {
    (StatusCode::BAD_REQUEST, message).into_response()
}

fn engine_failure(error: &geoplumb::Error) -> Response {
    let status = match error {
        geoplumb::Error::RegionTooLarge { .. }
        | geoplumb::Error::CopyOnlyBands { .. }
        | geoplumb::Error::DryStartingPoint { .. }
        | geoplumb::Error::SearchTooLong { .. }
        | geoplumb::Error::SeveralDates { .. }
        | geoplumb::Error::RunoffTooLong { .. }
        | geoplumb::Error::SolarPeriodTooLarge { .. }
        | geoplumb::Error::TooManyPatchPoints { .. }
        | geoplumb::Error::TooManyPatches { .. }
        | geoplumb::Error::SunPosition(_)
        | geoplumb::Error::Weather(_)
        | geoplumb::Error::Reflectance(_)
        | geoplumb::Error::LeastCostInput(_)
        | geoplumb::Error::Groundwater(_)
        | geoplumb::Error::NoHorizon(_)
        | geoplumb::Error::FireInput(_)
        | geoplumb::Error::NoStreamAtOutlet(_)
        | geoplumb::Error::StreamInput(_)
        | geoplumb::Error::NoBestAreas(_)
        | geoplumb::Error::TooManyHollows { .. }
        | geoplumb::Error::NoWallAboveGround(_) => StatusCode::BAD_REQUEST,
        _ => StatusCode::INTERNAL_SERVER_ERROR,
    };
    (status, error.to_string()).into_response()
}
