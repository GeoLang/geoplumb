use crate::bands::RasterBands;
use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{check_crs_and_region, projected_dem};
use crate::elements::stac::{civil_from_days, days_from_civil, parse_rfc3339};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use projicio_core::Coord3d;
use terrano_core::{CellOnEarth, ClearSky, GroundOffset, daily_sun};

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
pub enum SolarOutput {
    #[default]
    Energy,
    SunHours,
}

fn days_since_2000(date: &str) -> Result<i64> {
    const MILLISECONDS_PER_DAY: i64 = 86_400_000;
    let midnight = parse_rfc3339(&format!("{date}T00:00:00Z"))
        .map_err(|_| Error::InvalidGraph(format!("date {date:?} is not YYYY-MM-DD")))?;
    let days = midnight.div_euclid(MILLISECONDS_PER_DAY);
    let (year, _, _) = civil_from_days(days);
    // us naval observatory gives its solar coordinates for two centuries on each side of 2000
    if !(1800..=2200).contains(&year) {
        return Err(Error::InvalidGraph(format!(
            "solar energy needs a date from 1800 to 2200, got {date}"
        )));
    }
    Ok(days - days_from_civil(2000, 1, 1))
}

pub(crate) struct EarthPositions {
    to_lonlat: projicio_core::Transform,
    to_geocentric: projicio_core::Transform,
}

impl EarthPositions {
    pub(crate) fn new(crs: &Crs) -> Result<EarthPositions> {
        let transform = |from: &str, to: &str| {
            projicio_core::Transform::new(from, to)
                .map_err(|e| Error::Crs(format!("{from} to {to}: {e}")))
        };
        Ok(EarthPositions {
            to_lonlat: transform(&crs.transform_input(), &Crs::wgs84().transform_input())?,
            to_geocentric: transform("EPSG:4979", "EPSG:4978")?,
        })
    }

    pub(crate) fn cell(&self, x: f64, y: f64, resolution: f64) -> Result<CellOnEarth> {
        let convert = |transform: &projicio_core::Transform, point: Coord3d| {
            transform
                .convert(point)
                .map_err(|e| Error::Crs(format!("the cell at {x}, {y} has no place on earth: {e}")))
        };
        let lonlat = |x: f64, y: f64| convert(&self.to_lonlat, Coord3d::new(x, y, 0.0));
        let here = lonlat(x, y)?;
        let centre = convert(&self.to_geocentric, here)?;
        let (sin_longitude, cos_longitude) = here.x.to_radians().sin_cos();
        let (sin_latitude, cos_latitude) = here.y.to_radians().sin_cos();
        let offset_to = |x: f64, y: f64| -> Result<GroundOffset> {
            let there = convert(&self.to_geocentric, lonlat(x, y)?)?;
            let (dx, dy, dz) = (there.x - centre.x, there.y - centre.y, there.z - centre.z);
            let away_from_axis = dx * cos_longitude + dy * sin_longitude;
            Ok(GroundOffset {
                east: dy * cos_longitude - dx * sin_longitude,
                north: dz * cos_latitude - away_from_axis * sin_latitude,
            })
        };
        Ok(CellOnEarth {
            longitude_degrees: here.x,
            latitude_degrees: here.y,
            to_next_column: offset_to(x + resolution, y)?,
            to_next_row: offset_to(x, y - resolution)?,
        })
    }
}

struct SunAndEarth {
    days_since_2000: i64,
    positions: EarthPositions,
}

pub struct SolarEnergy {
    crs: Crs,
    region: Bbox,
    date: String,
    sky: ClearSky,
    output: SolarOutput,
    sun_and_earth: Option<SunAndEarth>,
    data_bounds: Option<Bbox>,
}

impl SolarEnergy {
    pub fn new(
        crs: Crs,
        region: Bbox,
        date: String,
        sky: ClearSky,
        output: SolarOutput,
    ) -> SolarEnergy {
        SolarEnergy {
            crs,
            region,
            date,
            sky,
            output,
            sun_and_earth: None,
            data_bounds: None,
        }
    }
}

impl Transform for SolarEnergy {
    fn identity(&self) -> String {
        format!(
            "SolarEnergy crs={:?} region={:?} date={} sky={:?} output={:?}",
            self.crs, self.region, self.date, self.sky, self.output
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        check_crs_and_region("solar energy", &self.crs, &self.region)?;
        let ClearSky {
            linke_turbidity,
            albedo,
        } = self.sky;
        // the ESRA diffuse polynomials turn negative at turbidities outside this range
        if !(1.0..=10.0).contains(&linke_turbidity) {
            return Err(Error::InvalidGraph(format!(
                "solar energy needs a linke turbidity from 1 to 10, got {linke_turbidity}"
            )));
        }
        if !(0.0..=1.0).contains(&albedo) {
            return Err(Error::InvalidGraph(format!(
                "solar energy needs an albedo from 0 to 1, got {albedo}"
            )));
        }
        self.sun_and_earth = Some(SunAndEarth {
            days_since_2000: days_since_2000(&self.date)?,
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

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let SunAndEarth {
            days_since_2000,
            positions,
        } = self
            .sun_and_earth
            .as_ref()
            .expect("the engine configures every transform before it computes");
        let (bbox, resolution) = (input.bbox, input.resolution);
        let dem = input.band_within(0, self.data_bounds)?;
        let sun = daily_sun(&dem, *days_since_2000, self.sky, |row, column| {
            let x = bbox.min_x + (column as f64 + 0.5) * resolution;
            let y = bbox.max_y - (row as f64 + 0.5) * resolution;
            positions.cell(x, y, resolution)
        })?;
        let band = match self.output {
            SolarOutput::Energy => sun.watt_hours_per_square_metre,
            SolarOutput::SunHours => sun.direct_sun_hours,
        };
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![band])?,
            bbox,
            resolution,
            crs: input.crs.clone(),
        }))
    }
}
