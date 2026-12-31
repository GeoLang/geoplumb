use geoplumb::bands::RasterBands;
use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::chunk::RasterChunk;
use geoplumb::elements::vector::geometry_envelope;
use geoplumb::elements::{
    Burn, FixedLevelsAre, GroundwaterBand, GroundwaterCover, GroundwaterLevel, GroundwaterModel,
    GroundwaterPollution, PollutedGroundwater, PollutionModel, PollutionSource, PumpedWell,
    RasterSrc, Rasterize, StackedBands,
};
use geoplumb::export::ExportGrid;
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId};
use schemars::JsonSchema;
use serde::Deserialize;
use terrano_core::{BandedRaster, CellCounts, Groundwater, PollutantBudget, Raster, WaterBudget};
use topoi_core::geojson::FeatureGeometry;

use super::features::strips;
use super::graph_ops::{GraphOp, GraphOpInputs};
use super::other_rasters::RasterId;
use super::published::{ChainOp, OpAfterReading};
use super::report::ReportValue;
use super::shapes::{VALUE_PROPERTY, ValuedShapes};
use super::summary::RasterOpSummary;
use super::{CACHE_BYTES, SolvedChain};
use crate::config::WorkAreaConfig;

fn only_heights() -> Vec<GroundwaterBand> {
    vec![GroundwaterBand::Top]
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GroundwaterConfig {
    // of the raster, a band is used where it has a value and the setting with its name elsewhere
    #[serde(default = "only_heights")]
    bands: Vec<GroundwaterBand>,
    // geojson geometries in longitude and latitude
    fixed_levels: ValuedShapes,
    #[serde(default)]
    fixed_levels_are: FixedLevelsAre,
    #[serde(default)]
    cover: GroundwaterCover,
    thickness_metres: f64,
    conductivity_metres_per_day: f64,
    recharge_mm_per_year: f64,
    // the value of a well is the water pumped out in cubic metres a day
    wells: Option<ValuedShapes>,
    pumping_days: Option<f64>,
    storage: Option<f64>,
}

impl GroundwaterConfig {
    pub(crate) fn add_to(
        &self,
        graph: &mut Graph,
        raster: NodeId,
        work_area: &WorkAreaConfig,
        region: Bbox,
    ) -> Result<NodeId, String> {
        let inputs = self.add_inputs(graph, raster, work_area, None)?;
        let model = self.model(&work_area.crs.0, region)?;
        Ok(graph.add_transform(inputs, Box::new(GroundwaterLevel::new(model))))
    }

    fn model(&self, crs: &Crs, region: Bbox) -> Result<GroundwaterModel, String> {
        let mut bands = self.bands.clone();
        bands.push(GroundwaterBand::FixedLevel);
        let model = GroundwaterModel {
            crs: crs.clone(),
            region,
            cover: self.cover,
            bands,
            thickness_metres: self.thickness_metres,
            conductivity_metres_per_day: self.conductivity_metres_per_day,
            recharge_mm_per_year: self.recharge_mm_per_year,
            storage: self.storage,
            fixed_levels_are: self.fixed_levels_are,
            wells: self.pumped_wells(crs)?,
            pumping_days: self.pumping_days,
        };
        model.check().map_err(|e| e.to_string())?;
        Ok(model)
    }

    fn add_inputs(
        &self,
        graph: &mut Graph,
        raster: NodeId,
        work_area: &WorkAreaConfig,
        pollutant: Option<&ValuedShapes>,
    ) -> Result<NodeId, String> {
        let mut nodes = vec![raster];
        // a level is that of one river, not the mean of two
        let mut kinds = vec![ValueKind::Continuous; self.bands.len()];
        for ValuedShapes(shapes) in [Some(&self.fixed_levels), pollutant].into_iter().flatten() {
            let shapes = graph.add_source(Box::new(shapes.source(work_area)?));
            let burn = Burn::Property(VALUE_PROPERTY.to_string());
            nodes.push(graph.add_transform(shapes, Box::new(Rasterize { burn })));
            kinds.push(ValueKind::Categorical);
        }
        let stacked = StackedBands::new(kinds, Dtype::F64);
        Ok(graph.add_fanin(&nodes, Box::new(stacked)))
    }

    fn pumped_wells(&self, crs: &Crs) -> Result<Vec<PumpedWell>, String> {
        let Some(ValuedShapes(wells)) = &self.wells else {
            return Ok(Vec::new());
        };
        let mut pumped = Vec::new();
        for (geometry, value) in wells
            .geometries_in(crs)?
            .iter()
            .zip(wells.numbers(VALUE_PROPERTY))
        {
            let places = match geometry {
                FeatureGeometry::Point(point) => std::slice::from_ref(point),
                FeatureGeometry::MultiPoint(points) => points.points(),
                _ => {
                    return Err(
                        "a well is a point, and the layer of the wells has lines or areas".into(),
                    );
                }
            };
            pumped.extend(places.iter().map(|place| PumpedWell {
                place: place.0,
                pumped_cubic_metres_per_day: value,
            }));
        }
        Ok(pumped)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PollutionConfig {
    // without a pumping time
    water: GroundwaterConfig,
    // geojson geometries in longitude and latitude, with milligrams per litre
    pollutant: ValuedShapes,
    #[serde(default)]
    source: PollutionSource,
    days: f64,
    #[serde(default = "default_porosity")]
    porosity: f64,
    dispersivity_metres: f64,
    #[serde(default = "default_retardation")]
    retardation: f64,
    half_life_days: Option<f64>,
}

impl PollutionConfig {
    pub(crate) fn add_to(
        &self,
        graph: &mut Graph,
        raster: NodeId,
        work_area: &WorkAreaConfig,
        region: Bbox,
    ) -> Result<NodeId, String> {
        let pollutant = Some(&self.pollutant);
        let inputs = self.water.add_inputs(graph, raster, work_area, pollutant)?;
        let model = self.model(&work_area.crs.0, region)?;
        Ok(graph.add_transform(inputs, Box::new(GroundwaterPollution::new(model))))
    }

    fn model(&self, crs: &Crs, region: Bbox) -> Result<PollutionModel, String> {
        let mut water = self.water.model(crs, region)?;
        water.bands.push(GroundwaterBand::Pollutant);
        let model = PollutionModel {
            water,
            source: self.source,
            days: self.days,
            porosity: self.porosity,
            dispersivity_metres: self.dispersivity_metres,
            retardation: self.retardation,
            half_life_days: self.half_life_days,
        };
        model.check().map_err(|e| e.to_string())?;
        Ok(model)
    }
}

fn default_porosity() -> f64 {
    0.25
}

fn default_retardation() -> f64 {
    1.0
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(super) struct LastingFlowSettings {
    #[schemars(title = "Rivers and lakes, with their water level", length(min = 1, max = 10000), extend("x-unit" = "m"))]
    fixed_levels: ValuedShapes,
    #[serde(default)]
    #[schemars(title = "The water levels are heights, or depths below the raster")]
    fixed_levels_are: FixedLevelsAre,
    #[serde(default)]
    #[schemars(
        title = "Layer, unconfined below open ground or confined under clay or rock that lets no water through"
    )]
    cover: GroundwaterCover,
    #[schemars(title = "Thickness of the layer", range(min = 0.1, max = 5000.0), extend("x-unit" = "m"))]
    thickness_metres: f64,
    #[schemars(title = "How fast water moves through the ground (hydraulic conductivity), 0.01 silt, 10 sand, 500 gravel", range(min = 0.000001, max = 100000.0), extend("x-unit" = "m/day"))]
    conductivity_metres_per_day: f64,
    #[schemars(title = "Rain that seeps down to the groundwater in a year", range(min = 0.0, max = 20000.0), extend("x-unit" = "mm"))]
    recharge_mm_per_year: f64,
    #[serde(default)]
    #[schemars(with = "ValuedShapes", title = "Wells, with the water each one pumps in a day", length(min = 1, max = 1000), extend("x-unit" = "m³"))]
    wells: Option<ValuedShapes>,
    #[serde(default)]
    #[schemars(with = "RasterId", title = "Heights of the bottom, used in place of the thickness", extend("x-values" = "elevation"))]
    bottom_raster: Option<RasterId>,
    #[serde(default)]
    #[schemars(with = "RasterId", title = "Conductivity in m/day, used in place of the number", extend("x-values" = "raster"))]
    conductivity_raster: Option<RasterId>,
    #[serde(default)]
    #[schemars(with = "RasterId", title = "Rain that seeps down in mm a year, used in place of the number", extend("x-values" = "raster"))]
    recharge_raster: Option<RasterId>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(super) struct GroundwaterLevelSettings {
    #[serde(flatten)]
    pub(super) flow: LastingFlowSettings,
    #[serde(default)]
    #[schemars(with = "f64", title = "Time since the pumping started, empty for the level that lasts", range(min = 0.001, max = 100000.0), extend("x-unit" = "days"))]
    pub(super) pumping_days: Option<f64>,
    #[serde(default)]
    #[schemars(
        with = "f64",
        title = "Storage, needed with a time: 0.2 in open sand, 0.0001 for a confined layer",
        range(min = 0.000001, max = 1.0)
    )]
    storage: Option<f64>,
    #[serde(default)]
    #[schemars(with = "RasterId", title = "Storage, used in place of the number", extend("x-values" = "raster"))]
    storage_raster: Option<RasterId>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(super) struct GroundwaterPollutionSettings {
    #[schemars(title = "Polluted places, with the concentration in the groundwater", length(min = 1, max = 10000), extend("x-unit" = "mg/l"))]
    pollutant: ValuedShapes,
    #[serde(default)]
    #[schemars(
        title = "Source, lasting when more keeps coming or once when it is there at the start only"
    )]
    source: PollutionSource,
    #[schemars(title = "Time since the start", range(min = 0.1, max = 100000.0), extend("x-unit" = "days"))]
    days: f64,
    #[serde(default = "default_porosity")]
    #[schemars(
        title = "Share of the ground the water moves through (effective porosity)",
        range(min = 0.001, max = 1.0)
    )]
    porosity: f64,
    #[schemars(title = "Spread along the flow (dispersivity), about a tenth of the way to the place you ask about. Run a small and a large value", range(min = 0.0, max = 1000.0), extend("x-unit" = "m"))]
    dispersivity_metres: f64,
    #[serde(default = "default_retardation")]
    #[schemars(
        title = "How many times slower than the water it moves (retardation), 1 for salt, more for what clings to the ground",
        range(min = 1.0, max = 100000.0)
    )]
    retardation: f64,
    #[serde(default)]
    #[schemars(with = "f64", title = "Time in which half of it breaks down, empty when it does not", range(min = 0.01, max = 10000000.0), extend("x-unit" = "days"))]
    half_life_days: Option<f64>,
    #[serde(flatten)]
    pub(super) flow: LastingFlowSettings,
}

#[derive(Debug, Clone)]
pub(super) enum GroundwaterRun {
    Level(GroundwaterConfig),
    Pollution(PollutionConfig),
}

#[derive(Debug, Clone)]
pub(super) struct GroundwaterOp {
    run: GroundwaterRun,
    // of the bands after the first
    rasters: Vec<RasterId>,
}

impl LastingFlowSettings {
    fn config(self) -> (GroundwaterConfig, Vec<RasterId>) {
        let rasters = [
            (GroundwaterBand::Bottom, self.bottom_raster),
            (GroundwaterBand::Conductivity, self.conductivity_raster),
            (GroundwaterBand::Recharge, self.recharge_raster),
        ];
        let given = rasters.into_iter();
        let given = given.filter_map(|(band, raster)| Some((band, raster?)));
        let (bands, rasters): (Vec<_>, Vec<_>) = given.unzip();
        let config = GroundwaterConfig {
            bands: [only_heights(), bands].concat(),
            fixed_levels: self.fixed_levels,
            fixed_levels_are: self.fixed_levels_are,
            cover: self.cover,
            thickness_metres: self.thickness_metres,
            conductivity_metres_per_day: self.conductivity_metres_per_day,
            recharge_mm_per_year: self.recharge_mm_per_year,
            wells: self.wells,
            pumping_days: None,
            storage: None,
        };
        (config, rasters)
    }
}

impl LastingFlowSettings {
    pub(super) fn transmissivity(&self) -> Option<f64> {
        match self.conductivity_raster {
            Some(_) => None,
            None => Some(self.thickness_metres * self.conductivity_metres_per_day),
        }
    }

    fn corners(&self) -> usize {
        let shapes = [Some(&self.fixed_levels), self.wells.as_ref()].into_iter();
        shapes.flatten().map(|shapes| shapes.0.corners()).sum()
    }
}

impl GroundwaterLevelSettings {
    pub(super) fn corners(&self) -> usize {
        self.flow.corners()
    }
}

impl GroundwaterPollutionSettings {
    pub(super) fn corners(&self) -> usize {
        self.flow.corners() + self.pollutant.0.corners()
    }
}

impl From<GroundwaterLevelSettings> for GroundwaterOp {
    fn from(settings: GroundwaterLevelSettings) -> GroundwaterOp {
        let (mut config, mut rasters) = settings.flow.config();
        config.pumping_days = settings.pumping_days;
        config.storage = settings.storage;
        if let Some(raster) = settings.storage_raster {
            config.bands.push(GroundwaterBand::Storage);
            rasters.push(raster);
        }
        GroundwaterOp {
            run: GroundwaterRun::Level(config),
            rasters,
        }
    }
}

impl From<GroundwaterPollutionSettings> for GroundwaterOp {
    fn from(settings: GroundwaterPollutionSettings) -> GroundwaterOp {
        let (water, rasters) = settings.flow.config();
        GroundwaterOp {
            run: GroundwaterRun::Pollution(PollutionConfig {
                water,
                pollutant: settings.pollutant,
                source: settings.source,
                days: settings.days,
                porosity: settings.porosity,
                dispersivity_metres: settings.dispersivity_metres,
                retardation: settings.retardation,
                half_life_days: settings.half_life_days,
            }),
            rasters,
        }
    }
}

impl GroundwaterOp {
    pub(super) fn chain_op(self) -> ChainOp {
        ChainOp::GraphThen {
            graph_op: GraphOp::Groundwater(Box::new(self.clone())),
            then: OpAfterReading::Groundwater(Box::new(self)),
        }
    }

    pub(super) fn result_bands(&self) -> u16 {
        match &self.run {
            GroundwaterRun::Level(config) if config.wells.is_some() => 2,
            _ => 1,
        }
    }

    pub(super) fn add_inputs(
        &self,
        graph: &mut Graph,
        inputs: &GraphOpInputs<'_>,
    ) -> Result<NodeId, String> {
        let work_area = inputs.work_area;
        let (water, pollutant) = match &self.run {
            GroundwaterRun::Level(water) => (water, None),
            GroundwaterRun::Pollution(config) => (&config.water, Some(&config.pollutant)),
        };
        let mut nodes = vec![inputs.first];
        for (id, band) in self.rasters.iter().zip(&water.bands[1..]) {
            let raster = inputs.others.get(id)?;
            nodes.push(match band {
                GroundwaterBand::Bottom => raster.add_heights_to(graph, work_area, None),
                _ => raster.add_to(graph, work_area),
            });
        }
        let stacked = match nodes.as_slice() {
            [heights] => *heights,
            nodes => {
                let kinds = vec![ValueKind::Continuous; nodes.len()];
                graph.add_fanin(nodes, Box::new(StackedBands::new(kinds, Dtype::F64)))
            }
        };
        water.add_inputs(graph, stacked, work_area, pollutant)
    }
}

pub(super) struct ComputedGroundwater {
    pub(super) chain: SolvedChain,
    pub(super) report: RasterOpSummary,
}

pub(super) async fn computed(
    inputs: SolvedChain,
    op: &GroundwaterOp,
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<ComputedGroundwater, String> {
    let (bands, report) = match &op.run {
        GroundwaterRun::Level(config) => {
            let model = config.model(crs, grid.bbox())?;
            let input = whole_grid(&inputs, model.bands.len(), crs, grid).await?;
            drop(inputs);
            let gaps = InputGaps::of(config, None, &model.bands, &input)?;
            let is_after_a_time = model.pumping_days.is_some();
            let water = off_the_executor(move || model.run(&input, None)).await?;
            let mut report = Report::new(grid);
            report.add_groundwater(&water, is_after_a_time);
            report.add_gaps(&gaps);
            let bands = [Some(water.level), water.drawdown].into_iter().flatten();
            (bands.collect(), report)
        }
        GroundwaterRun::Pollution(config) => {
            let model = config.model(crs, grid.bbox())?;
            let input = whole_grid(&inputs, model.water.bands.len(), crs, grid).await?;
            drop(inputs);
            let bands = &model.water.bands;
            let gaps = InputGaps::of(&config.water, Some(&config.pollutant), bands, &input)?;
            let polluted = off_the_executor(move || model.run(&input, None)).await?;
            let mut report = Report::new(grid);
            report.add_pollution(&polluted, config);
            report.add_gaps(&gaps);
            (vec![polluted.spread.concentration], report)
        }
    };
    let source = RasterSrc::new(
        BandedRaster::new(bands).map_err(|e| e.to_string())?,
        grid.origin_x,
        grid.origin_y,
        crs.clone(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(source));
    let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
    Ok(ComputedGroundwater {
        chain: SolvedChain { engine, node },
        report: RasterOpSummary::report(report.values, report.notes),
    })
}

async fn off_the_executor<T: Send + 'static>(
    compute: impl FnOnce() -> geoplumb::Result<T> + Send + 'static,
) -> Result<T, String> {
    let computed = tokio::task::spawn_blocking(compute).await;
    computed
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

async fn whole_grid(
    inputs: &SolvedChain,
    band_count: usize,
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<RasterChunk, String> {
    let mut values = vec![Vec::with_capacity(grid.cols * grid.rows); band_count];
    for strip in strips(grid) {
        let pulled = inputs.engine.pull(inputs.node, strip).await;
        let pulled = pulled.and_then(Chunk::into_raster);
        let pulled = pulled.map_err(|e| e.to_string())?.crop_to(&strip.bbox);
        for (index, values) in values.iter_mut().enumerate() {
            let band = pulled.bands.band(index).expect("the node has every band");
            let band = band.to_raster().map_err(|e| e.to_string())?;
            let without_nodata = band
                .data()
                .iter()
                .map(|&value| match band.is_nodata(value) {
                    true => f64::NAN,
                    false => value,
                });
            values.extend(without_nodata);
        }
    }
    let bands = values.into_iter().map(|values| {
        Raster::from_vec(grid.cols, grid.rows, values, grid.pixel_size, f64::NAN)
            .map_err(|e| e.to_string())
    });
    let bands = bands.collect::<Result<_, String>>()?;
    Ok(RasterChunk {
        bands: RasterBands::from_rasters(bands).map_err(|e| e.to_string())?,
        bbox: grid.bbox(),
        resolution: grid.pixel_size,
        crs: crs.clone(),
    })
}

struct InputGaps {
    fixed_levels: usize,
    pollutants: usize,
    // where a number took the place of a raster
    filled_cells: usize,
}

impl InputGaps {
    fn of(
        water: &GroundwaterConfig,
        pollutant: Option<&ValuedShapes>,
        bands: &[GroundwaterBand],
        input: &RasterChunk,
    ) -> Result<InputGaps, String> {
        let read = |index: usize| {
            let band = input.bands.band(index).expect("the input has every band");
            band.to_raster().map_err(|e| e.to_string())
        };
        let index_of = |band: GroundwaterBand| bands.iter().position(|named| *named == band);
        let ground = read(index_of(GroundwaterBand::Top).expect("check found it"))?;
        let mut is_filled = vec![false; ground.data().len()];
        for (index, band) in bands.iter().enumerate() {
            let has_no_number = [
                GroundwaterBand::Top,
                GroundwaterBand::FixedLevel,
                GroundwaterBand::Pollutant,
            ];
            if has_no_number.contains(band) {
                continue;
            }
            let values = read(index)?;
            let cells = values.data().iter().zip(ground.data());
            for (is_filled, (value, ground)) in is_filled.iter_mut().zip(cells) {
                *is_filled |= value.is_nan() && !ground.is_nan();
            }
        }
        let without_a_cell = |shapes: &ValuedShapes, band: GroundwaterBand| {
            let burned = read(index_of(band).expect("the shapes have a band"))?;
            shapes_without_a_cell(shapes, &burned, &ground, input)
        };
        Ok(InputGaps {
            fixed_levels: without_a_cell(&water.fixed_levels, GroundwaterBand::FixedLevel)?,
            pollutants: match pollutant {
                Some(shapes) => without_a_cell(shapes, GroundwaterBand::Pollutant)?,
                None => 0,
            },
            filled_cells: is_filled.into_iter().filter(|is_filled| *is_filled).count(),
        })
    }
}

fn shapes_without_a_cell(
    ValuedShapes(shapes): &ValuedShapes,
    burned: &Raster,
    ground: &Raster,
    input: &RasterChunk,
) -> Result<usize, String> {
    let cells_between = |from: f64, to: f64, cells: usize| {
        let cell = |place: f64| (place / input.resolution).floor().clamp(0.0, cells as f64);
        cell(from) as usize..(cell(to) as usize + 1).min(cells)
    };
    let geometries = shapes.geometries_in(&input.crs)?;
    let without_a_cell = geometries
        .iter()
        .zip(shapes.numbers(VALUE_PROPERTY))
        .filter(|(of, value)| {
            let extent = geometry_envelope(of);
            let (west, north) = (input.bbox.min_x, input.bbox.max_y);
            let columns = cells_between(extent.min_x - west, extent.max_x - west, burned.width());
            let mut rows =
                cells_between(north - extent.max_y, north - extent.min_y, burned.height());
            !rows.any(|row| {
                columns.clone().any(|column| {
                    let cell = row * burned.width() + column;
                    burned.data()[cell] == *value && !ground.data()[cell].is_nan()
                })
            })
        });
    Ok(without_a_cell.count())
}

struct Report {
    cell_square_metres: f64,
    values: Vec<ReportValue>,
    notes: Vec<String>,
}

impl Report {
    fn new(grid: &ExportGrid) -> Report {
        Report {
            cell_square_metres: grid.pixel_size * grid.pixel_size,
            values: Vec::new(),
            notes: Vec::new(),
        }
    }

    fn note(&mut self, note: impl Into<String>) {
        self.notes.push(note.into());
    }

    fn add(&mut self, name: &str, value: f64, unit: &'static str) {
        self.values.push(ReportValue::new(name, value, unit));
    }

    fn add_area(&mut self, name: &str, cells: usize) {
        self.add(name, cells as f64 * self.cell_square_metres, "m²");
    }

    fn add_area_if_any(&mut self, name: &str, cells: usize, note: &'static str) {
        if cells > 0 {
            self.add_area(name, cells);
            self.note(note);
        }
    }

    fn add_gaps(&mut self, gaps: &InputGaps) {
        const NOT_USED: &str = "Some of the rivers, lakes or polluted places were not used. They lie outside the area or where the raster has no height, are smaller than a cell, or lie below another one.";
        self.add_area_if_any(
            "Area where a raster has no value and the number was used",
            gaps.filled_cells,
            "Where the raster of a setting has no value, the number of that setting was used.",
        );
        let not_used = [
            ("Rivers and lakes that were not used", gaps.fixed_levels),
            ("Polluted places that were not used", gaps.pollutants),
        ];
        for (name, count) in not_used.into_iter().filter(|(_, count)| *count > 0) {
            self.add(name, count as f64, "");
        }
        if gaps.fixed_levels + gaps.pollutants > 0 {
            self.note(NOT_USED);
        }
    }

    fn add_cells(&mut self, cells: CellCounts) {
        let CellCounts {
            with_level: _,
            with_spring,
            dry,
            confined_below_top,
            cut_off,
            fixed_above_ground,
            fixed_below_bottom,
        } = cells;
        self.add_area_if_any(
            "Area where water comes out at the ground",
            with_spring,
            "Where water comes out at the ground, it leaves the model and does not seep in again further down.",
        );
        self.add_area_if_any(
            "Area without groundwater",
            dry,
            "Where the layer has no groundwater, the level is that of its bottom.",
        );
        self.add_area_if_any(
            "Area where the level is below the cover",
            confined_below_top,
            "Where the level is below the cover, the layer is no longer full and the real level falls faster. Run it again as unconfined.",
        );
        self.add_area_if_any(
            "Area cut off from every river and lake",
            cut_off,
            "Ground that is cut off from every river and lake has no level in the result.",
        );
        self.add_area_if_any(
            "Area of rivers and lakes above the ground",
            fixed_above_ground,
            "Some rivers or lakes have a level above the ground. Check their numbers, and whether they are heights or depths below the raster.",
        );
        self.add_area_if_any(
            "Area of rivers and lakes below the layer",
            fixed_below_bottom,
            "Some rivers or lakes have a level below the bottom of the layer, so they only take water out. Check their numbers, and whether they are heights or depths below the raster.",
        );
    }

    fn add_groundwater(&mut self, water: &Groundwater, is_after_a_time: bool) {
        let extremes = |raster: &Raster| {
            let values = raster.data().iter().copied();
            let finite = values.filter(|value| value.is_finite());
            finite.fold((f64::MAX, f64::MIN), |(lowest, highest), value| {
                (lowest.min(value), highest.max(value))
            })
        };
        let WaterBudget {
            recharge,
            from_fixed_levels,
            to_fixed_levels,
            springs,
            pumped,
            put_in_by_wells,
            from_storage,
            rounding: _,
        } = water.budget;
        self.add_area("Area with a groundwater level", water.cells.with_level);
        let (lowest, highest) = extremes(&water.level);
        self.add("Lowest level", lowest, "m");
        self.add("Highest level", highest, "m");
        self.note(LEFT_OUT);
        if let Some(drawdown) = &water.drawdown {
            let (largest_rise, largest_fall) = extremes(drawdown);
            if pumped > 0.0 {
                self.add("Largest fall of the level by the wells", largest_fall, "m");
            }
            if put_in_by_wells > 0.0 {
                self.add("Largest rise of the level by the wells", -largest_rise, "m");
            }
            self.note("The fall is the mean of a cell. In a well that pumps, the level can be metres lower.");
        }
        if is_after_a_time {
            self.note("The water that comes in and goes out is that at the end of the time.");
        }
        let flows = [
            ("In: rain that seeps in", recharge, true),
            ("In: from rivers and lakes", from_fixed_levels, true),
            ("In: from wells", put_in_by_wells, false),
            ("In: from water stored in the ground", from_storage, false),
            ("Out: to rivers and lakes", to_fixed_levels, true),
            (
                "Out: at the ground, as springs or wet ground",
                springs,
                false,
            ),
            ("Out: pumped by wells", pumped, false),
            ("Out: into water stored in the ground", -from_storage, false),
        ];
        for (name, cubic_metres, is_always_shown) in flows {
            if is_always_shown || cubic_metres > 0.0 {
                self.add(name, cubic_metres, "m³/day");
            }
        }
        self.add(
            "Difference between in and out",
            100.0 * water.budget.error_share(),
            "%",
        );
        self.add_cells(water.cells);
    }

    fn add_wells(&mut self, concentrations: &[f64]) {
        const MOST_WELLS_SHOWN: usize = 10;
        let mut wells: Vec<(usize, f64)> = concentrations.iter().copied().enumerate().collect();
        if wells.len() > MOST_WELLS_SHOWN {
            wells.sort_by(|(_, one), (_, other)| other.total_cmp(one));
            wells.truncate(MOST_WELLS_SHOWN);
            self.note(format!(
                "The report has the {MOST_WELLS_SHOWN} wells with the highest concentrations of {}. The map has the others.",
                concentrations.len()
            ));
        }
        for (index, concentration) in &wells {
            self.add(
                &format!("Concentration at well {}", index + 1),
                *concentration,
                "mg/l",
            );
        }
        if !wells.is_empty() {
            self.note("The concentration at a well is the mean of its cell. The wells are numbered in the order they were given.");
        }
    }

    fn add_pollution(&mut self, polluted: &PollutedGroundwater, config: &PollutionConfig) {
        // the least concentration that counts as polluted
        const TRACE_SHARE: f64 = 1e-3;
        let ValuedShapes(places) = &config.pollutant;
        let at_the_source = places.numbers(VALUE_PROPERTY).fold(0.0, f64::max);
        let concentrations = polluted.spread.concentration.data();
        let highest = concentrations.iter().copied().fold(0.0, f64::max);
        let is_polluted = |value: &&f64| **value > TRACE_SHARE * at_the_source;
        let PollutantBudget {
            at_start,
            from_source,
            to_fixed_levels,
            to_springs,
            to_wells,
            decayed,
            in_the_ground,
        } = polluted.spread.budget;
        self.add_area(
            "Area with groundwater, without rivers and lakes",
            concentrations.iter().filter(|of| of.is_finite()).count(),
        );
        self.add("Highest concentration", highest, "mg/l");
        self.add_area(
            "Area with more than a thousandth of the highest value of the source",
            concentrations.iter().filter(is_polluted).count(),
        );
        self.add("In the ground at the start", at_start, "kg");
        let moved = [
            ("Added by the source", from_source),
            ("Reached rivers and lakes", to_fixed_levels),
            (
                "Came out at the ground, in springs or wet ground",
                to_springs,
            ),
            ("Pumped out by wells", to_wells),
            ("Broken down", decayed),
        ];
        for (name, kilograms) in moved.into_iter().filter(|(_, kilograms)| *kilograms > 0.0) {
            self.add(name, kilograms, "kg");
        }
        self.add("In the ground at the end", in_the_ground, "kg");
        self.add(
            "Difference between put in and accounted for",
            100.0 * polluted.spread.budget.error_share(),
            "%",
        );
        self.add(
            "Difference between water in and out",
            100.0 * polluted.water.budget.error_share(),
            "%",
        );
        self.add_wells(&polluted.concentrations_at_wells);
        self.note(format!(
            "The map and the concentrations are for day {} alone. Before that day a place can have had more of the pollutant, and after it more can come.",
            config.days
        ));
        if to_fixed_levels > 0.0 {
            self.note(NOTHING_PASSES_A_RIVER);
        }
        let cell_metres = self.cell_square_metres.sqrt();
        let to_centimetres = |metres: f64| (metres * 100.0).round() / 100.0;
        // a spill 300 m away at 45 degrees to the cells came out 19% too weak with cells as large as the dispersivity, 55% with cells of three times that
        if config.dispersivity_metres <= cell_metres {
            self.note(format!(
                "The cells are too large for this dispersivity. Concentrations can be less than half of the real ones, so do not use this result to call a well clean. {}",
                match config.dispersivity_metres > 0.0 {
                    true => format!("Use cells of at most {} m.", to_centimetres(config.dispersivity_metres / 2.0)),
                    false => "No cells are small enough for a dispersivity of 0.".to_string(),
                }
            ));
        }
        if places.has_points() {
            self.note(format!(
                "A polluted point counts as a whole cell, {} m wide and as deep as the groundwater.",
                to_centimetres(cell_metres)
            ));
        }
        self.note(SPREAD_LEAVES_OUT);
        self.note(LEFT_OUT);
        self.add_area_if_any(
            "Polluted area that was left out",
            polluted.spread.sources_left_out,
            "Pollutants in rivers and lakes, and where there is no groundwater level, were left out.",
        );
        self.add_cells(polluted.water.cells);
    }
}

const NOTHING_PASSES_A_RIVER: &str = "The pollutant reaches a river or lake. The model lets nothing pass under a river, so the ground behind one comes out clean even where it is not. Do not use this result to call a well behind a river clean.";

const SPREAD_LEAVES_OUT: &str = "The pollutant is mixed over the whole depth of the layer and moves with a flow that does not change over the year. The model leaves out pollutants that float or sink, such as fuel or solvents that are not dissolved, the way down through dry ground, and chemical reactions other than a steady breakdown. Cracks in rock can carry a pollutant much further and faster.";

const LEFT_OUT: &str = "The model has one layer of ground. It leaves out flow between layers, ground that lets water through better in one direction, mud on river beds, rivers that run dry and the seasons. No water crosses the edge of the area, so rivers, lakes or ridges should lie between the edge and the place you ask about. It is a first estimate and does not replace a groundwater study.";
