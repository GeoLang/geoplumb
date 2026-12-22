use crate::bands::{RasterBands, narrowed};
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{Fanin, FaninInput};
use crate::error::{Error, Result};
use crate::resample::{Kernel, Resampling, centers_within, resampled_bands};
use crate::window::{Bbox, GridSpec, WindowReq};
use terrano_core::{FocalStat, Neighborhood, Raster, TypedBand, focal_stats};

// otb's Pansharpening default, method.rcs.radiusx and radiusy
const SMOOTHING_RADIUS: f64 = 9.0;

// cubic reads whole cells up to two and a half cells from a point
const CUBIC_MARGIN_CELLS: f64 = 3.0;

struct Inputs {
    panchromatic_extent: Bbox,
    panchromatic_resolution: f64,
    multispectral_extent: Bbox,
    multispectral_resolution: f64,
}

pub struct Pansharpen {
    multispectral_bands: u16,
    inputs: Option<Inputs>,
}

impl Pansharpen {
    pub fn new(multispectral_bands: u16) -> Pansharpen {
        Pansharpen {
            multispectral_bands,
            inputs: None,
        }
    }

    fn inputs(&self) -> &Inputs {
        self.inputs.as_ref().expect("configured")
    }

    fn smoothing_radius_cells(&self, resolution: f64) -> f64 {
        (SMOOTHING_RADIUS * (self.inputs().panchromatic_resolution / resolution)).floor()
    }

    fn cubic_margin(&self, resolution: f64) -> f64 {
        CUBIC_MARGIN_CELLS * self.inputs().multispectral_resolution.max(resolution)
    }

    fn sharpening_ratios(&self, grid: &OutputGrid, chunk: &RasterChunk) -> Result<Vec<f32>> {
        let extent = &self.inputs().panchromatic_extent;
        let Some(sharp) = edge_replicated(&chunk.bands.bands()[0], chunk, extent)? else {
            return Ok(vec![f32::NAN; grid.columns * grid.rows]);
        };
        let smooth = focal_stats(
            &sharp,
            self.smoothing_radius_cells(grid.resolution) as usize,
            Neighborhood::Square,
            FocalStat::Mean,
        );
        let halo_columns =
            ((grid.bbox.min_x - chunk.bbox.min_x) / grid.resolution).round() as usize;
        let halo_rows = ((chunk.bbox.max_y - grid.bbox.max_y) / grid.resolution).round() as usize;
        let ratios = (0..grid.columns * grid.rows)
            .map(|index| {
                let (column, row) = (index % grid.columns, index / grid.columns);
                if !is_inside(
                    extent,
                    grid.ground_point(column as f64 + 0.5, row as f64 + 0.5),
                ) {
                    return f32::NAN;
                }
                let at = (halo_rows + row) * sharp.width() + halo_columns + column;
                // otb's SimpleRcsPanSharpeningFusionImageFilter computes in single precision
                let (sharp, smooth) = (sharp.data()[at] as f32, smooth.data()[at] as f32);
                if smooth.abs() <= 1e-10 {
                    return 1.0;
                }
                sharp / smooth
            })
            .collect();
        Ok(ratios)
    }

    fn upsampled_multispectral(
        &self,
        grid: &OutputGrid,
        chunk: &RasterChunk,
    ) -> Result<Vec<Vec<f64>>> {
        let extent = &self.inputs().multispectral_extent;
        let replicated: Option<Vec<TypedBand>> = chunk
            .bands
            .bands()
            .iter()
            .map(|band| Ok(edge_replicated(band, chunk, extent)?.map(TypedBand::F64)))
            .collect::<Result<_>>()?;
        let Some(bands) = replicated else {
            return Ok(vec![
                vec![f64::NAN; grid.columns * grid.rows];
                usize::from(self.multispectral_bands)
            ]);
        };
        let scale = chunk.resolution / grid.resolution;
        let upsampled = resampled_bands(
            Resampling::Kernel(Kernel::Cubic),
            &bands,
            (grid.columns, grid.rows),
            grid.resolution,
            || (scale, scale),
            |column, row| {
                let point = grid.ground_point(column, row);
                is_inside(extent, point).then(|| {
                    (
                        (point.0 - chunk.bbox.min_x) / chunk.resolution,
                        (chunk.bbox.max_y - point.1) / chunk.resolution,
                    )
                })
            },
        )?;
        let rasters = RasterBands::new(upsampled)?.into_rasters()?;
        Ok(rasters.into_iter().map(Raster::into_data).collect())
    }
}

fn edge_replicated(band: &TypedBand, chunk: &RasterChunk, extent: &Bbox) -> Result<Option<Raster>> {
    let (width, height) = (chunk.width(), chunk.height());
    let cells_inside = |offset: f64, length: f64, cells: usize| {
        let half_length = length / 2.0;
        centers_within(
            (offset + half_length) / chunk.resolution,
            half_length / chunk.resolution,
            cells,
        )
    };
    let columns = cells_inside(extent.min_x - chunk.bbox.min_x, extent.width(), width);
    let rows = cells_inside(chunk.bbox.max_y - extent.max_y, extent.height(), height);
    if columns.is_empty() || rows.is_empty() {
        return Ok(None);
    }
    let source = band.to_raster()?;
    let values = (0..width * height)
        .map(|index| {
            let column = (index % width).clamp(columns.start, columns.end - 1);
            let row = (index / width).clamp(rows.start, rows.end - 1);
            let value = source.data()[row * width + column];
            if source.is_nodata(value) {
                f64::NAN
            } else {
                value
            }
        })
        .collect();
    let replicated = Raster::from_vec(width, height, values, chunk.resolution, f64::NAN)?;
    Ok(Some(replicated))
}

struct OutputGrid {
    bbox: Bbox,
    resolution: f64,
    columns: usize,
    rows: usize,
}

impl OutputGrid {
    fn ground_point(&self, column: f64, row: f64) -> (f64, f64) {
        (
            self.bbox.min_x + column * self.resolution,
            self.bbox.max_y - row * self.resolution,
        )
    }
}

fn is_inside(extent: &Bbox, (x, y): (f64, f64)) -> bool {
    x >= extent.min_x && x <= extent.max_x && y >= extent.min_y && y <= extent.max_y
}

impl Fanin for Pansharpen {
    fn identity(&self) -> String {
        format!("Pansharpen bands={}", self.multispectral_bands)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::any_raster(),
            passthrough: FieldMask {
                bands: false,
                dtypes: false,
                value_kinds: false,
                ..FieldMask::ALL
            },
            output: CapsPattern::Raster(RasterPattern {
                bands: SetField::one(self.multispectral_bands),
                dtypes: SetField::one(BandDtypes::from(Dtype::F32)),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                ..RasterPattern::default()
            }),
        }
    }

    fn configure(&mut self, inputs: &[FaninInput], _output: &Caps) -> Result<()> {
        let invalid = |message: String| Error::InvalidGraph(format!("pansharpen: {message}"));
        let [panchromatic, multispectral] = inputs else {
            return Err(invalid(format!(
                "takes a panchromatic and then a multispectral input, wired with {}",
                inputs.len()
            )));
        };
        let bands = panchromatic.caps.raster().bands;
        if bands != 1 {
            return Err(invalid(format!(
                "the first input is the panchromatic one and has one band, not {bands}"
            )));
        }
        let panchromatic_resolution = panchromatic.area.grid.base_resolution;
        let multispectral_resolution = multispectral.area.grid.base_resolution;
        if panchromatic_resolution > multispectral_resolution {
            return Err(invalid(format!(
                "the panchromatic pixels of {panchromatic_resolution} are larger than the \
                 multispectral ones of {multispectral_resolution}"
            )));
        }
        let (Some(panchromatic_extent), Some(multispectral_extent)) =
            (panchromatic.area.extent, multispectral.area.extent)
        else {
            return Err(invalid("both inputs need an extent".into()));
        };
        self.inputs = Some(Inputs {
            panchromatic_extent,
            panchromatic_resolution,
            multispectral_extent,
            multispectral_resolution,
        });
        Ok(())
    }

    fn output_grid(&self, inputs: &[GridSpec]) -> GridSpec {
        inputs[0]
    }

    fn output_extent(&self, inputs: &[FaninInput]) -> Option<Bbox> {
        inputs[0].area.extent
    }

    fn plan(&self, out: &WindowReq, k: usize) -> WindowReq {
        let margin = match k {
            0 => self.smoothing_radius_cells(out.resolution) * out.resolution,
            _ => self.cubic_margin(out.resolution),
        };
        out.with_window(out.bbox.expand(margin), out.resolution)
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        let smoothing = self.smoothing_radius_cells(resolution) * resolution;
        dirty.expand(smoothing.max(self.cubic_margin(resolution)))
    }

    fn compute(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        let (panchromatic, multispectral) = (inputs[0].raster()?, inputs[1].raster()?);
        let grid = OutputGrid {
            bbox: out.bbox,
            resolution: out.resolution,
            columns: (out.bbox.width() / out.resolution).round() as usize,
            rows: (out.bbox.height() / out.resolution).round() as usize,
        };
        let ratios = self.sharpening_ratios(&grid, panchromatic)?;
        let bands = self
            .upsampled_multispectral(&grid, multispectral)?
            .into_iter()
            .map(|band| {
                let values = band
                    .iter()
                    .zip(&ratios)
                    .map(|(&value, &ratio)| f64::from(value as f32 * ratio))
                    .collect();
                narrowed(Dtype::F32, grid.columns, grid.rows, grid.resolution, values)
            })
            .collect::<Result<_>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: grid.bbox,
            resolution: grid.resolution,
            crs: panchromatic.crs.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_smoothing_radius_is_nine_at_every_pixel_size() {
        for pixel in [0.5, 1.4999999999999999e-05, 2.9999999999999997e-05] {
            let extent = Bbox::new(0.0, 0.0, 1.0, 1.0);
            let pansharpen = Pansharpen {
                multispectral_bands: 4,
                inputs: Some(Inputs {
                    panchromatic_extent: extent,
                    panchromatic_resolution: pixel,
                    multispectral_extent: extent,
                    multispectral_resolution: 4.0 * pixel,
                }),
            };
            assert_eq!(pansharpen.smoothing_radius_cells(pixel), 9.0, "{pixel}");
            assert_eq!(pansharpen.smoothing_radius_cells(2.0 * pixel), 4.0);
        }
    }
}
