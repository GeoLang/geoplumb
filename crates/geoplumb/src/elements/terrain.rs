//! terrain derivatives over terrano kernels. both use a 3x3 neighborhood,
//! so the upstream plan widens the window by one cell of halo and compute
//! crops it back off, which is what keeps chunk borders seam-free

use crate::bands::RasterBands;
use crate::caps::{CapsPattern, CapsSet, Constraint, Dtype, RasterPattern, SetField, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use std::borrow::Cow;
use terrano_core::Raster;

const HALO_CELLS: f64 = 1.0;

fn single_band() -> CapsSet {
    CapsSet::one(CapsPattern::Raster(RasterPattern {
        bands: SetField::one(1),
        ..RasterPattern::default()
    }))
}

fn plan_with_halo(out: &WindowReq) -> WindowReq {
    out.with_window(out.bbox.expand(HALO_CELLS * out.resolution), out.resolution)
}

fn crop(result: Raster, input: &RasterChunk, out: &WindowReq) -> Result<Chunk> {
    let full = RasterChunk {
        bands: RasterBands::from_rasters(vec![result]).expect("one band"),
        bbox: input.bbox,
        resolution: input.resolution,
        crs: input.crs.clone(),
    };
    Ok(Chunk::Raster(full.crop_to(&out.bbox)))
}

fn dem_band(input: &RasterChunk) -> Result<Cow<'_, Raster>> {
    let band = input.bands.band(0);
    Ok(band
        .ok_or(Error::Source("empty input chunk".into()))?
        .to_raster())
}

pub struct Hillshade {
    pub azimuth: f64,
    pub altitude: f64,
}

impl Hillshade {
    pub fn new(azimuth: f64, altitude: f64) -> Self {
        Hillshade { azimuth, altitude }
    }
}

impl Transform for Hillshade {
    fn identity(&self) -> String {
        format!(
            "Hillshade azimuth={:?} altitude={:?}",
            self.azimuth, self.altitude
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(single_band(), ValueKind::Continuous, Dtype::F64)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let shaded = terrano_core::hillshade(&*dem_band(input)?, self.azimuth, self.altitude);
        crop(shaded, input, out)
    }
}

pub struct Slope;

impl Transform for Slope {
    fn identity(&self) -> String {
        "Slope".into()
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(single_band(), ValueKind::Continuous, Dtype::F64)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let sloped = terrano_core::slope(&*dem_band(input)?);
        crop(sloped, input, out)
    }
}

/// downslope direction in degrees. a flat cell has no direction, so it
/// comes out nodata rather than pointing north
pub struct Aspect;

impl Transform for Aspect {
    fn identity(&self) -> String {
        "Aspect".into()
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(single_band(), ValueKind::Continuous, Dtype::F64)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let faced = terrano_core::aspect(&*dem_band(input)?);
        crop(faced, input, out)
    }
}
