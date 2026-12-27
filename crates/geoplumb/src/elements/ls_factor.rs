use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    DepressionRouting, check_crs_and_region, check_ground_distances, drained_dem, projected_dem,
    with_band,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::ls_factor;

pub struct LsFactor {
    crs: Crs,
    region: Bbox,
    longest_slope_metres: f64,
    data_bounds: Option<Bbox>,
}

impl LsFactor {
    pub fn new(crs: Crs, region: Bbox, longest_slope_metres: f64) -> LsFactor {
        LsFactor {
            crs,
            region,
            longest_slope_metres,
            data_bounds: None,
        }
    }
}

impl Transform for LsFactor {
    fn identity(&self) -> String {
        format!(
            "LsFactor crs={:?} region={:?} longest_slope_metres={:?}",
            self.crs, self.region, self.longest_slope_metres
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        let longest = self.longest_slope_metres;
        if !(longest.is_finite() && longest > 0.0) {
            return Err(Error::InvalidGraph(format!(
                "ls factor needs a positive longest slope in metres, got {longest}"
            )));
        }
        check_crs_and_region("ls factor", &self.crs, &self.region)?;
        check_ground_distances("ls factor", &self.crs)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let drained = drained_dem(out, input, self.data_bounds, DepressionRouting::default())?;
        let ground = input.raster()?.crop_to(&out.bbox);
        let mut dem = ground.band_within(0, self.data_bounds)?.into_owned();
        dem.cell_size = ground.resolution * self.crs.metres_per_unit()?;
        let factors = ls_factor(
            &dem,
            &*drained.bands.band(0).expect("one band").to_raster()?,
            self.longest_slope_metres,
        );
        Ok(with_band(drained, factors))
    }
}
