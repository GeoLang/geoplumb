use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{BandKinds, Caps, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk, tile_contains};
use crate::element::{InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::error::{Error, Result};
use crate::resample::resample_to_grid;
use crate::window::{Bbox, WindowReq};
use terrano_core::viewshed;

// terrano's viewshed codes are 0 hidden and 1 visible
const VIEWSHED_DTYPE: Dtype = Dtype::U8 { nodata: Some(255) };

#[derive(Debug, Clone, Copy)]
pub struct Observer {
    pub x: f64,
    pub y: f64,
    pub height: f64,
}

pub struct Viewshed {
    observer: Observer,
    radius: f64,
    region: Option<Bbox>,
    data_bounds: Option<Bbox>,
}

impl Viewshed {
    pub fn new(observer: Observer, radius: f64) -> Viewshed {
        Viewshed {
            observer,
            radius,
            region: None,
            data_bounds: None,
        }
    }

    pub fn within(self, region: Bbox) -> Viewshed {
        Viewshed {
            region: Some(region),
            ..self
        }
    }
}

impl Transform for Viewshed {
    fn identity(&self) -> String {
        format!(
            "Viewshed observer_x={:?} observer_y={:?} observer_height={:?} radius={:?} region={:?}",
            self.observer.x, self.observer.y, self.observer.height, self.radius, self.region
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            one_band(ValueKind::Continuous),
            ValueKind::Categorical,
            VIEWSHED_DTYPE,
        )
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        let observer = [self.observer.x, self.observer.y, self.observer.height];
        if !observer.iter().all(|v| v.is_finite()) {
            return Err(Error::InvalidGraph(format!(
                "a viewshed needs a finite observer, got {observer:?}"
            )));
        }
        if !(self.radius.is_finite() && self.radius > 0.0) {
            return Err(Error::InvalidGraph(format!(
                "a viewshed needs a positive radius, got {}",
                self.radius
            )));
        }
        if let Some(region) = self.region
            && !tile_contains(&region, self.observer.x, self.observer.y)
        {
            return Err(Error::InvalidGraph(format!(
                "the viewshed observer at {}, {} is outside the region {region:?}",
                self.observer.x, self.observer.y
            )));
        }
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn region(&self) -> Option<Bbox> {
        let disc = Bbox::new(
            self.observer.x - self.radius,
            self.observer.y - self.radius,
            self.observer.x + self.radius,
            self.observer.y + self.radius,
        );
        let bounds = [self.region, self.data_bounds].into_iter().flatten();
        Some(bounds.fold(disc, |seen, bounds| {
            seen.intersection(&bounds).unwrap_or(seen)
        }))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let mut dem = input.band_within(0, self.data_bounds)?.into_owned();
        let metres_per_unit = input.crs.metres_per_unit()?;
        dem.cell_size = input.resolution * metres_per_unit;
        let columns = (out.bbox.width() / out.resolution).round() as usize;
        let rows = (out.bbox.height() / out.resolution).round() as usize;
        let column = ((self.observer.x - input.bbox.min_x) / input.resolution).floor() as usize;
        let row = ((input.bbox.max_y - self.observer.y) / input.resolution).floor() as usize;
        let seen = viewshed(
            &dem,
            row,
            column,
            self.observer.height,
            self.radius * metres_per_unit,
        );
        let disc = RasterChunk {
            bands: RasterBands::new(vec![narrowed_raster(VIEWSHED_DTYPE, &seen)?])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(resample_to_grid(
            &disc,
            &out.bbox,
            columns,
            rows,
            &BandKinds::from(ValueKind::Categorical),
        )?))
    }
}
