use std::collections::HashMap;

use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, VectorChunk, VectorFeature, tile_contains};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::check_crs_and_region;
use crate::elements::raster_vector::raster_to_features;
use crate::elements::solar::{EarthPositions, days_since_2000};
use crate::elements::stac::{civil_from_days, days_from_civil, format_rfc3339};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use serde_json::{Value, json};
use terrano_core::{Horizon, PointOnTerrain, Raster};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Point};

pub const HORIZON_DIRECTIONS: usize = 360;

#[derive(Debug, Clone)]
pub struct HorizonReportSettings {
    pub crs: Crs,
    pub region: Bbox,
    pub point: Coord,
    pub date: String,
}

struct SunAndEarth {
    days_since_2000: i64,
    positions: EarthPositions,
}

pub struct HorizonReport {
    settings: HorizonReportSettings,
    sun_and_earth: Option<SunAndEarth>,
    data_bounds: Option<Bbox>,
}

impl HorizonReport {
    pub fn new(settings: HorizonReportSettings) -> HorizonReport {
        HorizonReport {
            settings,
            sun_and_earth: None,
            data_bounds: None,
        }
    }
}

fn highest_cell(dem: &Raster) -> f64 {
    let heights = dem.data().iter().copied();
    heights
        .filter(|height| !dem.is_nodata(*height))
        .fold(f64::NEG_INFINITY, f64::max)
}

fn horizon_properties(
    horizon: &[Horizon],
    ground: f64,
    highest: f64,
) -> [(&'static str, Value); 8] {
    let (nearest_end, end) = horizon
        .iter()
        .map(|direction| direction.heights_end_metres)
        .enumerate()
        .min_by(|(_, a), (_, b)| a.total_cmp(b))
        .expect("the horizon has directions");
    let reach = |direction: &Horizon| direction.hides_from_metres(highest - ground);
    let open = |direction: &&Horizon| reach(direction) > direction.heights_end_metres;
    let degrees: Vec<f64> = horizon.iter().map(|d| d.height_degrees).collect();
    [
        ("horizon_degrees", json!(degrees)),
        ("ground_height", json!(ground)),
        ("highest_height", json!(highest)),
        ("heights_end_metres", json!(end)),
        ("heights_end_azimuth", json!(nearest_end)),
        (
            "open_directions",
            json!(horizon.iter().filter(open).count()),
        ),
        (
            "metres_to_hide_the_highest",
            json!(horizon.iter().map(reach).fold(0.0, f64::max)),
        ),
        (
            "crosses_gap",
            json!(horizon.iter().any(|direction| direction.crosses_gap)),
        ),
    ]
}

fn sun_properties(point: &PointOnTerrain, days_since_2000: i64) -> [(&'static str, Value); 5] {
    const MILLISECONDS_PER_HOUR: f64 = 3_600_000.0;
    let from_1970 = days_from_civil(2000, 1, 1);
    let (year, _, _) = civil_from_days(days_since_2000 + from_1970);
    let of_date = point.sun_path(days_since_2000);
    let utc = |hours: f64| {
        let hours = (days_since_2000 + from_1970) as f64 * 24.0 + hours;
        let seconds = (hours * MILLISECONDS_PER_HOUR / 1000.0).round() as i64;
        format_rfc3339(seconds * 1000)
    };
    let periods: Vec<[String; 2]> = of_date
        .above_terrain_utc_hours
        .iter()
        .map(|period| [utc(period.start), utc(period.end)])
        .collect();
    let mut months = [0.0; 12];
    let mut months_above_level_horizon = [0.0; 12];
    for day in days_from_civil(year, 1, 1)..days_from_civil(year + 1, 1, 1) {
        let (_, month, _) = civil_from_days(day);
        let sun = point.sun_path(day - from_1970);
        months[month as usize - 1] += sun.hours_above_terrain();
        months_above_level_horizon[month as usize - 1] += sun.hours_above_level_horizon;
    }
    [
        ("sun_periods", json!(periods)),
        ("sun_hours", json!(of_date.hours_above_terrain())),
        (
            "sun_hours_above_level_horizon",
            json!(of_date.hours_above_level_horizon),
        ),
        ("sun_hours_by_month", json!(months)),
        (
            "sun_hours_by_month_above_level_horizon",
            json!(months_above_level_horizon),
        ),
    ]
}

impl Transform for HorizonReport {
    fn identity(&self) -> String {
        format!("HorizonReport {:?}", self.settings)
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(1),
            crs: SetField::one(self.settings.crs.clone()),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        })))
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        let HorizonReportSettings {
            crs,
            region,
            point,
            date,
        } = &self.settings;
        check_crs_and_region("horizon report", crs, region)?;
        if !tile_contains(region, point.x, point.y) {
            return Err(Error::InvalidGraph(
                "horizon report: the point is outside the area".into(),
            ));
        }
        self.sun_and_earth = Some(SunAndEarth {
            days_since_2000: days_since_2000(date)?,
            positions: EarthPositions::new(crs)?,
        });
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.settings.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let SunAndEarth {
            days_since_2000,
            positions,
        } = self
            .sun_and_earth
            .as_ref()
            .expect("the engine configures every transform before it computes");
        let grid = input.raster()?.crop_to(&out.bbox);
        let dem = grid.band_within(0, self.data_bounds)?;
        let point = &self.settings.point;
        let row = ((out.bbox.max_y - point.y) / out.resolution) as usize;
        let column = ((point.x - out.bbox.min_x) / out.resolution) as usize;
        let center = Coord::new(
            out.bbox.min_x + (column as f64 + 0.5) * out.resolution,
            out.bbox.max_y - (row as f64 + 0.5) * out.resolution,
        );
        let place = positions.cell(center.x, center.y, out.resolution)?;
        let on_terrain = PointOnTerrain::new(&dem, (row, column), place).ok_or_else(|| {
            Error::NoHorizon(
                "the point or a cell beside it has no height, so choose a point further inside the heights"
                    .into(),
            )
        })?;
        let ground = dem.get(row, column).expect("the point is on the raster");
        let horizon: Vec<Horizon> = (0..HORIZON_DIRECTIONS)
            .map(|azimuth| on_terrain.horizon(azimuth as f64))
            .collect();
        let properties = horizon_properties(&horizon, ground, highest_cell(&dem))
            .into_iter()
            .chain(sun_properties(&on_terrain, *days_since_2000))
            .chain([("date", json!(self.settings.date))])
            .map(|(name, value)| (name.to_string(), value))
            .collect::<HashMap<_, _>>();
        let feature = VectorFeature {
            id: 1,
            geometry: FeatureGeometry::Point(Point(center)),
            properties,
        };
        Ok(Chunk::Vector(VectorChunk::new(
            vec![feature],
            out.bbox,
            out.resolution,
            grid.crs.clone(),
        )))
    }
}
