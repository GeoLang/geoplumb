//! in-memory raster source. the whole dataset is held resident (a geotiff is
//! fetched or read once at open) and windows are served by block decimation
//! per ladder level, the block mean for continuous bands and its mode for
//! categorical ones. for tiled cogs use CogSrc, which reads windows without
//! holding the file

use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::error::Result;
use crate::resample::reduce_block;
use crate::spill::Fnv1a;
use crate::window::{Bbox, GridSpec, WindowReq};
use futures::future::BoxFuture;
use terrano_core::{BandedRaster, GeoTiffMetadata, Raster, read_geotiff_bands};

pub struct RasterSrc {
    data: BandedRaster,
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
    crs: Crs,
    value_kinds: BandKinds,
}

impl RasterSrc {
    pub fn new(
        data: BandedRaster,
        origin_x: f64,
        origin_y: f64,
        crs: Crs,
        value_kinds: impl Into<BandKinds>,
    ) -> Self {
        let value_kinds = value_kinds.into();
        assert!(
            value_kinds.fits(data.band_count()),
            "{value_kinds:?} for {} bands",
            data.band_count()
        );
        let base_resolution = data.cell_size();
        RasterSrc {
            data,
            origin_x,
            origin_y,
            base_resolution,
            crs,
            value_kinds,
        }
    }

    pub fn from_geotiff(bytes: &[u8], value_kinds: impl Into<BandKinds>) -> Result<Self> {
        let (data, meta): (BandedRaster, GeoTiffMetadata) = read_geotiff_bands(bytes)?;
        Ok(RasterSrc::new(
            data,
            meta.origin_x,
            meta.origin_y,
            Crs::from_geo_keys(&meta.geo_keys)?,
            value_kinds,
        ))
    }

    fn sample_level(&self, req: &WindowReq) -> RasterChunk {
        let factor = (req.resolution / self.base_resolution).round().max(1.0) as usize;
        let res = req.resolution;
        let cols = (req.bbox.width() / res).round() as usize;
        let rows = (req.bbox.height() / res).round() as usize;
        let bands: Vec<Raster> = self
            .data
            .bands()
            .iter()
            .enumerate()
            .map(|(bi, band)| {
                let value_kind = self.value_kinds.band(bi);
                let nodata = band.nodata;
                let mut out = vec![nodata; cols * rows];
                let mut block = Vec::with_capacity(factor * factor);
                for row in 0..rows {
                    for col in 0..cols {
                        let x0 = req.bbox.min_x + col as f64 * res;
                        let y0 = req.bbox.max_y - row as f64 * res;
                        let src_col = ((x0 - self.origin_x) / self.base_resolution).round() as i64;
                        let src_row = ((self.origin_y - y0) / self.base_resolution).round() as i64;
                        // clamp the block to the raster up front so far-outside
                        // windows cost nothing
                        let r0 = src_row.max(0) as usize;
                        let r1 = (src_row + factor as i64).clamp(0, band.height() as i64) as usize;
                        let c0 = src_col.max(0) as usize;
                        let c1 = (src_col + factor as i64).clamp(0, band.width() as i64) as usize;
                        block.clear();
                        for rr in r0..r1 {
                            for cc in c0..c1 {
                                let v = band.data()[rr * band.width() + cc];
                                if !band.is_nodata(v) && v.is_finite() {
                                    block.push(v);
                                }
                            }
                        }
                        out[row * cols + col] =
                            reduce_block(value_kind, &mut block).unwrap_or(nodata);
                    }
                }
                Raster::from_vec(cols, rows, out, res, nodata).expect("level dims")
            })
            .collect();
        RasterChunk {
            bands: RasterBands::from_rasters(bands).expect("uniform bands"),
            bbox: req.bbox,
            resolution: res,
            crs: self.crs.clone(),
        }
    }
}

impl Source for RasterSrc {
    fn identity(&self) -> String {
        let mut digest = Fnv1a::new();
        for band in self.data.bands() {
            digest.update(&(band.width() as u64).to_le_bytes());
            digest.update(&(band.height() as u64).to_le_bytes());
            digest.update(&band.nodata.to_le_bytes());
            for v in band.data() {
                digest.update(&v.to_le_bytes());
            }
        }
        format!(
            "RasterSrc bands={} origin_x={:?} origin_y={:?} base_resolution={:?} crs={:?} value_kinds={:?} content={:016x}",
            self.data.band_count(),
            self.origin_x,
            self.origin_y,
            self.base_resolution,
            self.crs,
            self.value_kinds,
            digest.finish()
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
            bands: SetField::one(self.data.band_count() as u16),
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.base_resolution),
            chunk_px: SetField::Any,
            value_kinds: SetField::one(self.value_kinds.clone()),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            base_resolution: self.base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        let width = self.data.width() as f64 * self.base_resolution;
        let height = self.data.height() as f64 * self.base_resolution;
        Some(Bbox::new(
            self.origin_x,
            self.origin_y - height,
            self.origin_x + width,
            self.origin_y,
        ))
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        Box::pin(async move { Ok(Chunk::Raster(self.sample_level(req))) })
    }
}
