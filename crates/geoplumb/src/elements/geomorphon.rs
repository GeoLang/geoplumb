use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::elements::terrain::GroundMetres;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::{CellSpacing, Raster, geomorphon};

// exporting 256 by 256 cells takes 324 MB at 1000 cells and 2.3 GB at 3333
const LONGEST_SEARCH_CELLS: u32 = 1000;
const GEOMORPHON_DTYPE: Dtype = Dtype::U8 { nodata: Some(255) };

pub struct Geomorphon {
    search_metres: f64,
    flatness_degrees: f64,
    ground_metres: Option<GroundMetres>,
    data_bounds: Option<Bbox>,
}

impl Geomorphon {
    pub fn new(search_metres: f64, flatness_degrees: f64) -> Result<Geomorphon> {
        // terrano checks both settings before it reads any cell
        let spacing = CellSpacing { x: 1.0, y: 1.0 };
        let no_cells = Raster::new(0, 0, 1.0, f64::NAN);
        geomorphon(&no_cells, spacing, search_metres, flatness_degrees)?;
        Ok(Geomorphon {
            search_metres,
            flatness_degrees,
            ground_metres: None,
            data_bounds: None,
        })
    }

    fn cell_spacing(&self, resolution: f64) -> CellSpacing {
        let ground = self
            .ground_metres
            .expect("the engine configures every transform before it plans");
        CellSpacing {
            x: resolution * ground.per_x_unit,
            y: resolution * ground.per_y_unit,
        }
    }

    fn widened(&self, bbox: &Bbox, resolution: f64) -> Bbox {
        let spacing = self.cell_spacing(resolution);
        let margin =
            |cell_metres: f64| (self.search_metres / cell_metres).ceil().max(1.0) * resolution;
        let (columns, rows) = (margin(spacing.x), margin(spacing.y));
        Bbox::new(
            bbox.min_x - columns,
            bbox.min_y - rows,
            bbox.max_x + columns,
            bbox.max_y + rows,
        )
    }
}

impl Transform for Geomorphon {
    fn identity(&self) -> String {
        format!(
            "Geomorphon search_metres={:?} flatness_degrees={:?}",
            self.search_metres, self.flatness_degrees
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            one_band(ValueKind::Continuous),
            ValueKind::Categorical,
            GEOMORPHON_DTYPE,
        )
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        let Caps::Raster(raster) = input else {
            return Err(Error::Kind("raster"));
        };
        self.ground_metres = Some(GroundMetres::of(&raster.crs, area.extent)?);
        self.data_bounds = area.data_bounds;
        let cell = self.cell_spacing(area.grid.base_resolution);
        let cell_metres = cell.x.max(cell.y);
        if self.search_metres <= cell_metres {
            return Err(Error::InvalidGraph(format!(
                "a geomorphon search of {} m does not reach past one cell of its input, which is {cell_metres} m",
                self.search_metres
            )));
        }
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        let cell = self.cell_spacing(out.resolution);
        let longest_search_metres = f64::from(LONGEST_SEARCH_CELLS) * cell.x.min(cell.y);
        if self.search_metres > longest_search_metres {
            return Err(Error::SearchTooLong {
                setting: "geomorphon search_metres",
                search_metres: self.search_metres,
                cap: LONGEST_SEARCH_CELLS,
                longest_search_metres,
            });
        }
        Ok(out.with_window(self.widened(&out.bbox, out.resolution), out.resolution))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(self.widened(dirty, resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let landforms = geomorphon(
            &*input.band_within(0, self.data_bounds)?,
            self.cell_spacing(input.resolution),
            self.search_metres,
            self.flatness_degrees,
        )?;
        let full = RasterChunk {
            bands: RasterBands::new(vec![narrowed_raster(GEOMORPHON_DTYPE, &landforms)?])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(full.crop_to(&out.bbox)))
    }
}
