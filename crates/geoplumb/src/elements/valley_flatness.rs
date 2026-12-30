use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    check_crs_and_region, check_ground_distances, projected_dem, with_band,
};
use crate::error::Result;
use crate::window::{Bbox, WindowReq};
use terrano_core::valley_flatness;

pub struct ValleyFlatness {
    crs: Crs,
    region: Bbox,
    data_bounds: Option<Bbox>,
}

impl ValleyFlatness {
    pub fn new(crs: Crs, region: Bbox) -> ValleyFlatness {
        ValleyFlatness {
            crs,
            region,
            data_bounds: None,
        }
    }
}

impl Transform for ValleyFlatness {
    fn identity(&self) -> String {
        format!("ValleyFlatness crs={:?} region={:?}", self.crs, self.region)
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("valley flatness", &self.crs, &self.region)?;
        check_ground_distances("valley flatness", &self.crs)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let ground = input.raster()?.crop_to(&out.bbox);
        let mut dem = ground.band_within(0, self.data_bounds)?.into_owned();
        dem.cell_size = ground.resolution * self.crs.metres_per_unit()?;
        let index = valley_flatness(&dem)?;
        Ok(with_band(ground, index))
    }
}
