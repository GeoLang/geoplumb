use crate::bands::{PixelOffset, RasterBands, mosaicked, narrowed_like, picked};
use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::raster_vector::one_band;
use crate::engine::align_outward;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::Raster;

#[derive(Debug, Clone, Copy)]
struct ValidCell {
    row: usize,
    value: f32,
}

fn nearest_valid_cells(
    cells: &[Option<f32>],
    width: usize,
    maximum_distance: f64,
    rows: impl Iterator<Item = usize>,
) -> Vec<Option<ValidCell>> {
    let mut nearest = vec![None; cells.len()];
    let mut carried: Vec<Option<ValidCell>> = vec![None; width];
    for row in rows {
        for (column, carried_cell) in carried.iter_mut().enumerate() {
            let index = row * width + column;
            *carried_cell = match cells[index] {
                Some(value) => Some(ValidCell { row, value }),
                None => {
                    carried_cell.filter(|valid| valid.row.abs_diff(row) as f64 <= maximum_distance)
                }
            };
            nearest[index] = *carried_cell;
        }
    }
    nearest
}

#[derive(Debug, Clone, Copy)]
struct Quadrant {
    distance: f64,
    value: f32,
}

impl Quadrant {
    fn offer(
        &mut self,
        candidate: Option<ValidCell>,
        candidate_column: usize,
        row: usize,
        column: usize,
    ) {
        let Some(valid) = candidate else {
            return;
        };
        let column_offset = candidate_column as f64 - column as f64;
        let row_offset = valid.row as f64 - row as f64;
        let squared = column_offset * column_offset + row_offset * row_offset;
        if squared < self.distance * self.distance {
            self.distance = squared.sqrt();
            self.value = valid.value;
        }
    }
}

fn inverse_distance_value(
    row: usize,
    column: usize,
    above: &[Option<ValidCell>],
    below: &[Option<ValidCell>],
    maximum_distance: f64,
) -> Option<f32> {
    let width = above.len();
    // GDALFillNodata's quadrants in its order: top left, bottom left, top right, bottom right
    let mut quadrants = [Quadrant {
        distance: maximum_distance + 1.0,
        value: 0.0,
    }; 4];
    let mut last_step = maximum_distance.floor() as usize;
    let mut step = 0;
    while step <= last_step {
        let left = column.saturating_sub(step);
        let right = (column + step).min(width - 1);
        quadrants[0].offer(above[left], left, row, column);
        quadrants[1].offer(below[left], left, row, column);
        if step > 0 {
            quadrants[2].offer(above[right], right, row, column);
            quadrants[3].offer(below[right], right, row, column);
            if step % 4 == 0 {
                let farthest = quadrants
                    .iter()
                    .map(|quadrant| quadrant.distance)
                    .fold(0.0, f64::max);
                last_step = farthest.floor() as usize;
            }
        }
        step += 1;
    }
    let mut weight_sum = 0.0;
    let mut value_sum = 0.0;
    for quadrant in quadrants
        .iter()
        .filter(|quadrant| quadrant.distance <= maximum_distance)
    {
        let weight = 1.0 / quadrant.distance;
        weight_sum += weight;
        value_sum += f64::from(quadrant.value) * weight;
    }
    (weight_sum > 0.0).then(|| (value_sum / weight_sum) as f32)
}

fn smooth(cells: &mut [Option<f32>], interpolated: &[bool], width: usize, iterations: u32) {
    let height = cells.len() / width;
    for _ in 0..iterations {
        let previous = cells.to_vec();
        // GDALMultiFilter skips the first and last rows
        for row in 1..height.saturating_sub(1) {
            for column in 0..width {
                let index = row * width + column;
                if !interpolated[index] {
                    continue;
                }
                let mut sum = 0.0f32;
                let mut count = 0.0f32;
                for neighbour_row in row - 1..=row + 1 {
                    for neighbour_column in column.saturating_sub(1)..=(column + 1).min(width - 1) {
                        if let Some(value) = previous[neighbour_row * width + neighbour_column] {
                            sum += value;
                            count += 1.0;
                        }
                    }
                }
                cells[index] = Some(sum / count);
            }
        }
    }
}

fn gdal_fill_nodata(raster: &Raster, maximum_distance: f64, smoothing_iterations: u32) -> Vec<f64> {
    let (width, height) = (raster.width(), raster.height());
    // GDALFillNodata reads and writes the whole band as float32
    let cells: Vec<Option<f32>> = raster
        .data()
        .iter()
        .map(|&value| (!raster.is_nodata(value)).then_some(value as f32))
        .collect();
    let above = nearest_valid_cells(&cells, width, maximum_distance, 0..height);
    let below = nearest_valid_cells(&cells, width, maximum_distance, (0..height).rev());
    let past_last_row: Vec<Option<ValidCell>> = vec![None; width];
    let mut filled = cells.clone();
    let mut interpolated = vec![false; cells.len()];
    for (index, cell) in cells.iter().enumerate() {
        if cell.is_some() {
            continue;
        }
        let (row, column) = (index / width, index % width);
        let row_below = if row + 1 < height {
            &below[(row + 1) * width..(row + 2) * width]
        } else {
            &past_last_row[..]
        };
        let value = inverse_distance_value(
            row,
            column,
            &above[row * width..(row + 1) * width],
            row_below,
            maximum_distance,
        );
        if value.is_some() {
            filled[index] = value;
            interpolated[index] = true;
        }
    }
    smooth(&mut filled, &interpolated, width, smoothing_iterations);
    filled
        .into_iter()
        .map(|cell| cell.map_or(f64::NAN, f64::from))
        .collect()
}

pub struct FillNodata {
    pub maximum_distance: f64,
    pub smoothing_iterations: u32,
    input_extent: Option<Bbox>,
}

impl FillNodata {
    pub fn new(maximum_distance: f64, smoothing_iterations: u32) -> FillNodata {
        FillNodata {
            maximum_distance,
            smoothing_iterations,
            input_extent: None,
        }
    }

    fn halo(&self, resolution: f64) -> f64 {
        // GDALFillNodata's quadrant search reaches one column past maximum_distance, and each smoothing pass one cell further
        let cells = self.maximum_distance.floor() + 1.0 + f64::from(self.smoothing_iterations);
        cells * resolution
    }
}

impl Transform for FillNodata {
    fn identity(&self) -> String {
        format!(
            "FillNodata maximum_distance={:?} smoothing_iterations={}",
            self.maximum_distance, self.smoothing_iterations
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(one_band(ValueKind::Continuous))
    }

    fn configure(
        &mut self,
        input: &Caps,
        input_extent: Option<Bbox>,
        _output: &Caps,
    ) -> Result<()> {
        if !(self.maximum_distance.is_finite() && self.maximum_distance > 0.0) {
            return Err(Error::InvalidGraph(format!(
                "fill nodata needs a positive maximum distance in pixels, got {}",
                self.maximum_distance
            )));
        }
        let dtype = input.raster().dtypes.band(0);
        // GDALFillNodata writes its float32 fill into an integer band before smoothing and rounds halves away from zero
        if !matches!(dtype, Dtype::F32 | Dtype::F64) {
            return Err(Error::InvalidGraph(format!(
                "fill nodata needs a float band to match GDAL's rounding, got {dtype:?}, cast it to f32 first"
            )));
        }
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
        let band = input
            .bands
            .band(0)
            .ok_or(Error::Source("empty input chunk".into()))?;
        let resolution = input.resolution;
        let columns = (out.bbox.width() / resolution).round() as usize;
        let rows = (out.bbox.height() / resolution).round() as usize;
        // gdal_fillnodata stops the search at the raster edge and leaves its first and last rows unsmoothed
        let raster_window = match self.input_extent {
            Some(extent) => input.bbox.intersection(&align_outward(
                &extent,
                input.bbox.min_x,
                input.bbox.max_y,
                resolution,
            )),
            None => Some(input.bbox),
        };
        let placed = match raster_window {
            Some(raster_window) => {
                let raster = input.crop_to(&raster_window);
                let cropped = raster.bands.band(0).expect("one band");
                let filled = gdal_fill_nodata(
                    &cropped.to_raster(),
                    self.maximum_distance,
                    self.smoothing_iterations,
                );
                let filled =
                    narrowed_like(cropped, raster.width(), raster.height(), resolution, filled);
                let offset = PixelOffset {
                    col: ((raster.bbox.min_x - out.bbox.min_x) / resolution).round() as isize,
                    row: ((out.bbox.max_y - raster.bbox.max_y) / resolution).round() as isize,
                };
                mosaicked(&[(&filled, offset)], columns, rows, resolution)?
            }
            None => picked(band, columns, rows, resolution, |_| None),
        };
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(vec![placed])?,
            bbox: out.bbox,
            resolution,
            crs: input.crs.clone(),
        }))
    }
}
