use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::elements::terrain::{GroundMetres, HALO_CELLS, crop, plan_with_halo};
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::{CellSpacing, TypedBand, profile_curvature, tangential_curvature};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Curvature {
    Profile,
    Tangential,
}

pub struct CurvatureBand {
    curvature: Curvature,
    ground_metres: Option<GroundMetres>,
    data_bounds: Option<Bbox>,
}

impl CurvatureBand {
    pub fn new(curvature: Curvature) -> CurvatureBand {
        CurvatureBand {
            curvature,
            ground_metres: None,
            data_bounds: None,
        }
    }
}

impl Transform for CurvatureBand {
    fn identity(&self) -> String {
        format!("Curvature {:?}", self.curvature)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            one_band(ValueKind::Continuous),
            ValueKind::Continuous,
            Dtype::F64,
        )
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        let Caps::Raster(raster) = input else {
            return Err(Error::Kind("raster"));
        };
        self.ground_metres = Some(GroundMetres::of(&raster.crs, area.extent)?);
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let ground = self
            .ground_metres
            .expect("the engine configures every transform before it computes");
        let spacing = CellSpacing {
            x: input.resolution * ground.per_x_unit,
            y: input.resolution * ground.per_y_unit,
        };
        let dem = input.band_within(0, self.data_bounds)?;
        let curved = match self.curvature {
            Curvature::Profile => profile_curvature(&dem, spacing),
            Curvature::Tangential => tangential_curvature(&dem, spacing),
        };
        crop(TypedBand::F64(curved), input, out)
    }
}
