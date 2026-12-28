use std::collections::HashMap;

use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, VectorChunk, VectorFeature, tile_contains};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    DepressionRouting, check_crs_and_region, check_ground_distances, check_stream_threshold,
    drained_flow_directions,
};
use crate::elements::raster_vector::{class_outlines, raster_to_features};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use serde_json::{Value, json};
use terrano_core::{
    Basin, BasinRelief, GridCell, NearestStream, Raster, StreamSearch, basin_above, basin_relief,
    curve_number_runoff_mm, flow_accumulation, kirpich_minutes, nearest_stream,
    watershed_lag_minutes,
};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString, MultiPolygon};

#[derive(Debug, Clone, Copy)]
pub struct DesignStorm {
    pub rain_mm: f64,
    pub curve_number: f64,
}

#[derive(Debug, Clone)]
pub struct BasinReportSettings {
    pub crs: Crs,
    pub region: Bbox,
    pub outlet: Coord,
    pub snap_metres: f64,
    pub stream_square_metres: f64,
    pub storm: Option<DesignStorm>,
}

pub struct BasinReport {
    settings: BasinReportSettings,
    data_bounds: Option<Bbox>,
}

impl BasinReport {
    pub fn new(settings: BasinReportSettings) -> BasinReport {
        BasinReport {
            settings,
            data_bounds: None,
        }
    }

    fn outlet_stream(&self, directions: &Raster, out: &WindowReq) -> Result<NearestStream> {
        let BasinReportSettings {
            outlet,
            snap_metres,
            stream_square_metres,
            ..
        } = &self.settings;
        let cell_metres = directions.cell_size;
        let search = StreamSearch {
            row: (out.bbox.max_y - outlet.y) / out.resolution,
            column: (outlet.x - out.bbox.min_x) / out.resolution,
            most_cells: snap_metres / cell_metres,
            fewest_upstream_cells: stream_square_metres / cell_metres.powi(2) - 1.0,
        };
        nearest_stream(&flow_accumulation(directions), &search).ok_or_else(|| {
            Error::NoStreamAtOutlet(format!(
                "no stream is within {snap_metres} m of the point. A stream has a catchment of at \
                 least {stream_square_metres} m² here, so pick a point closer to one, or change \
                 one of the two numbers"
            ))
        })
    }

    fn properties(&self, measured: &MeasuredBasin) -> HashMap<String, Value> {
        let MeasuredBasin {
            basin,
            relief,
            cell_metres,
            outlet_moved_metres,
            flow_path_slope,
        } = measured;
        let square_metres = basin.cell_count as f64 * cell_metres.powi(2);
        let flow_path_metres = basin.longest_flow_path_length;
        let falls = *flow_path_slope > 0.0;
        let mut properties = HashMap::from([
            ("square_metres", json!(square_metres)),
            ("reaches_edge", json!(basin.reaches_edge)),
            ("outlet_moved_metres", json!(outlet_moved_metres)),
            ("mean_height", json!(relief.mean_height)),
            ("height_curve", json!(relief.height_curve)),
            ("mean_slope", json!(relief.mean_slope)),
            ("flow_path_metres", json!(flow_path_metres)),
            ("flow_path_slope", json!(flow_path_slope)),
            (
                "kirpich_minutes",
                json!(falls.then(|| kirpich_minutes(flow_path_metres, *flow_path_slope))),
            ),
        ]);
        if let Some(DesignStorm {
            rain_mm,
            curve_number,
        }) = self.settings.storm
        {
            let runoff_mm = curve_number_runoff_mm(rain_mm, curve_number);
            // the handbook has the formula for no other curve numbers
            let has_lag = (50.0..=95.0).contains(&curve_number);
            let lag = relief
                .mean_slope
                .filter(|slope| has_lag && *slope > 0.0)
                .map(|slope| watershed_lag_minutes(flow_path_metres, slope, curve_number));
            properties.extend([
                ("rain_mm", json!(rain_mm)),
                ("curve_number", json!(curve_number)),
                ("watershed_lag_minutes", json!(lag)),
                ("runoff_mm", json!(runoff_mm)),
                (
                    "runoff_cubic_metres",
                    json!(runoff_mm / 1000.0 * square_metres),
                ),
            ]);
        }
        properties
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect()
    }
}

struct MeasuredBasin {
    basin: Basin,
    relief: BasinRelief,
    cell_metres: f64,
    outlet_moved_metres: f64,
    flow_path_slope: f64,
}

fn slope_of_path(dem: &Raster, basin: &Basin) -> f64 {
    let height = |cell: Option<&GridCell>| {
        let cell = cell.expect("a flow path has its outlet");
        dem.data()[cell.row * dem.width() + cell.column]
    };
    let path = &basin.longest_flow_path;
    match path.len() {
        1 => 0.0,
        _ => (height(path.first()) - height(path.last())) / basin.longest_flow_path_length,
    }
}

impl Transform for BasinReport {
    fn identity(&self) -> String {
        format!("BasinReport {:?}", self.settings)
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
        self.data_bounds = area.data_bounds;
        let BasinReportSettings {
            crs,
            region,
            outlet,
            snap_metres,
            stream_square_metres,
            storm,
        } = &self.settings;
        check_crs_and_region("basin report", crs, region)?;
        check_ground_distances("basin report", crs)?;
        check_stream_threshold("basin report", *stream_square_metres)?;
        if !tile_contains(region, outlet.x, outlet.y) {
            return Err(Error::InvalidGraph(
                "basin report: the point is outside the area".into(),
            ));
        }
        if !(snap_metres.is_finite() && *snap_metres >= 0.0) {
            return Err(Error::InvalidGraph(format!(
                "basin report: snap_metres is {snap_metres}, not a distance"
            )));
        }
        if let Some(DesignStorm {
            rain_mm,
            curve_number,
        }) = storm
        {
            check_storm_rain("basin report", *rain_mm)?;
            check_curve_number("basin report", *curve_number)?;
        }
        Ok(())
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.settings.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let cell_metres = out.resolution * self.settings.crs.metres_per_unit()?;
        let (stream, basin) = {
            let directions = drained_flow_directions(
                out,
                input,
                self.data_bounds,
                DepressionRouting::default(),
            )?;
            let codes = directions.bands.band(0).expect("one band").to_raster()?;
            let mut codes = codes.into_owned();
            codes.cell_size = cell_metres;
            let stream = self.outlet_stream(&codes, out)?;
            (stream, basin_above(&codes, stream.cell))
        };
        let grid = input.raster()?.crop_to(&out.bbox);
        let mut dem = grid.band_within(0, self.data_bounds)?.into_owned();
        dem.cell_size = cell_metres;
        let measured = MeasuredBasin {
            relief: basin_relief(&dem, &basin),
            flow_path_slope: slope_of_path(&dem, &basin),
            cell_metres,
            outlet_moved_metres: stream.cells_away * cell_metres,
            basin,
        };
        drop(dem);
        let properties = self.properties(&measured);
        let MeasuredBasin { basin, .. } = measured;
        let center = |cell: &GridCell| {
            Coord::new(
                out.bbox.min_x + (cell.column as f64 + 0.5) * out.resolution,
                out.bbox.max_y - (cell.row as f64 + 0.5) * out.resolution,
            )
        };
        let flow_path = VectorFeature {
            id: 2,
            geometry: FeatureGeometry::LineString(LineString::new(
                basin.longest_flow_path.iter().map(center).collect(),
            )),
            properties: ["flow_path_metres", "flow_path_slope"]
                .map(|name| (name.to_string(), properties[name].clone()))
                .into(),
        };
        let has_flow_path = basin.longest_flow_path.len() > 1;
        let outline = class_outlines(basin.cells, out)?.into_values().flatten();
        let basin = VectorFeature {
            id: 1,
            geometry: FeatureGeometry::MultiPolygon(MultiPolygon::new(outline.collect())),
            properties,
        };
        let features = std::iter::once(basin).chain(has_flow_path.then_some(flow_path));
        Ok(Chunk::Vector(VectorChunk::new(
            features.collect(),
            out.bbox,
            out.resolution,
            grid.crs.clone(),
        )))
    }
}

pub(crate) fn check_storm_rain(element: &str, rain_mm: f64) -> Result<()> {
    if !(rain_mm.is_finite() && rain_mm > 0.0) {
        return Err(Error::InvalidGraph(format!(
            "{element}: the rain is {rain_mm} mm, and it has to be above 0"
        )));
    }
    Ok(())
}

pub(crate) fn check_curve_number(element: &str, curve_number: f64) -> Result<()> {
    if !(curve_number > 0.0 && curve_number <= 100.0) {
        return Err(Error::InvalidGraph(format!(
            "{element}: a curve number is above 0 and at most 100, and one here is {curve_number}"
        )));
    }
    Ok(())
}
