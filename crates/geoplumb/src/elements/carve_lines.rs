use crate::bands::RasterBands;
use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::{Chunk, RasterChunk, clip_geometry};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{check_crs_and_region, check_ground_distances, projected_dem};
use crate::error::{Error, Result};
use crate::spill::{Fnv1a, write_geometry};
use crate::window::{Bbox, WindowReq};
use terrano_core::{GridPoint, LineToCarve, carve_lines};
use topoi_core::LineString;
use topoi_core::geojson::FeatureGeometry;

#[derive(Debug, Clone)]
pub struct WideLine {
    // in the crs of the dem
    pub line: LineString,
    pub width_metres: f64,
}

pub struct CarveLines {
    crs: Crs,
    region: Bbox,
    lines: Vec<WideLine>,
    extra_depth: f64,
    data_bounds: Option<Bbox>,
}

impl CarveLines {
    pub fn new(crs: Crs, region: Bbox, lines: Vec<WideLine>, extra_depth: f64) -> CarveLines {
        CarveLines {
            crs,
            region,
            lines,
            extra_depth,
            data_bounds: None,
        }
    }
}

pub(crate) fn digest_of_lines<'a>(lines: impl Iterator<Item = &'a LineString>) -> u64 {
    let mut digest = Fnv1a::new();
    for line in lines {
        write_geometry(&mut digest, &FeatureGeometry::LineString(line.clone()))
            .expect("hashing never fails");
    }
    digest.finish()
}

pub(crate) fn check_lines_touch<'a>(
    element: &str,
    lines: impl IntoIterator<Item = &'a LineString>,
    region: &Bbox,
) -> Result<()> {
    let touches = |line: &LineString| {
        !clip_geometry(&FeatureGeometry::LineString(line.clone()), region).is_empty()
    };
    match lines.into_iter().any(touches) {
        true => Ok(()),
        false => Err(Error::InvalidGraph(format!(
            "{element}: none of the lines is in the area"
        ))),
    }
}

pub(crate) fn points_on_grid(line: &LineString, out: &WindowReq) -> Vec<GridPoint> {
    let on_grid = |corner: &topoi_core::Coord| GridPoint {
        column: (corner.x - out.bbox.min_x) / out.resolution,
        row: (out.bbox.max_y - corner.y) / out.resolution,
    };
    line.coords().iter().map(on_grid).collect()
}

impl Transform for CarveLines {
    fn identity(&self) -> String {
        let widths: Vec<f64> = self.lines.iter().map(|line| line.width_metres).collect();
        format!(
            "CarveLines crs={:?} region={:?} extra_depth={:?} lines={:016x} widths={widths:?}",
            self.crs,
            self.region,
            self.extra_depth,
            digest_of_lines(self.lines.iter().map(|line| &line.line)),
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("carve lines", &self.crs, &self.region)?;
        check_ground_distances("carve lines", &self.crs)?;
        if !(self.extra_depth.is_finite() && self.extra_depth >= 0.0) {
            return Err(Error::InvalidGraph(format!(
                "carve lines: the extra depth is {}, and it has to be 0 or more",
                self.extra_depth
            )));
        }
        let lines = self.lines.iter().map(|line| &line.line);
        check_lines_touch("carve lines", lines, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let dem = input.raster()?.crop_to(&out.bbox);
        let cell_metres = out.resolution * self.crs.metres_per_unit()?;
        let lines: Vec<LineToCarve> = self
            .lines
            .iter()
            .map(|WideLine { line, width_metres }| LineToCarve {
                corners: points_on_grid(line, out),
                width_cells: width_metres / cell_metres,
            })
            .collect();
        let carved = carve_lines(
            &*dem.band_within(0, self.data_bounds)?,
            &lines,
            self.extra_depth,
        );
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![carved])?,
            ..dem
        }))
    }
}
