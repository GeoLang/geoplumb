use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, FieldMask,
    RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    check_crs_and_region, check_ground_distances, check_ground_scale,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::{
    Aquifer, AquiferKind, Groundwater, Pollutant, PollutantSource, PollutantSpread, PumpingTime,
    Raster, Well, groundwater, solute_transport,
};
use topoi_core::Coord;

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum GroundwaterCover {
    // the water fills the layer up to its level
    #[default]
    Unconfined,
    // the water fills the whole layer below clay or rock
    Confined,
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FixedLevelsAre {
    #[default]
    Heights,
    DepthsBelowGround,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GroundwaterBand {
    // of the ground, or of the layer below its cover
    Top,
    Bottom,
    Conductivity,
    Recharge,
    Storage,
    FixedLevel,
    Pollutant,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PumpedWell {
    pub place: Coord,
    pub pumped_cubic_metres_per_day: f64,
}

#[derive(Debug, Clone)]
pub struct GroundwaterModel {
    pub crs: Crs,
    pub region: Bbox,
    pub cover: GroundwaterCover,
    // of every band of the input, a number below counts where its band has no value
    pub bands: Vec<GroundwaterBand>,
    pub thickness_metres: f64,
    pub conductivity_metres_per_day: f64,
    pub recharge_mm_per_year: f64,
    pub storage: Option<f64>,
    pub fixed_levels_are: FixedLevelsAre,
    pub wells: Vec<PumpedWell>,
    // none for the state that lasts
    pub pumping_days: Option<f64>,
}

const DAYS_PER_YEAR: f64 = 365.25;
const MILLIMETRES_PER_METRE: f64 = 1000.0;

struct Inputs<'a> {
    grid: &'a RasterChunk,
    bands: &'a [GroundwaterBand],
    data_bounds: Option<Bbox>,
    cell_metres: f64,
}

impl Inputs<'_> {
    fn band(&self, band: GroundwaterBand) -> Result<Option<Raster>> {
        let Some(index) = self.bands.iter().position(|named| *named == band) else {
            return Ok(None);
        };
        let mut raster = self.grid.band_within(index, self.data_bounds)?.into_owned();
        raster.cell_size = self.cell_metres;
        Ok(Some(raster))
    }

    fn band_or(&self, band: GroundwaterBand, number: impl Fn(usize) -> f64) -> Result<Raster> {
        let raster = self.band(band)?;
        let (width, height) = (self.grid.width(), self.grid.height());
        let value = |cell: usize| {
            let of_band = raster.as_ref().map(|raster| raster.data()[cell]);
            let has_value = |value: &f64| {
                let raster = raster.as_ref().expect("the value is from it");
                !raster.is_nodata(*value)
            };
            of_band.filter(has_value).unwrap_or_else(|| number(cell))
        };
        let values = (0..width * height).map(value).collect();
        Ok(Raster::from_vec(
            width,
            height,
            values,
            self.cell_metres,
            f64::NAN,
        )?)
    }
}

impl GroundwaterModel {
    pub fn check(&self) -> Result<()> {
        check_crs_and_region("groundwater", &self.crs, &self.region)?;
        check_ground_distances("groundwater", &self.crs)?;
        check_ground_scale("groundwater", &self.crs, &self.region)?;
        let refused = |reason: &str| Err(Error::Groundwater(reason.to_string()));
        for needed in [GroundwaterBand::Top, GroundwaterBand::FixedLevel] {
            if !self.bands.contains(&needed) {
                return refused(&format!("no band of the input has the {needed:?}"));
            }
        }
        if self.pumping_days.is_some() {
            if self.wells.is_empty() {
                return refused(
                    "a time since the pumping started needs wells, without them the level stays as it is",
                );
            }
            if self.storage.is_none() && !self.bands.contains(&GroundwaterBand::Storage) {
                return refused(
                    "a time since the pumping started needs the storage of the ground, about 0.2 in open sand and 0.0001 under a cover",
                );
            }
        }
        Ok(())
    }

    pub fn result_bands(&self) -> u16 {
        if self.wells.is_empty() { 1 } else { 2 }
    }

    pub fn run(&self, grid: &RasterChunk, data_bounds: Option<Bbox>) -> Result<Groundwater> {
        let inputs = Inputs {
            grid,
            bands: &self.bands,
            data_bounds,
            cell_metres: grid.resolution * self.crs.metres_per_unit()?,
        };
        let top = inputs.band(GroundwaterBand::Top)?;
        let top = top.expect("check found its band");
        let bottom = inputs.band_or(GroundwaterBand::Bottom, |cell| {
            match top.is_nodata(top.data()[cell]) {
                true => f64::NAN,
                false => top.data()[cell] - self.thickness_metres,
            }
        })?;
        let conductivity = inputs.band_or(GroundwaterBand::Conductivity, |_| {
            self.conductivity_metres_per_day
        })?;
        let mut recharge =
            inputs.band_or(GroundwaterBand::Recharge, |_| self.recharge_mm_per_year)?;
        for value in recharge.data_mut() {
            *value /= MILLIMETRES_PER_METRE * DAYS_PER_YEAR;
        }
        let mut fixed_levels = inputs.band_or(GroundwaterBand::FixedLevel, |_| f64::NAN)?;
        if self.fixed_levels_are == FixedLevelsAre::DepthsBelowGround {
            for (level, top) in fixed_levels.data_mut().iter_mut().zip(top.data()) {
                *level = top - *level;
            }
        }
        let storage = match self.pumping_days {
            None => None,
            Some(_) => Some(inputs.band_or(GroundwaterBand::Storage, |_| {
                // cells without storage have no level
                self.storage.unwrap_or(f64::NAN)
            })?),
        };
        let wells = self.wells_on(grid)?;
        let aquifer = Aquifer {
            kind: match self.cover {
                GroundwaterCover::Unconfined => AquiferKind::Unconfined,
                GroundwaterCover::Confined => AquiferKind::Confined,
            },
            top: &top,
            bottom: &bottom,
            conductivity: &conductivity,
            recharge: &recharge,
            fixed_levels: &fixed_levels,
        };
        let time = self.pumping_days.zip(storage.as_ref());
        let time = time.map(|(days, storage)| PumpingTime { days, storage });
        on_threads_of_its_own(|| groundwater(&aquifer, &wells, time))
    }

    fn wells_on(&self, grid: &RasterChunk) -> Result<Vec<Well>> {
        let is_inside = |place: f64, cells: usize| (0.0..cells as f64).contains(&place);
        let on_the_grid = |(index, well): (usize, &PumpedWell)| {
            let column = (well.place.x - grid.bbox.min_x) / grid.resolution;
            let row = (grid.bbox.max_y - well.place.y) / grid.resolution;
            if !(is_inside(column, grid.width()) && is_inside(row, grid.height())) {
                return Err(Error::Groundwater(format!(
                    "well {} is outside the area",
                    index + 1
                )));
            }
            Ok(Well {
                row: row as usize,
                column: column as usize,
                pumped_cubic_metres_per_day: well.pumped_cubic_metres_per_day,
            })
        };
        self.wells.iter().enumerate().map(on_the_grid).collect()
    }
}

fn on_threads_of_its_own<T: Send>(
    compute: impl FnOnce() -> std::result::Result<T, terrano_core::Error> + Send,
) -> Result<T> {
    // forked python workers hang waiting on the threads of rayon's global pool
    let pool = rayon::ThreadPoolBuilder::new()
        .build()
        .expect("rayon starts the groundwater threads");
    pool.install(compute).map_err(|error| match error {
        terrano_core::Error::InvalidInput(reason) | terrano_core::Error::NoSolution(reason) => {
            Error::Groundwater(reason)
        }
        other => Error::Terrano(other),
    })
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum PollutionSource {
    // the concentration at the source stays
    #[default]
    Lasting,
    // it is there at the start only
    Once,
}

#[derive(Debug, Clone)]
pub struct PollutionModel {
    // with a band of concentrations in milligrams per litre
    pub water: GroundwaterModel,
    pub source: PollutionSource,
    pub days: f64,
    pub porosity: f64,
    pub dispersivity_metres: f64,
    pub retardation: f64,
    pub half_life_days: Option<f64>,
}

pub struct PollutedGroundwater {
    pub water: Groundwater,
    pub spread: PollutantSpread,
    // milligrams per litre in the cell of each well, in the order of the wells
    pub concentrations_at_wells: Vec<f64>,
}

impl PollutionModel {
    pub fn check(&self) -> Result<()> {
        self.water.check()?;
        if !self.water.bands.contains(&GroundwaterBand::Pollutant) {
            return Err(Error::Groundwater(
                "no band of the input has the pollutant".into(),
            ));
        }
        if self.water.pumping_days.is_some() {
            return Err(Error::Groundwater(
                "a pollutant spreads in the flow that lasts, so it takes no time since the pumping started"
                    .into(),
            ));
        }
        Ok(())
    }

    pub fn run(
        &self,
        grid: &RasterChunk,
        data_bounds: Option<Bbox>,
    ) -> Result<PollutedGroundwater> {
        // a tenth of the spread along the flow is a guide only, field tests of it are few
        const TRANSVERSE_SHARE: f64 = 0.1;
        let water = self.water.run(grid, data_bounds)?;
        let inputs = Inputs {
            grid,
            bands: &self.water.bands,
            data_bounds,
            cell_metres: grid.resolution * self.water.crs.metres_per_unit()?,
        };
        let concentrations = inputs.band(GroundwaterBand::Pollutant)?;
        let pollutant = Pollutant {
            concentrations: &concentrations.expect("check found its band"),
            source: match self.source {
                PollutionSource::Lasting => PollutantSource::Lasting,
                PollutionSource::Once => PollutantSource::Once,
            },
            porosity: self.porosity,
            longitudinal_dispersivity: self.dispersivity_metres,
            transverse_dispersivity: TRANSVERSE_SHARE * self.dispersivity_metres,
            retardation: self.retardation,
            decay_per_day: self
                .half_life_days
                .map_or(0.0, |days| std::f64::consts::LN_2 / days),
        };
        let spread =
            on_threads_of_its_own(|| solute_transport(&water.flow, &pollutant, self.days))?;
        let wells = self.water.wells_on(grid)?;
        let concentration =
            |well: &Well| spread.concentration.data()[well.row * grid.width() + well.column];
        Ok(PollutedGroundwater {
            concentrations_at_wells: wells.iter().map(concentration).collect(),
            water,
            spread,
        })
    }
}

// a map tile waits for the whole region
const MOST_TILE_CELLS: usize = 200_000;
const MOST_TILE_CELLS_IN_TIME: usize = 40_000;

fn check_tile_cells(out: &WindowReq, most_cells: usize) -> Result<()> {
    let cells = (out.bbox.width() / out.resolution) * (out.bbox.height() / out.resolution);
    if cells.round() as usize <= most_cells {
        return Ok(());
    }
    Err(Error::Groundwater(format!(
        "the region has {cells:.0} cells and a map tile of it at most {most_cells}, geoplumb run has no such limit"
    )))
}

fn constraint_of(model: &GroundwaterModel, result_bands: u16) -> Constraint {
    Constraint::Derived {
        input: CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(model.bands.len() as u16),
            crs: SetField::one(model.crs.clone()),
            ..RasterPattern::default()
        })),
        passthrough: FieldMask {
            bands: false,
            value_kinds: false,
            dtypes: false,
            masked: false,
            ..FieldMask::ALL
        },
        output: CapsPattern::Raster(RasterPattern {
            bands: SetField::one(result_bands),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
            ..RasterPattern::default()
        }),
    }
}

fn chunk_of(bands: Vec<Raster>, input: RasterChunk) -> Result<Chunk> {
    let bands = bands.into_iter().map(|mut band| {
        band.cell_size = input.resolution;
        band
    });
    Ok(Chunk::Raster(RasterChunk {
        bands: RasterBands::from_rasters(bands.collect())?,
        ..input
    }))
}

pub struct GroundwaterLevel {
    model: GroundwaterModel,
    data_bounds: Option<Bbox>,
}

impl GroundwaterLevel {
    pub fn new(model: GroundwaterModel) -> GroundwaterLevel {
        GroundwaterLevel {
            model,
            data_bounds: None,
        }
    }
}

impl Transform for GroundwaterLevel {
    fn identity(&self) -> String {
        format!("GroundwaterLevel {:?}", self.model)
    }

    fn constraint(&self) -> Constraint {
        constraint_of(&self.model, self.model.result_bands())
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.model.check()
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.model.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn check_tile_run(&self, out: &WindowReq, _input: &Chunk) -> Result<()> {
        let most_cells = match self.model.pumping_days {
            Some(_) => MOST_TILE_CELLS_IN_TIME,
            None => MOST_TILE_CELLS,
        };
        check_tile_cells(out, most_cells)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let water = self.model.run(&input, self.data_bounds)?;
        let bands = [Some(water.level), water.drawdown].into_iter().flatten();
        chunk_of(bands.collect(), input)
    }
}

pub struct GroundwaterPollution {
    model: PollutionModel,
    data_bounds: Option<Bbox>,
}

impl GroundwaterPollution {
    pub fn new(model: PollutionModel) -> GroundwaterPollution {
        GroundwaterPollution {
            model,
            data_bounds: None,
        }
    }
}

impl Transform for GroundwaterPollution {
    fn identity(&self) -> String {
        format!("GroundwaterPollution {:?}", self.model)
    }

    fn constraint(&self) -> Constraint {
        constraint_of(&self.model.water, 1)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.model.check()
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.model.water.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn check_tile_run(&self, out: &WindowReq, _input: &Chunk) -> Result<()> {
        check_tile_cells(out, MOST_TILE_CELLS_IN_TIME)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let polluted = self.model.run(&input, self.data_bounds)?;
        chunk_of(vec![polluted.spread.concentration], input)
    }
}
