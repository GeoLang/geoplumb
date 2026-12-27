use crate::caps::{Caps, Constraint};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::points::{gridded_points_constraint, node_grid_chunk, node_window};
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};
use nubis_core::{SplineSettings, spline_with_tension};

// spline_with_tension takes 40 s and 730 MB for a million points on 4 cores, again at every level pulled
const MAX_POINTS: usize = 1_000_000;

pub struct Spline {
    settings: SplineSettings,
    resolution: Option<f64>,
    input_resolution: f64,
    region: Option<Bbox>,
}

impl Spline {
    pub fn new(settings: SplineSettings, resolution: Option<f64>) -> Result<Spline> {
        if let Some(resolution) = resolution
            && !(resolution.is_finite() && resolution > 0.0)
        {
            return Err(Error::InvalidGraph(format!(
                "spline resolution has to be positive, got {resolution}"
            )));
        }
        Ok(Spline {
            settings,
            resolution,
            input_resolution: f64::NAN,
            region: None,
        })
    }
}

impl Transform for Spline {
    fn identity(&self) -> String {
        format!("{:?} resolution={:?}", self.settings, self.resolution)
    }

    fn constraint(&self) -> Constraint {
        gridded_points_constraint()
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        let crs = input.crs();
        let geographic = crs
            .is_geographic()
            .map_err(|e| Error::InvalidGraph(format!("spline: {e}")))?;
        if geographic {
            return Err(Error::InvalidGraph(format!(
                "spline needs points in a projected crs, {crs} is longitude and latitude"
            )));
        }
        let extent = area.extent.ok_or_else(|| {
            Error::InvalidGraph("spline needs a point source with a known extent".into())
        })?;
        self.input_resolution = area.grid.base_resolution;
        let resolution = self.resolution.unwrap_or(self.input_resolution);
        // points on one line have an extent without width or height
        self.region = Some(Bbox::new(
            extent.min_x,
            extent.min_y.min(extent.max_y - resolution),
            extent.max_x.max(extent.min_x + resolution),
            extent.max_y,
        ));
        Ok(())
    }

    fn output_grid(
        &self,
        input: &GridSpec,
        _input_extent: Option<Bbox>,
    ) -> Result<(GridSpec, Option<Bbox>)> {
        let grid = GridSpec {
            base_resolution: self.resolution.unwrap_or(input.base_resolution),
            ..*input
        };
        Ok((grid, self.region))
    }

    fn region(&self) -> Option<Bbox> {
        self.region
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        // LasSrc thins its points above its base resolution, and a point on a window's east or south edge is outside the window
        Ok(out.with_window(
            out.bbox.expand(self.input_resolution),
            self.input_resolution,
        ))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.points()?;
        let points = &input.points;
        if points.len() > MAX_POINTS {
            return Err(Error::Source(format!(
                "spline takes at most {MAX_POINTS} points, the source has {}, thin it first",
                points.len()
            )));
        }
        let grid = spline_with_tension(points, &self.settings, &node_window(out))
            .map_err(|e| Error::Source(e.to_string()))?;
        Ok(node_grid_chunk(out, &grid, input.crs.clone()))
    }
}
