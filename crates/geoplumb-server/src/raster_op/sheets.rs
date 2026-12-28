use std::sync::Arc;

use futures::future::BoxFuture;
use geoplumb::caps::Constraint;
use geoplumb::element::CellsHeldByRead;
use geoplumb::window::{GridSpec, WindowReq};
use geoplumb::{Bbox, Chunk, RasterChunk, Source};

use super::base_cells::{FloatBands, for_each_cell};

// rasters on the same cells as one, where the first with a value is used. a fan-in holds a chunk of every sheet at once, 1.8 GiB for 16 sheets of 2500 cells a side
pub(super) struct Sheets {
    sheets: Vec<Arc<dyn Source>>,
    bands: FloatBands,
    extent: Bbox,
}

impl Sheets {
    // none without a sheet, or when they are not all floats of one format
    pub(super) fn new(sheets: &[Arc<dyn Source>]) -> Option<Sheets> {
        let bands = FloatBands::of(sheets.first()?.as_ref())?;
        let is_like_the_first =
            |sheet: &Arc<dyn Source>| FloatBands::of(sheet.as_ref()).is_some_and(|it| it == bands);
        let extents: Option<Vec<Bbox>> = sheets.iter().map(|sheet| sheet.extent()).collect();
        let extent = extents?.into_iter().reduce(|all, one| all.union(&one))?;
        sheets.iter().all(is_like_the_first).then(|| Sheets {
            sheets: sheets.to_vec(),
            bands,
            extent,
        })
    }

    fn at<'a>(&'a self, bbox: &'a Bbox) -> impl Iterator<Item = &'a Arc<dyn Source>> + 'a {
        let touches =
            |sheet: &&Arc<dyn Source>| sheet.extent().is_some_and(|it| it.intersects(bbox));
        self.sheets.iter().filter(touches)
    }

    async fn first_values(&self, req: &WindowReq) -> geoplumb::Result<Chunk> {
        let pixels = |length: f64| (length / req.resolution).round() as usize;
        let (columns, rows) = (pixels(req.bbox.width()), pixels(req.bbox.height()));
        let mut bands = vec![vec![f64::NAN; columns * rows]; self.bands.count()];
        for sheet in self.at(&req.bbox) {
            let read = sheet.read(req).await?.into_raster()?;
            for_each_cell(&read, sheet.data_bounds(), |band, column, row, value| {
                let cell = &mut bands[band][row * columns + column];
                if cell.is_nan() {
                    *cell = value;
                }
            })?;
        }
        Ok(Chunk::Raster(RasterChunk {
            bands: self.bands.of_values(bands, columns, rows, req.resolution)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs: self.bands.crs.clone(),
        }))
    }
}

impl Source for Sheets {
    fn constraint(&self) -> Constraint {
        self.sheets[0].constraint()
    }

    fn identity(&self) -> String {
        let sheets: Vec<String> = self.sheets.iter().map(|sheet| sheet.identity()).collect();
        format!("Sheets {}", sheets.join(", "))
    }

    fn grid(&self) -> GridSpec {
        self.sheets[0].grid()
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn cells_held_by_read(&self, resolution: f64, side_px: f64) -> CellsHeldByRead {
        self.sheets[0].cells_held_by_read(resolution, side_px)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        Box::pin(self.first_values(req))
    }
}
