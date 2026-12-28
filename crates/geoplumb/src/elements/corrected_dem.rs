use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    DepressionRouting, check_crs_and_region, drained_dem, projected_dem,
};
use crate::error::Result;
use crate::window::{Bbox, WindowReq};

pub struct CorrectedDem {
    crs: Crs,
    region: Bbox,
    depressions: DepressionRouting,
    data_bounds: Option<Bbox>,
}

impl CorrectedDem {
    pub fn new(crs: Crs, region: Bbox, depressions: DepressionRouting) -> CorrectedDem {
        CorrectedDem {
            crs,
            region,
            depressions,
            data_bounds: None,
        }
    }
}

impl Transform for CorrectedDem {
    fn identity(&self) -> String {
        format!(
            "CorrectedDem crs={:?} region={:?} depressions={:?}",
            self.crs, self.region, self.depressions
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("corrected dem", &self.crs, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        drained_dem(out, input, self.data_bounds, self.depressions).map(Chunk::Raster)
    }
}
