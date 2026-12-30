use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    DepressionRouting, check_crs_and_region, check_ground_distances, drained_dem, projected_dem,
    with_band,
};
use crate::error::Result;
use crate::window::{Bbox, WindowReq};
use terrano_core::wetness_index;

pub struct WetnessIndex {
    crs: Crs,
    region: Bbox,
    data_bounds: Option<Bbox>,
}

impl WetnessIndex {
    pub fn new(crs: Crs, region: Bbox) -> WetnessIndex {
        WetnessIndex {
            crs,
            region,
            data_bounds: None,
        }
    }
}

impl Transform for WetnessIndex {
    fn identity(&self) -> String {
        format!("WetnessIndex crs={:?} region={:?}", self.crs, self.region)
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("wetness index", &self.crs, &self.region)?;
        check_ground_distances("wetness index", &self.crs)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let drained = drained_dem(out, input, self.data_bounds, DepressionRouting::default())?;
        let mut elevations = drained
            .bands
            .band(0)
            .expect("one band")
            .to_raster()?
            .into_owned();
        elevations.cell_size = drained.resolution * self.crs.metres_per_unit()?;
        let indices = wetness_index(&elevations);
        Ok(with_band(drained, indices))
    }
}
