use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::forest_fragmentation;

const FRAGMENT_DTYPE: Dtype = Dtype::U8 { nodata: Some(255) };

pub struct ForestFragmentation {
    forest_classes: Vec<f64>,
    radius: u32,
    data_bounds: Option<Bbox>,
}

impl ForestFragmentation {
    pub fn new(forest_classes: Vec<f64>, radius: u32) -> ForestFragmentation {
        ForestFragmentation {
            forest_classes,
            radius,
            data_bounds: None,
        }
    }

    fn halo(&self, resolution: f64) -> f64 {
        f64::from(self.radius) * resolution
    }
}

impl Transform for ForestFragmentation {
    fn identity(&self) -> String {
        format!(
            "ForestFragmentation forest_classes={:?} radius={}",
            self.forest_classes, self.radius
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            one_band(ValueKind::Categorical),
            ValueKind::Categorical,
            FRAGMENT_DTYPE,
        )
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        if self.forest_classes.is_empty() || self.radius == 0 {
            return Err(Error::InvalidGraph(
                "forest_fragmentation needs a class that is forest and a radius of 1 or more"
                    .into(),
            ));
        }
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(out.with_window(out.bbox.expand(self.halo(out.resolution)), out.resolution))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(self.halo(resolution)))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let classes = input.band_within(0, self.data_bounds)?;
        let is_forest = |class: f64| self.forest_classes.contains(&class);
        let fragments = forest_fragmentation(&classes, is_forest, self.radius as usize);
        let with_halo = RasterChunk {
            bands: RasterBands::new(vec![narrowed_raster(FRAGMENT_DTYPE, &fragments)?])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(with_halo.crop_to(&out.bbox)))
    }
}
