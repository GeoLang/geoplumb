use crate::caps::{Caps, Constraint, Crs, ValueKind};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    DepressionRouting, check_crs_and_region, check_stream_threshold, projected_dem, stream_orders,
    with_band,
};
use crate::error::Result;
use crate::window::{Bbox, WindowReq};
use terrano_core::height_above_drainage;

pub struct HeightAboveDrainage {
    crs: Crs,
    region: Bbox,
    threshold: f64,
    data_bounds: Option<Bbox>,
}

impl HeightAboveDrainage {
    pub fn new(crs: Crs, region: Bbox, threshold: f64) -> HeightAboveDrainage {
        HeightAboveDrainage {
            crs,
            region,
            threshold,
            data_bounds: None,
        }
    }
}

impl Transform for HeightAboveDrainage {
    fn identity(&self) -> String {
        format!(
            "HeightAboveDrainage crs={:?} region={:?} threshold={:?}",
            self.crs, self.region, self.threshold
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Continuous)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_stream_threshold("height above drainage", self.threshold)?;
        check_crs_and_region("height above drainage", &self.crs, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let (directions, orders) = stream_orders(
            out,
            input,
            self.data_bounds,
            DepressionRouting::default(),
            self.threshold,
        )?;
        let dem = input.raster()?.crop_to(&out.bbox);
        let heights = height_above_drainage(
            &*dem.band_within(0, self.data_bounds)?,
            &*directions.bands.band(0).expect("one band").to_raster()?,
            &orders,
        );
        Ok(with_band(directions, heights))
    }
}
