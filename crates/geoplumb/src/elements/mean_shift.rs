use crate::bands::{RasterBands, narrowed};
use crate::caps::{Caps, CapsSet, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};

// otb's MeanShiftSmoothing stores this default as a 32-bit float, and an exact 0.1 is below it
const CONVERGED_SQUARED_MOVE: f32 = 0.1;
// the default of otb's MeanShiftSmoothing
const MAX_ITERATIONS: u32 = 100;

pub struct MeanShift {
    pub(crate) radius: u32,
    range: f64,
    input_extent: Option<Bbox>,
}

pub(crate) struct BandValues {
    first_column: i64,
    first_row: i64,
    width: usize,
    height: usize,
    pub(crate) bands: Vec<Vec<f32>>,
}

impl BandValues {
    pub(crate) fn new(chunk: &RasterChunk, extent: Option<Bbox>) -> Result<BandValues> {
        let bands = (0..chunk.bands.band_count())
            .map(|band| {
                let band = chunk.band_within(band, extent)?;
                Ok(band.data().iter().map(|&value| value as f32).collect())
            })
            .collect::<Result<Vec<Vec<f32>>>>()?;
        // otb counts positions from the image's corner, and their rounding decides which neighbours at the range are in
        let (corner_x, corner_y) = extent.map_or((0.0, 0.0), |extent| (extent.min_x, extent.max_y));
        // reprojected extents end inside a cell, and that cell is the image's first
        let cells = |length: f64| (length / chunk.resolution - 1e-6).ceil() as i64;
        Ok(BandValues {
            first_column: cells(chunk.bbox.min_x - corner_x),
            first_row: cells(corner_y - chunk.bbox.max_y),
            width: chunk.width(),
            height: chunk.height(),
            bands,
        })
    }
}

pub(crate) struct Mode {
    pub(crate) position: [f64; 2],
    pub(crate) values: Vec<f64>,
}

#[derive(Default)]
pub(crate) struct Neighbours {
    squared_distances: Vec<f64>,
    near: Vec<usize>,
    pub(crate) reach: Option<Reach>,
}

#[derive(Clone, Copy)]
pub(crate) struct Reach {
    pub(crate) first_column: i64,
    pub(crate) first_row: i64,
    pub(crate) end_column: i64,
    pub(crate) end_row: i64,
}

impl MeanShift {
    pub fn new(radius: u32, range: f64) -> Result<MeanShift> {
        if radius == 0 || !range.is_finite() || range <= 0.0 {
            return Err(Error::InvalidGraph(format!(
                "mean_shift needs a radius and a range above 0, got {radius} and {range}"
            )));
        }
        Ok(MeanShift {
            radius,
            range,
            input_extent: None,
        })
    }

    pub(crate) fn farthest_reach(&self) -> u32 {
        MAX_ITERATIONS * self.radius + 1
    }

    fn halo(&self, resolution: f64) -> f64 {
        f64::from(self.farthest_reach()) * resolution
    }

    pub(crate) fn mode(
        &self,
        image: &BandValues,
        (column, row): (usize, usize),
        neighbours: &mut Neighbours,
    ) -> Option<Mode> {
        let start = row * image.width + column;
        let values: Vec<f64> = image
            .bands
            .iter()
            .map(|band| f64::from(band[start]))
            .collect();
        if values.iter().any(|value| value.is_nan()) {
            return None;
        }
        let mut mode = Mode {
            position: [
                (image.first_column + column as i64) as f64,
                (image.first_row + row as i64) as f64,
            ],
            values,
        };
        let mut change = vec![0.0; image.bands.len()];
        for _ in 0..MAX_ITERATIONS {
            let squared_move = self.step(image, &mut mode, &mut change, neighbours);
            if squared_move < f64::from(CONVERGED_SQUARED_MOVE) {
                break;
            }
        }
        Some(mode)
    }

    fn step(
        &self,
        image: &BandValues,
        mode: &mut Mode,
        change: &mut [f64],
        neighbours: &mut Neighbours,
    ) -> f64 {
        let radius = f64::from(self.radius);
        let [x, y] = mode.position;
        let cells_around = i64::from(self.radius) + 1;
        let nearest = |position: f64| (position + 0.5).floor() as i64;
        let reach = Reach {
            first_column: nearest(x) - cells_around,
            first_row: nearest(y) - cells_around,
            end_column: nearest(x) + cells_around + 1,
            end_row: nearest(y) + cells_around + 1,
        };
        neighbours.reach = Some(neighbours.reach.map_or(reach, |before| Reach {
            first_column: before.first_column.min(reach.first_column),
            first_row: before.first_row.min(reach.first_row),
            end_column: before.end_column.max(reach.end_column),
            end_row: before.end_row.max(reach.end_row),
        }));
        let inside =
            |cell: i64, first: i64, cells: usize| (cell - first).clamp(0, cells as i64) as usize;
        let columns = inside(reach.first_column, image.first_column, image.width)
            ..inside(reach.end_column, image.first_column, image.width);
        let rows = inside(reach.first_row, image.first_row, image.height)
            ..inside(reach.end_row, image.first_row, image.height);
        let mut moves = [0.0; 2];
        change.fill(0.0);
        let mut count = 0usize;
        for neighbour_row in rows {
            let down = (image.first_row + neighbour_row as i64) as f64 - y;
            let squared_down = (down / radius).powi(2);
            if squared_down > 1.0 {
                continue;
            }
            let right =
                |neighbour_column: usize| (image.first_column + neighbour_column as i64) as f64 - x;
            neighbours.squared_distances.clear();
            neighbours.squared_distances.extend(
                columns
                    .clone()
                    .map(|column| (right(column) / radius).powi(2) + squared_down),
            );
            let cells = neighbour_row * image.width + columns.start
                ..neighbour_row * image.width + columns.end;
            for (band, value) in image.bands.iter().zip(&mode.values) {
                let row_values = &band[cells.clone()];
                for (squared, neighbour) in neighbours.squared_distances.iter_mut().zip(row_values)
                {
                    let difference = (f64::from(*neighbour) - value) / self.range;
                    *squared += difference * difference;
                }
            }
            neighbours.near.clear();
            neighbours.near.extend(
                neighbours
                    .squared_distances
                    .iter()
                    .enumerate()
                    .filter(|&(_, &squared)| squared <= 1.0)
                    .map(|(index, _)| index),
            );
            count += neighbours.near.len();
            for index in &neighbours.near {
                moves[0] += right(columns.start + index);
                moves[1] += down;
            }
            for ((band, value), change) in image.bands.iter().zip(&mode.values).zip(&mut *change) {
                let row_values = &band[cells.clone()];
                for index in &neighbours.near {
                    *change += f64::from(row_values[*index]) - value;
                }
            }
        }
        if count == 0 {
            return 0.0;
        }
        let mut squared_move = 0.0;
        let state = mode.position.iter_mut().chain(&mut mode.values);
        for (value, change) in state.zip(moves.iter().chain(&*change)) {
            let mean = change / count as f64;
            squared_move += mean * mean;
            *value += mean;
        }
        squared_move
    }
}

impl Transform for MeanShift {
    fn identity(&self) -> String {
        format!("MeanShift radius={} range={:?}", self.radius, self.range)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            CapsSet::any_raster(),
            ValueKind::Continuous,
            Dtype::F32,
        )
    }

    fn configure(
        &mut self,
        _input: &Caps,
        input_extent: Option<Bbox>,
        _output: &Caps,
    ) -> Result<()> {
        self.input_extent = input_extent;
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
        let image = BandValues::new(input, self.input_extent)?;
        let cells = |length: f64| (length / out.resolution).round() as usize;
        let first_column = cells(out.bbox.min_x - input.bbox.min_x);
        let first_row = cells(input.bbox.max_y - out.bbox.max_y);
        let (columns, rows) = (cells(out.bbox.width()), cells(out.bbox.height()));
        let mut smoothed = vec![vec![f64::NAN; columns * rows]; image.bands.len()];
        let mut neighbours = Neighbours::default();
        for index in 0..columns * rows {
            let cell = (first_column + index % columns, first_row + index / columns);
            let Some(mode) = self.mode(&image, cell, &mut neighbours) else {
                continue;
            };
            for (band, value) in smoothed.iter_mut().zip(mode.values) {
                band[index] = value;
            }
        }
        let bands = smoothed
            .into_iter()
            .map(|values| narrowed(Dtype::F32, columns, rows, out.resolution, values))
            .collect();
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: out.bbox,
            resolution: out.resolution,
            crs: input.crs.clone(),
        }))
    }
}
