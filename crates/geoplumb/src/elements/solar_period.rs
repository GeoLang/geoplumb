use std::ops::RangeInclusive;

use crate::bands::RasterBands;
use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{check_crs_and_region, projected_dem};
use crate::elements::solar::{EarthPositions, check_sky, days_since_2000};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::{ClearSky, MOST_SUNS_OF_A_PERIOD, solar_energy_of_period};

// a tile waits about as long as for one day of solar energy over 1000 by 1000 cells
const MOST_TILE_CELLS: u64 = 1_000_000 / MOST_SUNS_OF_A_PERIOD as u64;

struct DaysAndEarth {
    days_since_2000: RangeInclusive<i64>,
    positions: EarthPositions,
}

pub struct SolarEnergyOfPeriod {
    crs: Crs,
    region: Bbox,
    dates: RangeInclusive<String>,
    sky: ClearSky,
    days_and_earth: Option<DaysAndEarth>,
    data_bounds: Option<Bbox>,
}

impl SolarEnergyOfPeriod {
    pub fn new(
        crs: Crs,
        region: Bbox,
        dates: RangeInclusive<String>,
        sky: ClearSky,
    ) -> SolarEnergyOfPeriod {
        SolarEnergyOfPeriod {
            crs,
            region,
            dates,
            sky,
            days_and_earth: None,
            data_bounds: None,
        }
    }
}

impl Transform for SolarEnergyOfPeriod {
    fn identity(&self) -> String {
        format!(
            "SolarEnergyOfPeriod crs={:?} region={:?} dates={:?} sky={:?}",
            self.crs, self.region, self.dates, self.sky
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        check_crs_and_region("solar energy of a period", &self.crs, &self.region)?;
        check_sky(&self.sky)?;
        let (first, last) = (self.dates.start(), self.dates.end());
        let days = days_since_2000(first)?..=days_since_2000(last)?;
        if days.is_empty() {
            return Err(Error::InvalidGraph(format!(
                "the period ends on {last}, before it starts on {first}"
            )));
        }
        self.days_and_earth = Some(DaysAndEarth {
            days_since_2000: days,
            positions: EarthPositions::new(&self.crs)?,
        });
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn check_tile_run(&self, out: &WindowReq, _input: &Chunk) -> Result<()> {
        let cells = (out.bbox.width() * out.bbox.height() / out.resolution.powi(2)).round() as u64;
        if cells <= MOST_TILE_CELLS {
            return Ok(());
        }
        Err(Error::SolarPeriodTooLarge {
            cells,
            most: MOST_TILE_CELLS,
        })
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        const WATT_HOURS_PER_KILOWATT_HOUR: f64 = 1000.0;
        let input = input.raster()?.crop_to(&out.bbox);
        let DaysAndEarth {
            days_since_2000,
            positions,
        } = self
            .days_and_earth
            .as_ref()
            .expect("the engine configures every transform before it computes");
        let (bbox, resolution) = (input.bbox, input.resolution);
        let dem = input.band_within(0, self.data_bounds)?;
        let mut energy =
            solar_energy_of_period(&dem, days_since_2000.clone(), self.sky, |row, column| {
                positions.cell_of_grid(&bbox, resolution, (row, column))
            })?;
        let nodata = energy.nodata;
        for value in energy.data_mut() {
            if *value != nodata {
                *value /= WATT_HOURS_PER_KILOWATT_HOUR;
            }
        }
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![energy])?,
            bbox,
            resolution,
            crs: input.crs.clone(),
        }))
    }
}
