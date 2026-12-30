use crate::bands::RasterBands;
use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::carve_lines::{WideLine, check_lines_touch, digest_of_lines, points_on_grid};
use crate::elements::hydrology::{check_crs_and_region, check_ground_distances, projected_dem};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::{Crest, Wall, raise_walls};

pub struct RaiseWalls {
    crs: Crs,
    region: Bbox,
    lines: Vec<WideLine>,
    crest: Crest,
    data_bounds: Option<Bbox>,
    base_resolution: f64,
}

impl RaiseWalls {
    pub fn new(crs: Crs, region: Bbox, lines: Vec<WideLine>, crest: Crest) -> RaiseWalls {
        RaiseWalls {
            crs,
            region,
            lines,
            crest,
            data_bounds: None,
            base_resolution: f64::INFINITY,
        }
    }
}

fn check_crest(crest: Crest) -> Result<()> {
    // over the highest dikes and walls, so that most levels above the sea sent as a height are refused
    const MOST_HEIGHT_METRES: f64 = 100.0;
    match crest {
        Crest::AboveGround(height) if !(height > 0.0 && height <= MOST_HEIGHT_METRES) => {
            Err(Error::InvalidGraph(format!(
                "raise walls: a height above the ground is above 0 and at most {MOST_HEIGHT_METRES} m, got {height}. A level above the sea is measured from sea_level"
            )))
        }
        Crest::AboveSeaLevel(level) if !level.is_finite() => Err(Error::InvalidGraph(format!(
            "raise walls: the level of the top is {level}"
        ))),
        _ => Ok(()),
    }
}

impl Transform for RaiseWalls {
    fn identity(&self) -> String {
        let widths: Vec<f64> = self.lines.iter().map(|line| line.width_metres).collect();
        format!(
            "RaiseWalls crs={:?} region={:?} crest={:?} lines={:016x} widths={widths:?}",
            self.crs,
            self.region,
            self.crest,
            digest_of_lines(self.lines.iter().map(|line| &line.line)),
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.base_resolution = area.grid.base_resolution;
        check_crs_and_region("raise walls", &self.crs, &self.region)?;
        check_ground_distances("raise walls", &self.crs)?;
        check_crest(self.crest)?;
        let lines = self.lines.iter().map(|line| &line.line);
        check_lines_touch("raise walls", lines, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let chunk = input.raster()?.crop_to(&out.bbox);
        let dem = chunk.band_within(0, self.data_bounds)?;
        let cell_metres = out.resolution * self.crs.metres_per_unit()?;
        let walls: Vec<Wall> = self
            .lines
            .iter()
            .map(|WideLine { line, width_metres }| Wall {
                corners: points_on_grid(line, out),
                width_cells: width_metres / cell_metres,
            })
            .collect();
        let raised = raise_walls(&dem, &walls, self.crest);
        let is_same = |(before, after): (&f64, &f64)| before == after || dem.is_nodata(*before);
        // coarse cells average the low ground away that a wall stands on
        let is_finest = out.resolution <= self.base_resolution;
        if is_finest && dem.data().iter().zip(raised.data()).all(is_same) {
            return Err(Error::NoWallAboveGround(match self.crest {
                Crest::AboveGround(_) => "no cell under the lines has a height".into(),
                Crest::AboveSeaLevel(level) => {
                    format!(
                        "the ground under the lines is nowhere below their top at {level} m above sea level"
                    )
                }
            }));
        }
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![raised])?,
            ..chunk
        }))
    }
}
