use std::sync::Arc;

use futures::future::BoxFuture;
use geoplumb::caps::{CapsSet, Constraint, ValueKind};
use geoplumb::element::CellsHeldByRead;
use geoplumb::window::{GridSpec, WindowReq};
use geoplumb::{Bbox, Caps, Chunk, Crs, RasterBands, RasterChunk, Source};
use terrano_core::{Raster, SampleFormat, SampleGrid, TypedBand};

const MOST_CELLS_READ_A_SIDE: usize = 512;

#[derive(PartialEq)]
pub(super) struct FloatBands {
    is_f32: Vec<bool>,
    pub(super) crs: Crs,
}

impl FloatBands {
    // none for a raster of codes or of whole numbers
    pub(super) fn of(source: &dyn Source) -> Option<FloatBands> {
        let caps = source.constraint().output_set(&CapsSet::any()).fixate();
        let Some(Caps::Raster(caps)) = caps else {
            return None;
        };
        let bands = 0..usize::from(caps.bands);
        let formats: Vec<_> = bands.map(|band| caps.dtypes.band(band).format()).collect();
        let are_floats = !caps.masked
            && caps.value_kinds.band(0) == ValueKind::Continuous
            && formats
                .iter()
                .all(|format| matches!(format, SampleFormat::F32 | SampleFormat::F64));
        are_floats.then(|| FloatBands {
            is_f32: formats
                .iter()
                .map(|format| *format == SampleFormat::F32)
                .collect(),
            crs: caps.crs,
        })
    }

    pub(super) fn count(&self) -> usize {
        self.is_f32.len()
    }

    pub(super) fn of_values(
        &self,
        bands: Vec<Vec<f64>>,
        columns: usize,
        rows: usize,
        resolution: f64,
    ) -> geoplumb::Result<RasterBands> {
        let typed = |(values, &is_f32): (Vec<f64>, &bool)| {
            Ok(match is_f32 {
                true => {
                    let values = values.iter().map(|value| *value as f32).collect();
                    TypedBand::F32(SampleGrid::new(columns, rows, resolution, values)?)
                }
                false => TypedBand::F64(Raster::from_vec(
                    columns,
                    rows,
                    values,
                    resolution,
                    f64::NAN,
                )?),
            })
        };
        let bands = bands.into_iter().zip(&self.is_f32).map(typed);
        RasterBands::new(bands.collect::<geoplumb::Result<_>>()?)
    }
}

// band, column and row of each cell with a value inside the bounds
pub(super) fn for_each_cell(
    read: &RasterChunk,
    bounds: Option<Bbox>,
    mut visit: impl FnMut(usize, usize, usize, f64),
) -> geoplumb::Result<()> {
    let inside = read.cropped_to_extent(bounds);
    let cells_between = |distance: f64| (distance / read.resolution).round() as usize;
    let first_column = cells_between(inside.bbox.min_x - read.bbox.min_x);
    let first_row = cells_between(read.bbox.max_y - inside.bbox.max_y);
    for (band, cells) in inside.bands.bands().iter().enumerate() {
        let cells = cells.to_raster()?;
        for (index, &value) in cells.data().iter().enumerate() {
            if value.is_finite() {
                let (column, row) = (index % cells.width(), index / cells.width());
                visit(band, first_column + column, first_row + row, value);
            }
        }
    }
    Ok(())
}

// gdal rounds the size of an overview to whole cells, so the overview of an odd raster lies up to half of its cell off
struct BaseCells {
    source: Arc<dyn Source>,
    bands: FloatBands,
    // coarser reads take overviews
    coarsest_exact_resolution: f64,
}

// means of the raster's own cells down to the cell size of a result, and overviews past it
pub(super) fn without_overviews_at(source: Arc<dyn Source>, cell_size: f64) -> Arc<dyn Source> {
    if cell_size < 2.0 * source.grid().base_resolution {
        return source;
    }
    match FloatBands::of(source.as_ref()) {
        Some(bands) => Arc::new(BaseCells {
            source,
            bands,
            coarsest_exact_resolution: cell_size * (1.0 + 1e-6),
        }),
        None => source,
    }
}

impl BaseCells {
    fn cells_per_pixel(&self, resolution: f64) -> Option<usize> {
        let cells = (resolution / self.source.grid().base_resolution).round() as usize;
        (cells > 1 && resolution <= self.coarsest_exact_resolution).then_some(cells)
    }

    async fn averaged(&self, req: &WindowReq, step: usize) -> geoplumb::Result<Chunk> {
        let cell = self.source.grid().base_resolution;
        let pixels = |length: f64| (length / req.resolution).round() as usize;
        let (columns, rows) = (pixels(req.bbox.width()), pixels(req.bbox.height()));
        let pixels_a_read = (MOST_CELLS_READ_A_SIDE / step).max(1);
        let mut sums = vec![vec![0.0; columns * rows]; self.bands.count()];
        let mut counts = sums.clone();
        for first_row in (0..rows).step_by(pixels_a_read) {
            for first_column in (0..columns).step_by(pixels_a_read) {
                let read_rows = pixels_a_read.min(rows - first_row);
                let read_columns = pixels_a_read.min(columns - first_column);
                let west = req.bbox.min_x + first_column as f64 * req.resolution;
                let north = req.bbox.max_y - first_row as f64 * req.resolution;
                let bbox = Bbox::new(
                    west,
                    north - read_rows as f64 * req.resolution,
                    west + read_columns as f64 * req.resolution,
                    north,
                );
                if self
                    .source
                    .extent()
                    .is_some_and(|extent| !extent.intersects(&bbox))
                {
                    continue;
                }
                let window = req.with_window(bbox, cell);
                let read = self.source.read(&window).await?.into_raster()?;
                for_each_cell(
                    &read,
                    self.source.data_bounds(),
                    |band, column, row, value| {
                        let pixel_row = first_row + row / step;
                        let pixel = pixel_row * columns + first_column + column / step;
                        sums[band][pixel] += value;
                        counts[band][pixel] += 1.0;
                    },
                )?;
            }
        }
        for (sums, counts) in sums.iter_mut().zip(&counts) {
            for (sum, count) in sums.iter_mut().zip(counts) {
                // no cell with a value gives 0 / 0, which is NaN
                *sum /= count;
            }
        }
        Ok(Chunk::Raster(RasterChunk {
            bands: self.bands.of_values(sums, columns, rows, req.resolution)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs: self.bands.crs.clone(),
        }))
    }
}

impl Source for BaseCells {
    fn constraint(&self) -> Constraint {
        self.source.constraint()
    }

    fn identity(&self) -> String {
        format!(
            "BaseCells to={:?} of {}",
            self.coarsest_exact_resolution,
            self.source.identity()
        )
    }

    fn grid(&self) -> GridSpec {
        self.source.grid()
    }

    fn extent(&self) -> Option<Bbox> {
        self.source.extent()
    }

    fn data_bounds(&self) -> Option<Bbox> {
        self.source.data_bounds()
    }

    fn cells_held_by_read(&self, resolution: f64, side_px: f64) -> CellsHeldByRead {
        match self.cells_per_pixel(resolution) {
            Some(step) => {
                let most_cells = MOST_CELLS_READ_A_SIDE.max(step) as f64;
                let side = (side_px * step as f64).min(most_cells);
                self.source
                    .cells_held_by_read(self.source.grid().base_resolution, side)
            }
            None => self.source.cells_held_by_read(resolution, side_px),
        }
    }

    fn cells_decoded_by_read(&self, resolution: f64, columns_px: f64, rows_px: f64) -> f64 {
        match self.cells_per_pixel(resolution) {
            Some(step) => self.source.cells_decoded_by_read(
                self.source.grid().base_resolution,
                columns_px * step as f64,
                rows_px * step as f64,
            ),
            None => self
                .source
                .cells_decoded_by_read(resolution, columns_px, rows_px),
        }
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        match self.cells_per_pixel(req.resolution) {
            Some(step) => Box::pin(self.averaged(req, step)),
            None => self.source.read(req),
        }
    }
}

#[cfg(test)]
mod tests {
    use geoplumb::elements::RasterSrc;
    use terrano_core::BandedRaster;

    use super::*;

    struct WithoutOverviews(RasterSrc);

    impl Source for WithoutOverviews {
        fn constraint(&self) -> Constraint {
            self.0.constraint()
        }

        fn identity(&self) -> String {
            self.0.identity()
        }

        fn grid(&self) -> GridSpec {
            self.0.grid()
        }

        fn extent(&self) -> Option<Bbox> {
            self.0.extent()
        }

        fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
            assert_eq!(req.resolution, 2.0, "an overview was read");
            self.0.read(req)
        }
    }

    #[tokio::test]
    async fn a_pixel_is_the_mean_of_its_cells_and_no_overview_is_read() {
        const SIDE: usize = 1201;
        let value = |column: usize, row: usize| match (column, row) {
            (0, 0) => f64::NAN,
            _ => (column + 10 * row) as f64,
        };
        let cells = (0..SIDE * SIDE).map(|index| value(index % SIDE, index / SIDE));
        let raster = Raster::from_vec(SIDE, SIDE, cells.collect(), 2.0, f64::NAN).unwrap();
        let raster = RasterSrc::new(
            BandedRaster::new(vec![raster]).unwrap(),
            0.0,
            0.0,
            Crs::from_epsg(32632).unwrap(),
            ValueKind::Continuous,
        );
        let source = without_overviews_at(Arc::new(WithoutOverviews(raster)), 8.0);
        let req = WindowReq {
            bbox: Bbox::new(0.0, -2408.0, 2408.0, 0.0),
            resolution: 8.0,
            time: None,
        };
        let read = source.read(&req).await.unwrap().into_raster().unwrap();
        let read = read.bands.bands()[0].to_raster().unwrap();
        assert_eq!((read.width(), read.height()), (301, 301));
        // 1.5 cells right and down of the first of 4 by 4 cells
        assert_eq!(read.get(140, 200).unwrap(), 801.5 + 10.0 * 561.5);
        // one of the 16 cells has no value
        assert_eq!(read.get(0, 0).unwrap(), 16.0 * 16.5 / 15.0);
        // the last column and row have one cell each
        assert_eq!(read.get(300, 300).unwrap(), 1200.0 * 11.0);
    }
}
