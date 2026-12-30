use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::elements::terrain::GroundMetres;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::{CellSpacing, Raster, SMOOTH_TERRAIN_REACH_CELLS, smooth_terrain};

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SmoothingStrength {
    Light,
    #[default]
    Medium,
    Strong,
}

impl SmoothingStrength {
    fn widest_angle_degrees(self) -> f64 {
        match self {
            SmoothingStrength::Light => 10.0,
            SmoothingStrength::Medium => 20.0,
            SmoothingStrength::Strong => 45.0,
        }
    }
}

fn margin(resolution: f64) -> f64 {
    SMOOTH_TERRAIN_REACH_CELLS as f64 * resolution
}

pub struct SmoothTerrain {
    strength: SmoothingStrength,
    largest_change: f64,
    ground_metres: Option<GroundMetres>,
    data_bounds: Option<Bbox>,
}

impl SmoothTerrain {
    pub fn new(strength: SmoothingStrength, largest_change: f64) -> Result<SmoothTerrain> {
        // terrano checks the settings before it reads any cell
        let spacing = CellSpacing { x: 1.0, y: 1.0 };
        let no_cells = Raster::new(0, 0, 1.0, f64::NAN);
        let angle = strength.widest_angle_degrees();
        smooth_terrain(&no_cells, spacing, angle, largest_change)?;
        Ok(SmoothTerrain {
            strength,
            largest_change,
            ground_metres: None,
            data_bounds: None,
        })
    }
}

impl Transform for SmoothTerrain {
    fn identity(&self) -> String {
        format!(
            "SmoothTerrain strength={:?} largest_change={:?}",
            self.strength, self.largest_change
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            one_band(ValueKind::Continuous),
            ValueKind::Continuous,
            Dtype::F32,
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
        let widened = out.bbox.expand(margin(out.resolution));
        Ok(out.with_window(widened, out.resolution))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(margin(resolution)))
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
        let smoothed = smooth_terrain(
            &dem,
            spacing,
            self.strength.widest_angle_degrees(),
            self.largest_change,
        )?;
        let full = RasterChunk {
            bands: RasterBands::new(vec![narrowed_raster(Dtype::F32, &smoothed)?])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(full.crop_to(&out.bbox)))
    }
}
