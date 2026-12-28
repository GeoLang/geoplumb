use std::sync::Arc;

use futures::future::BoxFuture;
use terrano_core::{Raster, TypedBand};

use crate::bands::{RasterBands, narrowed};
use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Dtype, RasterPattern, ResRange, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{CellsHeldByRead, Source, StoredCells};
use crate::elements::cog::mask_band;
use crate::elements::reproject::{ImagePixelTransform, suggested_warp_output};
use crate::elements::rpc::{apply_geotransform, inverted_geotransform};
use crate::engine::offload;
use crate::error::{Error, Result};
use crate::resample::{
    Kernel, Resampling, ScaleWindow, highest_covered_band, kernel_scale, resampled_bands,
};
use crate::window::{Bbox, GridSpec, WindowReq};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) struct SquarePixelGrid {
    pub(crate) origin_x: f64,
    pub(crate) origin_y: f64,
    pub(crate) pixel_size: f64,
}

const ONE_UNIT_PER_CELL: SquarePixelGrid = SquarePixelGrid {
    origin_x: 0.0,
    origin_y: 0.0,
    pixel_size: 1.0,
};

pub(crate) fn square_pixel_grid(
    [
        origin_x,
        pixel_width,
        row_rotation,
        origin_y,
        column_rotation,
        pixel_height,
    ]: [f64; 6],
) -> std::result::Result<SquarePixelGrid, String> {
    if row_rotation != 0.0 || column_rotation != 0.0 {
        return Err(
            "the geotransform is rotated, and this source reads north-up square cells".into(),
        );
    }
    if !(pixel_width > 0.0 && (pixel_width + pixel_height).abs() <= 1e-9 * pixel_width) {
        return Err(format!(
            "pixels {pixel_width} by {pixel_height} are not square and north up, and this source reads square cells"
        ));
    }
    Ok(SquarePixelGrid {
        origin_x,
        origin_y,
        pixel_size: pixel_width,
    })
}

pub(crate) fn served_grid(geotransform: [f64; 6]) -> SquarePixelGrid {
    square_pixel_grid(geotransform).unwrap_or(ONE_UNIT_PER_CELL)
}

pub struct StoredRaster<S> {
    pub cells: S,
    pub geotransform: [f64; 6],
}

impl<S> StoredRaster<S> {
    pub fn square_cells(self) -> Result<S> {
        square_pixel_grid(self.geotransform).map_err(Error::Source)?;
        Ok(self.cells)
    }
}

impl<S: Source + 'static> StoredRaster<S> {
    pub fn on_square_grid(self) -> Result<Box<dyn Source>> {
        if square_pixel_grid(self.geotransform).is_ok() {
            return Ok(Box::new(self.cells));
        }
        let cells = StoredCells {
            source: Arc::new(self.cells),
            geotransform: self.geotransform,
        };
        Ok(Box::new(SquareGridSrc::new(cells)?))
    }
}

struct CellTransform {
    from_cell: [f64; 6],
    to_cell: [f64; 6],
}

impl ImagePixelTransform for CellTransform {
    fn output_point(&self, pixel: f64, line: f64) -> Result<Option<(f64, f64)>> {
        Ok(Some(apply_geotransform(&self.from_cell, pixel, line)))
    }

    fn image_pixel(&self, x: f64, y: f64) -> Result<Option<(f64, f64)>> {
        Ok(Some(apply_geotransform(&self.to_cell, x, y)))
    }
}

struct SquareGrid {
    transform: CellTransform,
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
    kernel_scale: (f64, f64),
    value_kinds: BandKinds,
}

pub struct SquareGridSrc {
    cells: StoredCells,
    grid: Arc<SquareGrid>,
    extent: Bbox,
    caps: CapsSet,
}

impl SquareGridSrc {
    pub fn new(cells: StoredCells) -> Result<SquareGridSrc> {
        let from_cell = cells.geotransform;
        let to_cell = inverted_geotransform(&from_cell).ok_or_else(|| {
            Error::Source(format!("the geotransform {from_cell:?} has no inverse"))
        })?;
        let cell_extent = cells
            .source
            .extent()
            .ok_or_else(|| Error::Source("the stored cells have no extent".into()))?;
        let transform = CellTransform { from_cell, to_cell };
        // gdalwarp -tr square, since gdalwarp without it keeps the cells of a raster that is not rotated
        let suggested =
            suggested_warp_output(&transform, cell_extent.width(), cell_extent.height())?;
        let Constraint::Produces(stored_caps) = cells.source.constraint() else {
            unreachable!("a source constraint is Constraint::Produces")
        };
        let Some(Caps::Raster(raster)) = stored_caps.fixate() else {
            return Err(Error::Kind("raster"));
        };
        let caps = CapsSet {
            alternatives: stored_caps
                .alternatives
                .into_iter()
                .map(|pattern| match pattern {
                    CapsPattern::Raster(pattern) => CapsPattern::Raster(RasterPattern {
                        resolution: ResRange::at_least(suggested.resolution),
                        ..pattern
                    }),
                    other => unreachable!("stored cells are a raster, not {other:?}"),
                })
                .collect(),
        };
        let (origin_x, origin_y) = (suggested.extent.min_x, suggested.extent.max_y);
        let one_pixel = ScaleWindow {
            first_column: 0.0,
            first_row: 0.0,
            columns: 1,
            rows: 1,
        };
        let kernel_scale = kernel_scale(
            |column, row| {
                let x = origin_x + column * suggested.resolution;
                let y = origin_y - row * suggested.resolution;
                Some(apply_geotransform(&to_cell, x, y))
            },
            &one_pixel,
        );
        Ok(SquareGridSrc {
            cells,
            grid: Arc::new(SquareGrid {
                transform,
                origin_x,
                origin_y,
                base_resolution: suggested.resolution,
                kernel_scale,
                value_kinds: raster.value_kinds,
            }),
            extent: suggested.extent,
            caps,
        })
    }

    fn cell_window(&self, req: &WindowReq, factor: f64) -> Bbox {
        let (first_column, first_row) = self.grid.first_pixel(req);
        let (columns, rows) = window_size(req);
        let corners = [(0, 0), (columns, 0), (0, rows), (columns, rows)].map(|(column, row)| {
            self.grid.cell_at(
                req.resolution,
                first_column + column as f64,
                first_row + row as f64,
            )
        });
        let footprint = corners.iter().fold(
            Bbox::new(
                f64::INFINITY,
                f64::INFINITY,
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
            ),
            |window, &(column, row)| window.union(&Bbox::new(column, -row, column, -row)),
        );
        let (scale_x, scale_y) = self.grid.kernel_scale;
        let reach = Kernel::Bilinear.reach(scale_x.min(scale_y)) + 1.0;
        let window = footprint.expand(reach * factor);
        let window = match self.cells.source.data_bounds() {
            None => window,
            // a window off the cells still asks for one cell, which holds no data for it
            Some(bounds) => Bbox::new(
                window.min_x.clamp(bounds.min_x, bounds.max_x - 1.0),
                window.min_y.clamp(bounds.min_y, bounds.max_y - 1.0),
                window.max_x.clamp(bounds.min_x + 1.0, bounds.max_x),
                window.max_y.clamp(bounds.min_y + 1.0, bounds.max_y),
            ),
        };
        Bbox::new(
            (window.min_x / factor).floor() * factor,
            (window.min_y / factor).floor() * factor,
            (window.max_x / factor).ceil() * factor,
            (window.max_y / factor).ceil() * factor,
        )
    }
}

fn window_size(req: &WindowReq) -> (usize, usize) {
    (
        (req.bbox.width() / req.resolution).round() as usize,
        (req.bbox.height() / req.resolution).round() as usize,
    )
}

impl SquareGrid {
    fn first_pixel(&self, req: &WindowReq) -> (f64, f64) {
        (
            ((req.bbox.min_x - self.origin_x) / req.resolution).round(),
            ((self.origin_y - req.bbox.max_y) / req.resolution).round(),
        )
    }

    fn cell_at(&self, resolution: f64, column: f64, row: f64) -> (f64, f64) {
        let x = self.origin_x + column * resolution;
        let y = self.origin_y - row * resolution;
        apply_geotransform(&self.transform.to_cell, x, y)
    }

    fn resampled(&self, req: &WindowReq, stored: &RasterChunk) -> Result<RasterBands> {
        stored.bands.refuse_resampling_copy_only_cells()?;
        let (first_column, first_row) = self.first_pixel(req);
        let (columns, rows) = window_size(req);
        let cells_per_stored_pixel = stored.resolution;
        let to_stored_pixel = |column: f64, row: f64| {
            let (cell_column, cell_row) =
                self.cell_at(req.resolution, first_column + column, first_row + row);
            Some((
                (cell_column - stored.bbox.min_x) / cells_per_stored_pixel,
                (cell_row + stored.bbox.max_y) / cells_per_stored_pixel,
            ))
        };
        let to_output_pixel = |stored_column: f64, stored_row: f64| {
            let (x, y) = apply_geotransform(
                &self.transform.from_cell,
                stored.bbox.min_x + stored_column * cells_per_stored_pixel,
                stored_row * cells_per_stored_pixel - stored.bbox.max_y,
            );
            (
                (x - self.origin_x) / req.resolution - first_column,
                (self.origin_y - y) / req.resolution - first_row,
            )
        };
        let warped = |band: &TypedBand, value_kind: ValueKind| {
            let resampling = match value_kind {
                ValueKind::Continuous => Resampling::Kernel(Kernel::Bilinear),
                ValueKind::Categorical => Resampling::Nearest,
                ValueKind::Peak => {
                    return highest_covered_band(
                        band,
                        (columns, rows),
                        req.resolution,
                        to_stored_pixel,
                        to_output_pixel,
                    );
                }
            };
            let warped = resampled_bands(
                resampling,
                std::slice::from_ref(band),
                (columns, rows),
                req.resolution,
                || self.kernel_scale,
                to_stored_pixel,
            )?;
            Ok(warped.into_iter().next().expect("one band per input band"))
        };
        let bands = stored.bands.bands().iter().enumerate();
        let Some(mask) = stored.bands.mask() else {
            return RasterBands::new(
                bands
                    .map(|(index, band)| warped(band, self.value_kinds.band(index)))
                    .collect::<Result<_>>()?,
            );
        };
        let mask = mask.to_raster()?;
        let unmasked: Vec<Raster> = bands
            .map(|(index, band)| {
                let raster = band.to_raster()?;
                let values = raster.data().iter().zip(mask.data());
                let valid_values = values
                    .map(|(&value, &valid)| if valid == 0.0 { f64::NAN } else { value })
                    .collect();
                let (width, height) = (raster.width(), raster.height());
                let valid = Raster::from_vec(width, height, valid_values, 1.0, f64::NAN)?;
                let warped = warped(&TypedBand::F64(valid), self.value_kinds.band(index))?;
                Ok(warped.to_raster()?.into_owned())
            })
            .collect::<Result<_>>()?;
        let valid: Vec<bool> = unmasked[0]
            .data()
            .iter()
            .map(|value| value.is_finite())
            .collect();
        let dtype = Dtype::of(&stored.bands.bands()[0]);
        let bands = unmasked
            .into_iter()
            .map(|band| narrowed(dtype, columns, rows, req.resolution, band.into_data()))
            .collect::<Result<_>>()?;
        RasterBands::with_mask(bands, mask_band(&valid, columns, rows, req.resolution))
    }
}

impl Source for SquareGridSrc {
    fn identity(&self) -> String {
        format!(
            "SquareGridSrc geotransform={:?} cells=({})",
            self.cells.geotransform,
            self.cells.source.identity()
        )
    }

    fn identity_names_data_version(&self) -> bool {
        self.cells.source.identity_names_data_version()
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(self.caps.clone())
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.grid.origin_x,
            origin_y: self.grid.origin_y,
            base_resolution: self.grid.base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn data_bounds(&self) -> Option<Bbox> {
        self.cells.source.data_bounds().and(self.extent())
    }

    fn time_varying(&self) -> bool {
        self.cells.source.time_varying()
    }

    fn palette(&self) -> Option<Vec<[u16; 3]>> {
        self.cells.source.palette()
    }

    fn stored_cells(&self) -> Option<StoredCells> {
        Some(self.cells.clone())
    }

    fn cells_held_by_read(&self, resolution: f64, side_px: f64) -> CellsHeldByRead {
        let cells_per_px = resolution / self.grid.base_resolution;
        self.cells.source.cells_held_by_read(cells_per_px, side_px)
    }

    fn cells_decoded_by_read(&self, resolution: f64, columns_px: f64, rows_px: f64) -> f64 {
        let cells_per_px = resolution / self.grid.base_resolution;
        self.cells
            .source
            .cells_decoded_by_read(cells_per_px, columns_px, rows_px)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        Box::pin(async move {
            let factor = (req.resolution / self.grid.base_resolution).round();
            let stored_req = req.with_window(self.cell_window(req, factor), factor);
            let stored = self.cells.source.read(&stored_req).await?.into_raster()?;
            let grid = Arc::clone(&self.grid);
            let req = *req;
            offload(move || {
                Ok(Chunk::Raster(RasterChunk {
                    bands: grid.resampled(&req, &stored)?,
                    bbox: req.bbox,
                    resolution: req.resolution,
                    crs: stored.crs,
                }))
            })
            .await
        })
    }
}
