use crate::bands::RasterBands;
use crate::caps::{Caps, CapsSet, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::error::Result;
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::{DespeckleFilter, Raster, despeckle};

pub struct Despeckle {
    filter: DespeckleFilter,
    radius: u32,
    input: Option<InputArea>,
}

impl Despeckle {
    pub fn new(filter: DespeckleFilter, radius: u32) -> Result<Despeckle> {
        // terrano checks looks and deramp before it reads any cell
        despeckle(&Raster::new(0, 0, 1.0, f64::NAN), 0, filter)?;
        Ok(Despeckle {
            filter,
            radius,
            input: None,
        })
    }

    fn halo(&self, resolution: f64) -> f64 {
        f64::from(self.radius) * resolution
    }

    fn filter_at(&self, resolution: f64, base_resolution: f64) -> DespeckleFilter {
        let averaged_pixels = (resolution / base_resolution).powi(2);
        match self.filter {
            DespeckleFilter::Lee { looks } => DespeckleFilter::Lee {
                looks: looks * averaged_pixels,
            },
            DespeckleFilter::Kuan { looks } => DespeckleFilter::Kuan {
                looks: looks * averaged_pixels,
            },
            DespeckleFilter::GammaMap { looks } => DespeckleFilter::GammaMap {
                looks: looks * averaged_pixels,
            },
            DespeckleFilter::Frost { deramp } => DespeckleFilter::Frost { deramp },
        }
    }
}

impl Transform for Despeckle {
    fn identity(&self) -> String {
        format!("Despeckle filter={:?} radius={}", self.filter, self.radius)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            CapsSet::any_raster(),
            ValueKind::Continuous,
            Dtype::F64,
        )
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.input = Some(area);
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
        let area = self
            .input
            .expect("the engine configures before it computes");
        let filter = self.filter_at(input.resolution, area.grid.base_resolution);
        let bands = (0..input.bands.band_count())
            .map(|band| {
                let power = input.band_within(band, area.data_bounds)?;
                Ok(despeckle(&power, self.radius as usize, filter)?)
            })
            .collect::<Result<Vec<_>>>()?;
        let full = RasterChunk {
            bands: RasterBands::from_rasters(bands)?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(full.crop_to(&out.bbox)))
    }
}
