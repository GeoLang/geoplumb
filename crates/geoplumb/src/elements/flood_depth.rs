use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::elements::sieve::region_within_input_extent;
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::flood_depth;
use topoi_core::Coord;

pub struct FloodDepth {
    water_level: f64,
    starting_points: Vec<Coord>,
    region: Option<Bbox>,
    data_bounds: Option<Bbox>,
    base_resolution: f64,
}

impl FloodDepth {
    pub fn new(water_level: f64, starting_points: Vec<Coord>, region: Option<Bbox>) -> FloodDepth {
        FloodDepth {
            water_level,
            starting_points,
            region,
            data_bounds: None,
            base_resolution: f64::INFINITY,
        }
    }
}

impl Transform for FloodDepth {
    fn identity(&self) -> String {
        let points: Vec<(f64, f64)> = self.starting_points.iter().map(|p| (p.x, p.y)).collect();
        format!(
            "FloodDepth water_level={:?} starting_points={points:?} region={:?}",
            self.water_level, self.region
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            one_band(ValueKind::Continuous),
            ValueKind::Continuous,
            Dtype::F32,
        )
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.base_resolution = area.grid.base_resolution;
        if !self.water_level.is_finite() {
            return Err(Error::InvalidGraph(format!(
                "flood depth needs a finite water level, got {}",
                self.water_level
            )));
        }
        if self.starting_points.is_empty() {
            return Err(Error::InvalidGraph(
                "flood depth needs at least one starting point".into(),
            ));
        }
        let region = region_within_input_extent("flood depth", self.region, area)?;
        for &Coord { x, y } in &self.starting_points {
            let inside =
                x >= region.min_x && x < region.max_x && y > region.min_y && y <= region.max_y;
            if !inside {
                return Err(Error::InvalidGraph(format!(
                    "flood depth starting point {x}, {y} is outside the region {region:?}"
                )));
            }
        }
        self.region = Some(region);
        Ok(())
    }

    fn region(&self) -> Option<Bbox> {
        self.region
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let dem = input.band_within(0, self.data_bounds)?;
        let mut starting_cells = Vec::with_capacity(self.starting_points.len());
        for &Coord { x, y } in &self.starting_points {
            let row = ((input.bbox.max_y - y) / input.resolution).floor() as usize;
            let column = ((x - input.bbox.min_x) / input.resolution).floor() as usize;
            let ground = dem.get(row, column).filter(|&value| !dem.is_nodata(value));
            let is_dry = ground.is_none_or(|ground| ground >= self.water_level);
            if is_dry && input.resolution <= self.base_resolution {
                return Err(Error::DryStartingPoint {
                    x,
                    y,
                    ground,
                    water_level: self.water_level,
                });
            }
            starting_cells.push((row, column));
        }
        let depths = flood_depth(&dem, self.water_level, &starting_cells);
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(vec![narrowed_raster(Dtype::F32, &depths)?])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
