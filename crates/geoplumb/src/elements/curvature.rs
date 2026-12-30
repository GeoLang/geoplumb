use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::Chunk;
use crate::element::{InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::elements::terrain::{GroundMetres, HALO_CELLS, crop, plan_with_halo};
use crate::elements::terrain_position::{
    check_farthest_cell, check_nearest_cell, plan_with_window, widened_by, window_reaching,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::{
    CellSpacing, TypedBand, fitted_profile_curvature, fitted_tangential_curvature,
    profile_curvature, tangential_curvature,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Curvature {
    Profile,
    Tangential,
}

pub struct CurvatureBand {
    curvature: Curvature,
    // the eight neighbours without one
    distance_metres: Option<f64>,
    ground_metres: Option<GroundMetres>,
    data_bounds: Option<Bbox>,
}

impl CurvatureBand {
    pub fn new(curvature: Curvature) -> CurvatureBand {
        CurvatureBand {
            curvature,
            distance_metres: None,
            ground_metres: None,
            data_bounds: None,
        }
    }

    pub fn within_distance(self, metres: f64) -> CurvatureBand {
        CurvatureBand {
            distance_metres: Some(metres),
            ..self
        }
    }

    fn cell_spacing(&self, resolution: f64) -> CellSpacing {
        self.ground_metres
            .expect("the engine configures every transform before it plans")
            .cell_spacing(resolution)
    }
}

impl Transform for CurvatureBand {
    fn identity(&self) -> String {
        format!(
            "Curvature {:?} distance_metres={:?}",
            self.curvature, self.distance_metres
        )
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
        match self.distance_metres {
            Some(distance) => check_nearest_cell(
                "curvature",
                distance,
                self.cell_spacing(area.grid.base_resolution),
            ),
            None => Ok(()),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        let Some(distance) = self.distance_metres else {
            return Ok(plan_with_halo(out));
        };
        let cell = self.cell_spacing(out.resolution);
        check_farthest_cell("curvature distance_metres", distance, cell)?;
        Ok(plan_with_window(
            out,
            window_reaching(distance, cell),
            self.data_bounds,
        ))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(match self.distance_metres {
            Some(distance) => {
                let window = window_reaching(distance, self.cell_spacing(resolution));
                widened_by(dirty, window, resolution)
            }
            None => dirty.expand(HALO_CELLS * resolution),
        })
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let spacing = self.cell_spacing(input.resolution);
        let dem = input.band_within(0, self.data_bounds)?;
        let curved = match self.distance_metres {
            Some(distance) => {
                let window = window_reaching(distance, spacing);
                let cells = input.cells_overlapping(&out.bbox);
                match self.curvature {
                    Curvature::Profile => fitted_profile_curvature(&dem, spacing, window, &cells)?,
                    Curvature::Tangential => {
                        fitted_tangential_curvature(&dem, spacing, window, &cells)?
                    }
                }
            }
            None => match self.curvature {
                Curvature::Profile => profile_curvature(&dem, spacing),
                Curvature::Tangential => tangential_curvature(&dem, spacing),
            },
        };
        crop(TypedBand::F64(curved), input, out)
    }
}
