use std::f64::consts::PI;
use std::ops::Range;
use std::str::FromStr;

use terrano_core::{Raster, TypedBand};

use crate::bands::{RasterBands, f64_cells, narrowed_cells, narrowed_like, picked};
use crate::caps::{BandKinds, ValueKind};
use crate::chunk::RasterChunk;
use crate::engine::align_outward;
use crate::error::Result;
use crate::window::{Bbox, WindowReq};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resampling {
    Nearest,
    Kernel(Kernel),
    Footprint(Footprint),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kernel {
    Bilinear,
    Cubic,
    CubicSpline,
    Lanczos,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Footprint {
    Average,
    Mode,
    Min,
    Max,
    Median,
}

const RESAMPLING_NAMES: [(&str, Resampling); 10] = [
    ("near", Resampling::Nearest),
    ("bilinear", Resampling::Kernel(Kernel::Bilinear)),
    ("cubic", Resampling::Kernel(Kernel::Cubic)),
    ("cubicspline", Resampling::Kernel(Kernel::CubicSpline)),
    ("lanczos", Resampling::Kernel(Kernel::Lanczos)),
    ("average", Resampling::Footprint(Footprint::Average)),
    ("mode", Resampling::Footprint(Footprint::Mode)),
    ("min", Resampling::Footprint(Footprint::Min)),
    ("max", Resampling::Footprint(Footprint::Max)),
    ("med", Resampling::Footprint(Footprint::Median)),
];

impl FromStr for Resampling {
    type Err = String;

    fn from_str(name: &str) -> std::result::Result<Resampling, String> {
        RESAMPLING_NAMES
            .iter()
            .find(|(known, _)| *known == name)
            .map(|&(_, resampling)| resampling)
            .ok_or_else(|| {
                let names: Vec<&str> = RESAMPLING_NAMES.iter().map(|(known, _)| *known).collect();
                format!(
                    "{name} is not a resampling method, the methods are {}",
                    names.join(", ")
                )
            })
    }
}

impl Resampling {
    pub(crate) fn margin_cells(self) -> f64 {
        match self {
            Resampling::Nearest | Resampling::Footprint(_) => 2.0,
            // GridSpec::snap_level reads a level at most twice as fine as the output, which at most doubles the kernel reach
            Resampling::Kernel(kernel) => 2.0 * kernel.radius() + 2.0,
        }
    }
}

impl Kernel {
    fn radius(self) -> f64 {
        match self {
            Kernel::Bilinear => 1.0,
            Kernel::Cubic | Kernel::CubicSpline => 2.0,
            Kernel::Lanczos => 3.0,
        }
    }

    pub(crate) fn reach(self, scale: f64) -> f64 {
        (self.radius() / scale.min(1.0)).ceil()
    }

    fn weight(self, x: f64) -> f64 {
        let distance = x.abs();
        match self {
            Kernel::Bilinear => (1.0 - distance).max(0.0),
            // keys with a = -0.5, gdal's CubicKernel
            Kernel::Cubic if distance <= 1.0 => x * x * (1.5 * distance - 2.5) + 1.0,
            Kernel::Cubic if distance <= 2.0 => {
                x * x * (-0.5 * distance + 2.5) - 4.0 * distance + 2.0
            }
            // gdal's GWKBSpline is the cubic b-spline times six, and every kernel sum is divided by its weights
            Kernel::CubicSpline if distance < 1.0 => {
                3.0 * distance.powi(3) - 6.0 * distance * distance + 4.0
            }
            Kernel::CubicSpline if distance < 2.0 => (2.0 - distance).powi(3),
            // gdal's GWKBSpline leaves out the (x - 2) cubed term, which a widened kernel reaches
            Kernel::CubicSpline if x >= 2.0 => -(x - 2.0).powi(3),
            Kernel::Lanczos if x == 0.0 => 1.0,
            Kernel::Lanczos if distance < 3.0 => {
                let pi_x = PI * x;
                3.0 * pi_x.sin() * (pi_x / 3.0).sin() / (pi_x * pi_x)
            }
            Kernel::Cubic | Kernel::CubicSpline | Kernel::Lanczos => 0.0,
        }
    }
}

fn cell_value(cells: &Raster, column: i64, row: i64) -> Option<f64> {
    let inside =
        (0..cells.width() as i64).contains(&column) && (0..cells.height() as i64).contains(&row);
    if !inside {
        return None;
    }
    let value = cells.data()[row as usize * cells.width() + column as usize];
    (!cells.is_nodata(value) && value.is_finite()).then_some(value)
}

fn center_value(cells: &Raster, (x, y): (f64, f64)) -> Option<(usize, f64)> {
    let (width, height) = (cells.width() as f64, cells.height() as f64);
    // gdal's GWKCheckAndComputeSrcOffsets moves a point 1e-10 to the right and down before taking its pixel
    let inside = x >= 0.0 && y >= 0.0 && x + 1e-10 <= width && y + 1e-10 <= height;
    if !inside {
        return None;
    }
    let column = ((x + 1e-10) as i64).min(cells.width() as i64 - 1);
    let row = ((y + 1e-10) as i64).min(cells.height() as i64 - 1);
    let value = cell_value(cells, column, row)?;
    Some((row as usize * cells.width() + column as usize, value))
}

fn bilinear_value(cells: &Raster, (x, y): (f64, f64)) -> Option<f64> {
    let column = (x - 0.5).floor();
    let row = (y - 0.5).floor();
    let ratio_x = 1.5 - (x - column);
    let ratio_y = 1.5 - (y - row);
    let (column, row) = (column as i64, row as i64);
    let corners = [
        (column, row, ratio_x * ratio_y),
        (column + 1, row, (1.0 - ratio_x) * ratio_y),
        (column, row + 1, ratio_x * (1.0 - ratio_y)),
        (column + 1, row + 1, (1.0 - ratio_x) * (1.0 - ratio_y)),
    ];
    let (mut sum, mut divisor) = (0.0, 0.0);
    for (column, row, weight) in corners {
        if let Some(value) = cell_value(cells, column, row) {
            sum += value * weight;
            divisor += weight;
        }
    }
    if divisor < 1e-5 {
        return None;
    }
    Some(if divisor == 1.0 { sum } else { sum / divisor })
}

fn cubic_weights(x: f64) -> [f64; 4] {
    let half_x = 0.5 * x;
    let three_x = 3.0 * x;
    let half_x_squared = half_x * x;
    [
        half_x * (-1.0 + x * (2.0 - x)),
        1.0 + half_x_squared * (-5.0 + three_x),
        half_x * (1.0 + x * (4.0 - three_x)),
        half_x_squared * (-1.0 + x),
    ]
}

fn cubic_value(cells: &Raster, (x, y): (f64, f64)) -> Option<f64> {
    let column = (x - 0.5).floor();
    let row = (y - 0.5).floor();
    let weights_x = cubic_weights(x - 0.5 - column);
    let weights_y = cubic_weights(y - 0.5 - row);
    let mut sum = 0.0;
    for (j, weight_y) in (-1..).zip(weights_y) {
        let mut row_sum = 0.0;
        for (i, weight_x) in (-1..).zip(weights_x) {
            // gdal's GWKCubicResample4Sample falls back on bilinear when any of the 16 pixels is missing
            let Some(value) = cell_value(cells, column as i64 + i, row as i64 + j) else {
                return bilinear_value(cells, (x, y));
            };
            row_sum += value * weight_x;
        }
        sum += row_sum * weight_y;
    }
    Some(sum)
}

fn axis_weights(kernel: Kernel, scale: f64, position: f64, weights: &mut Vec<f64>) -> i64 {
    let cell = (position - 0.5).floor();
    let offset = position - 0.5 - cell;
    let step = scale.min(1.0);
    let reach = kernel.reach(scale) as i64;
    weights.clear();
    weights.extend((-reach..=reach).map(|i| kernel.weight((i as f64 - offset) * step)));
    cell as i64 - reach
}

fn kernel_value(
    kernel: Kernel,
    cells: &Raster,
    (scale_x, scale_y): (f64, f64),
    point: (f64, f64),
    (weights_x, weights_y): &mut (Vec<f64>, Vec<f64>),
) -> Option<f64> {
    // gdal's CanUse4SamplesFormula
    let four_samples = scale_x > 0.5 && scale_y > 0.5;
    match kernel {
        Kernel::Bilinear if four_samples => return bilinear_value(cells, point),
        Kernel::Cubic if four_samples => return cubic_value(cells, point),
        _ => {}
    }
    let first_column = axis_weights(kernel, scale_x, point.0, weights_x);
    let first_row = axis_weights(kernel, scale_y, point.1, weights_y);
    let (mut sum, mut weight) = (0.0, 0.0);
    for (row, weight_y) in (first_row..).zip(weights_y.iter()) {
        let (mut row_sum, mut row_weight) = (0.0, 0.0);
        for (column, weight_x) in (first_column..).zip(weights_x.iter()) {
            if let Some(value) = cell_value(cells, column, row) {
                row_sum += value * weight_x;
                row_weight += weight_x;
            }
        }
        sum += row_sum * weight_y;
        weight += row_weight * weight_y;
    }
    if weight < 1e-6 {
        return None;
    }
    // gdal's GWKResample divides by the weights only when they sum further than 1e-5 from one
    Some(if (0.99999..=1.00001).contains(&weight) {
        sum
    } else {
        sum / weight
    })
}

pub(crate) struct ScaleWindow {
    pub(crate) first_column: f64,
    pub(crate) first_row: f64,
    pub(crate) columns: usize,
    pub(crate) rows: usize,
}

fn square_lengths(
    to_input_pixel: &impl Fn(f64, f64) -> Option<(f64, f64)>,
    (x, y): (f64, f64),
) -> Option<(f64, f64)> {
    let top_left = to_input_pixel(x, y)?;
    let top_right = to_input_pixel(x + 1.0, y)?;
    let bottom_left = to_input_pixel(x, y + 1.0)?;
    let bottom_right = to_input_pixel(x + 1.0, y + 1.0)?;
    let edge = |from: (f64, f64), to: (f64, f64)| (to.0 - from.0, to.1 - from.1);
    let squared = |(x, y): (f64, f64)| x * x + y * y;
    let (top, bottom) = (edge(top_left, top_right), edge(bottom_left, bottom_right));
    let (left, right) = (edge(top_left, bottom_left), edge(top_right, bottom_right));
    // gdal's thresholds: top and bottom within about 20 degrees of the x axis, opposite sides within 10 percent
    let unrotated = top.1.abs() < 0.35 * top.0
        && bottom.1.abs() < 0.35 * bottom.0
        && (squared(top) - squared(bottom)).abs() < 0.1 * squared(top)
        && (squared(left) - squared(right)).abs() < 0.1 * squared(left);
    if unrotated {
        return Some((
            (squared(top) * squared(bottom)).sqrt().sqrt(),
            (squared(left) * squared(right)).sqrt().sqrt(),
        ));
    }
    let ring = [top_left, top_right, bottom_right, bottom_left];
    let twice_area: f64 = (0..4)
        .map(|i| ring[i].0 * (ring[(i + 1) % 4].1 - ring[(i + 3) % 4].1))
        .sum();
    let side = (0.5 * twice_area.abs()).sqrt();
    Some((side, side))
}

pub(crate) fn kernel_scale(
    to_input_pixel: impl Fn(f64, f64) -> Option<(f64, f64)>,
    window: &ScaleWindow,
) -> (f64, f64) {
    let sample = |points: usize, length: usize, index: usize| {
        let last_shift = if index > 0 && index == points - 1 {
            -1.0
        } else {
            0.0
        };
        if points == 1 {
            0.0
        } else {
            last_shift + (index * length) as f64 / (points - 1) as f64
        }
    };
    // gdal's PerformWarp averages the scales of unit squares at up to 10 by 10 points
    let (points_x, points_y) = (window.columns.min(10), window.rows.min(10));
    let mut scales: Vec<(f64, f64)> = (0..points_y)
        .flat_map(|row| (0..points_x).map(move |column| (column, row)))
        .filter_map(|(column, row)| {
            let x = window.first_column + sample(points_x, window.columns, column);
            let y = window.first_row + sample(points_y, window.rows, row);
            square_lengths(&to_input_pixel, (x, y))
        })
        .filter(|&(x_length, y_length)| x_length > 1e-10 && y_length > 1e-10)
        .map(|(x_length, y_length)| (1.0 / x_length, 1.0 / y_length))
        .collect();
    scales.sort_by(|a, b| (a.0 * a.1).total_cmp(&(b.0 * b.1)));
    let largest_x = scales.iter().map(|scale| scale.0).fold(0.0, f64::max);
    let largest_y = scales.iter().map(|scale| scale.1).fold(0.0, f64::max);
    let (mut mean_x, mut mean_y, mut count) = (0.0, 0.0, 0.0);
    // gdal drops squares under a tenth of the largest scale, found at polar discontinuities
    for (x, y) in scales {
        if x > 0.1 * largest_x && y > 0.1 * largest_y {
            count += 1.0;
            mean_x += (x - mean_x) * (1.0 / count);
            mean_y += (y - mean_y) * (1.0 / count);
        }
    }
    let rounded = |scale: f64| {
        // gdal keeps a scale of one when no square transforms
        if scale <= 0.0 {
            return 1.0;
        }
        // gdal moves a scale whose reciprocal is within 0.05 of a whole number onto it
        let whole = (1.0 / scale).round();
        if scale < 1.0 && (1.0 / scale - whole).abs() < 0.05 {
            1.0 / whole
        } else {
            scale
        }
    };
    (rounded(mean_x), rounded(mean_y))
}

struct FootprintAxis {
    cells: Range<usize>,
    low: f64,
    high: f64,
}

fn footprint_axis(start: f64, end: f64, len: usize) -> Option<FootprintAxis> {
    const EPSILON: f64 = 1e-10;
    let (low, high) = if start > end {
        (end, start)
    } else {
        (start, end)
    };
    if !(high > -EPSILON && low < len as f64 + EPSILON) {
        return None;
    }
    let first = (low + EPSILON).floor().max(0.0) as usize;
    let mut last = ((high - EPSILON).ceil().max(0.0) as usize).min(len);
    if first == last && last < len {
        last += 1;
    }
    Some(FootprintAxis {
        cells: first..last,
        low,
        high,
    })
}

impl FootprintAxis {
    // gdal's COMPUTE_WEIGHT
    fn covered_share(&self, index: usize) -> f64 {
        if index == self.cells.start && self.cells.len() == 1 {
            1.0
        } else if index == self.cells.start {
            1.0 - (self.low - self.cells.start as f64)
        } else if index + 1 == self.cells.end {
            1.0 - (self.cells.end as f64 - self.high)
        } else {
            1.0
        }
    }
}

#[derive(Clone, Copy)]
enum ModeCounting {
    // gdal's histogram for 8 and 16 bit integers, where a value takes the lead on its first cell
    Histogram,
    // gdal's GWKModeRealType for the other types, where a value takes the lead only from its second cell
    List,
}

fn weighted_mode(cells: impl Iterator<Item = (f64, f64)>, counting: ModeCounting) -> Option<f64> {
    let mut counts: Vec<(f64, f32)> = Vec::new();
    let mut lead: Option<usize> = None;
    for (value, weight) in cells {
        let (at, first_cell) = match counts.iter().position(|(counted, _)| *counted == value) {
            Some(at) => {
                counts[at].1 += weight as f32;
                (at, false)
            }
            None => {
                counts.push((value, weight as f32));
                (counts.len() - 1, true)
            }
        };
        let takes_lead = match lead {
            None => true,
            Some(_) if first_cell && matches!(counting, ModeCounting::List) => false,
            Some(lead) => counts[at].1 > counts[lead].1,
        };
        if takes_lead {
            lead = Some(at);
        }
    }
    lead.map(|lead| counts[lead].0)
}

fn footprint_value(
    footprint: Footprint,
    cells: &Raster,
    counting: ModeCounting,
    top_left: (f64, f64),
    bottom_right: (f64, f64),
) -> Option<f64> {
    let columns = footprint_axis(top_left.0, bottom_right.0, cells.width())?;
    let rows = footprint_axis(top_left.1, bottom_right.1, cells.height())?;
    let covered = rows.cells.clone().flat_map(|row| {
        let columns = &columns;
        let row_share = rows.covered_share(row);
        columns.cells.clone().filter_map(move |column| {
            let value = cell_value(cells, column as i64, row as i64)?;
            Some((value, row_share * columns.covered_share(column)))
        })
    });
    match footprint {
        Footprint::Average => {
            let (mut total, mut mean) = (0.0, 0.0);
            for (value, weight) in covered.filter(|(_, weight)| *weight > 0.0) {
                total += weight;
                mean += (weight / total) * (value - mean);
            }
            (total > 0.0).then_some(mean)
        }
        Footprint::Mode => weighted_mode(covered, counting),
        Footprint::Min => covered.map(|(value, _)| value).min_by(f64::total_cmp),
        Footprint::Max => covered.map(|(value, _)| value).max_by(f64::total_cmp),
        Footprint::Median => {
            let mut values: Vec<f64> = covered.map(|(value, _)| value).collect();
            values.sort_by(f64::total_cmp);
            // gdal's quantile index, ceil(0.5 n - 1) in single precision
            let middle = (0.5f32 * values.len() as f32 - 1.0).ceil().max(0.0) as usize;
            values.get(middle).copied()
        }
    }
}

const CELLS_PER_THREAD: usize = 4096;

pub(crate) fn mapped_in_parallel<S, T: Clone + Default + Send>(
    count: usize,
    scratch: impl Fn() -> S + Sync,
    value: impl Fn(&mut S, usize) -> T + Sync,
) -> Vec<T> {
    let threads = std::thread::available_parallelism()
        .map_or(1, std::num::NonZeroUsize::get)
        .min(count.div_ceil(CELLS_PER_THREAD))
        .max(1);
    let band_length = count.div_ceil(threads).max(1);
    let mut values = vec![T::default(); count];
    std::thread::scope(|scope| {
        for (band, slots) in values.chunks_mut(band_length).enumerate() {
            let (scratch, value) = (&scratch, &value);
            scope.spawn(move || {
                let mut scratch = scratch();
                for (index, slot) in (band * band_length..).zip(slots) {
                    *slot = value(&mut scratch, index);
                }
            });
        }
    });
    values
}

pub(crate) fn resampled_bands<'a>(
    resampling: Resampling,
    input: impl IntoIterator<Item = &'a TypedBand>,
    (cols, rows): (usize, usize),
    cell_size: f64,
    scale: impl FnOnce() -> (f64, f64),
    to_input_pixel: impl Fn(f64, f64) -> Option<(f64, f64)> + Sync,
) -> Result<Vec<TypedBand>> {
    let centers = || -> Vec<Option<(f64, f64)>> {
        mapped_in_parallel(
            cols * rows,
            || (),
            |_, index| to_input_pixel((index % cols) as f64 + 0.5, (index / cols) as f64 + 0.5),
        )
    };
    let bands = input.into_iter();
    match resampling {
        Resampling::Nearest => {
            let centers = centers();
            bands
                .map(|band| {
                    let cells = band.to_raster()?;
                    Ok(picked(band, cols, rows, cell_size, |index| {
                        center_value(&cells, centers[index]?).map(|(at, _)| at)
                    }))
                })
                .collect()
        }
        Resampling::Kernel(kernel) => {
            let centers = centers();
            let scale = scale();
            bands
                .map(|band| {
                    let cells = band.to_raster()?;
                    let values = mapped_in_parallel(
                        centers.len(),
                        || (Vec::new(), Vec::new()),
                        |weights, index| {
                            centers[index]
                                .filter(|&center| center_value(&cells, center).is_some())
                                .and_then(|center| {
                                    kernel_value(kernel, &cells, scale, center, weights)
                                })
                                .unwrap_or(f64::NAN)
                        },
                    );
                    narrowed_like(band, cols, rows, cell_size, values)
                })
                .collect()
        }
        Resampling::Footprint(footprint) => {
            let corners = mapped_in_parallel(
                (cols + 1) * (rows + 1),
                || (),
                |_, index| to_input_pixel((index % (cols + 1)) as f64, (index / (cols + 1)) as f64),
            );
            bands
                .map(|band| {
                    let counting = match band {
                        TypedBand::U8 { .. }
                        | TypedBand::I8 { .. }
                        | TypedBand::U16 { .. }
                        | TypedBand::I16 { .. } => ModeCounting::Histogram,
                        _ => ModeCounting::List,
                    };
                    let cells = band.to_raster()?;
                    let values = mapped_in_parallel(
                        cols * rows,
                        || (),
                        |_, index| {
                            let (column, row) = (index % cols, index / cols);
                            let top_left = corners[row * (cols + 1) + column];
                            let bottom_right = corners[(row + 1) * (cols + 1) + column + 1];
                            top_left
                                .zip(bottom_right)
                                .and_then(|(top_left, bottom_right)| {
                                    footprint_value(
                                        footprint,
                                        &cells,
                                        counting,
                                        top_left,
                                        bottom_right,
                                    )
                                })
                                .unwrap_or(f64::NAN)
                        },
                    );
                    narrowed_like(band, cols, rows, cell_size, values)
                })
                .collect()
        }
    }
}

pub(crate) fn highest_covered_band(
    band: &TypedBand,
    (cols, rows): (usize, usize),
    cell_size: f64,
    to_input_pixel: impl Fn(f64, f64) -> Option<(f64, f64)>,
    to_output_pixel: impl Fn(f64, f64) -> (f64, f64),
) -> Result<TypedBand> {
    let cells = band.to_raster()?;
    let finite_cells = f64_cells(band)?;
    let mut highest: Vec<Option<(usize, f64)>> = vec![None; cols * rows];
    for at in 0..cells.data().len() {
        let Some(value) = finite_cells.finite_value(at) else {
            continue;
        };
        let (column, row) = (at % cells.width(), at / cells.width());
        let (x, y) = to_output_pixel(column as f64 + 0.5, row as f64 + 0.5);
        if !(0.0..cols as f64).contains(&x) || !(0.0..rows as f64).contains(&y) {
            continue;
        }
        let covering = &mut highest[y as usize * cols + x as usize];
        if covering.is_none_or(|(_, highest_value)| value > highest_value) {
            *covering = Some((at, value));
        }
    }
    Ok(picked(band, cols, rows, cell_size, |index| {
        let center = || to_input_pixel((index % cols) as f64 + 0.5, (index / cols) as f64 + 0.5);
        highest[index]
            .or_else(|| center_value(&cells, center()?))
            .map(|(at, _)| at)
    }))
}

pub fn resample_to_grid(
    src: &RasterChunk,
    bbox: &Bbox,
    cols: usize,
    rows: usize,
    value_kinds: &BandKinds,
) -> Result<RasterChunk> {
    let out_res_x = bbox.width() / cols as f64;
    let out_res_y = bbox.height() / rows as f64;
    let center = |index: usize| {
        let (row, col) = (index / cols, index % cols);
        Some((
            bbox.min_x + (col as f64 + 0.5) * out_res_x,
            bbox.max_y - (row as f64 + 0.5) * out_res_y,
        ))
    };
    let grid = OutputGrid {
        cols,
        rows,
        cell_size: out_res_x,
        cell_size_in_input_crs: out_res_x,
    };
    let bands = src
        .bands
        .bands()
        .iter()
        .enumerate()
        .map(|(bi, band)| resampled_band(band, value_kinds.band(bi), src, &grid, center))
        .collect::<Result<_>>()?;
    Ok(RasterChunk {
        bands: RasterBands::new(bands)?,
        bbox: *bbox,
        resolution: out_res_x,
        crs: src.crs.clone(),
    })
}

pub(crate) fn resampled_from_grid(
    req: &WindowReq,
    (origin_x, origin_y): (f64, f64),
    level_resolution: f64,
    value_kinds: &BandKinds,
    read: impl FnOnce(&WindowReq) -> Result<RasterChunk>,
) -> Result<RasterChunk> {
    let resolution = (req.resolution / level_resolution).round().max(1.0) * level_resolution;
    let region = align_outward(
        &req.bbox.expand(2.0 * resolution),
        origin_x,
        origin_y,
        resolution,
    );
    let chunk = read(&req.with_window(region, resolution))?;
    let cols = (req.bbox.width() / req.resolution).round() as usize;
    let rows = (req.bbox.height() / req.resolution).round() as usize;
    resample_to_grid(&chunk, &req.bbox, cols, rows, value_kinds)
}

pub(crate) struct OutputGrid {
    pub(crate) cols: usize,
    pub(crate) rows: usize,
    pub(crate) cell_size: f64,
    pub(crate) cell_size_in_input_crs: f64,
}

pub(crate) fn resampled_band(
    band: &TypedBand,
    value_kind: ValueKind,
    chunk: &RasterChunk,
    grid: &OutputGrid,
    point: impl Fn(usize) -> Option<(f64, f64)> + Sync,
) -> Result<TypedBand> {
    let cells = f64_cells(band)?;
    match value_kind {
        ValueKind::Categorical => Ok(picked(
            band,
            grid.cols,
            grid.rows,
            grid.cell_size,
            |index| {
                let (x, y) = point(index)?;
                nearest_index(chunk, x, y).filter(|&at| cells.finite_value(at).is_some())
            },
        )),
        ValueKind::Peak => Ok(picked(
            band,
            grid.cols,
            grid.rows,
            grid.cell_size,
            |index| {
                let (x, y) = point(index)?;
                peak_index(chunk, x, y, grid.cell_size_in_input_crs, |at| {
                    cells.finite_value(at)
                })
            },
        )),
        ValueKind::Continuous => {
            narrowed_cells(band, grid.cols, grid.rows, grid.cell_size, |index| {
                let (x, y) = point(index)?;
                sample_bilinear(chunk, x, y, |at| cells.finite_value(at))
            })
        }
    }
}

pub(crate) fn sample_point(
    value_kind: ValueKind,
    band: &Raster,
    chunk: &RasterChunk,
    x: f64,
    y: f64,
) -> Option<f64> {
    let finite_value = |at: usize| {
        let value = band.data()[at];
        (!band.is_nodata(value) && value.is_finite()).then_some(value)
    };
    match value_kind {
        ValueKind::Continuous => sample_bilinear(chunk, x, y, finite_value),
        ValueKind::Categorical | ValueKind::Peak => {
            nearest_index(chunk, x, y).and_then(finite_value)
        }
    }
}

fn sample_bilinear(
    chunk: &RasterChunk,
    x: f64,
    y: f64,
    finite_value: impl Fn(usize) -> Option<f64>,
) -> Option<f64> {
    let res = chunk.resolution;
    let fx = (x - chunk.bbox.min_x) / res - 0.5;
    let fy = (chunk.bbox.max_y - y) / res - 0.5;
    let c0 = fx.floor();
    let r0 = fy.floor();
    let tx = fx - c0;
    let ty = fy - r0;
    let sample = |r: f64, c: f64| -> Option<f64> {
        if r < 0.0 || c < 0.0 {
            return None;
        }
        let (r, c) = (r as usize, c as usize);
        if r >= chunk.height() || c >= chunk.width() {
            return None;
        }
        finite_value(r * chunk.width() + c)
    };
    let v00 = sample(r0, c0);
    let v01 = sample(r0, c0 + 1.0);
    let v10 = sample(r0 + 1.0, c0);
    let v11 = sample(r0 + 1.0, c0 + 1.0);
    let w = [
        (1.0 - tx) * (1.0 - ty),
        tx * (1.0 - ty),
        (1.0 - tx) * ty,
        tx * ty,
    ];
    match (v00, v01, v10, v11) {
        (Some(a), Some(b), Some(c), Some(d)) => Some(a * w[0] + b * w[1] + c * w[2] + d * w[3]),
        // some neighbors missing: nearest present one, ignoring neighbors
        // whose weight is float jitter so a point on a pixel center never
        // takes a value a whole pixel away
        _ => [v00, v01, v10, v11]
            .iter()
            .zip(w)
            .filter(|(_, w)| *w > 1e-6)
            .filter_map(|(v, w)| v.map(|v| (w, v)))
            .max_by(|a, b| a.0.total_cmp(&b.0))
            .map(|(_, v)| v),
    }
}

pub(crate) fn nearest_index(chunk: &RasterChunk, x: f64, y: f64) -> Option<usize> {
    let col = ((x - chunk.bbox.min_x) / chunk.resolution).floor();
    let row = ((chunk.bbox.max_y - y) / chunk.resolution).floor();
    if col.is_nan() || row.is_nan() || col < 0.0 || row < 0.0 {
        return None;
    }
    let (row, col) = (row as usize, col as usize);
    if row >= chunk.height() || col >= chunk.width() {
        return None;
    }
    Some(row * chunk.width() + col)
}

pub(crate) fn centers_within(offset_cells: f64, half_width_cells: f64, len: usize) -> Range<usize> {
    let first = (offset_cells - half_width_cells - 0.5).ceil().max(0.0) as usize;
    let end = (offset_cells + half_width_cells - 0.5).ceil().max(0.0) as usize;
    first.min(len)..end.min(len)
}

pub(crate) fn peak_index(
    chunk: &RasterChunk,
    x: f64,
    y: f64,
    cell_size_in_input_crs: f64,
    value: impl Fn(usize) -> Option<f64>,
) -> Option<usize> {
    let half_width_cells = cell_size_in_input_crs / chunk.resolution / 2.0;
    let rows = centers_within(
        (chunk.bbox.max_y - y) / chunk.resolution,
        half_width_cells,
        chunk.height(),
    );
    let cols = centers_within(
        (x - chunk.bbox.min_x) / chunk.resolution,
        half_width_cells,
        chunk.width(),
    );
    let width = chunk.width();
    let highest_covered = rows
        .flat_map(|row| cols.clone().map(move |col| row * width + col))
        .filter_map(|at| value(at).map(|v| (at, v)))
        .max_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(at, _)| at);
    highest_covered.or_else(|| nearest_index(chunk, x, y).filter(|&at| value(at).is_some()))
}

pub(crate) fn reduce_block(value_kind: ValueKind, values: &mut [f64]) -> Option<f64> {
    if values.is_empty() {
        return None;
    }
    match value_kind {
        // std's f64 sum starts from negative zero
        ValueKind::Continuous => {
            Some(values.iter().fold(0.0, |sum, v| sum + v) / values.len() as f64)
        }
        ValueKind::Categorical => {
            values.sort_by(f64::total_cmp);
            let (mut mode, mut mode_count) = (values[0], 0);
            for run in values.chunk_by(|a, b| a == b) {
                if run.len() > mode_count {
                    (mode, mode_count) = (run[0], run.len());
                }
            }
            Some(mode)
        }
        ValueKind::Peak => values.iter().copied().max_by(f64::total_cmp),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Crs;
    use terrano_core::SampleGrid;

    fn chunk_of(band: TypedBand) -> RasterChunk {
        let (width, height) = (band.width() as f64, band.height() as f64);
        RasterChunk {
            bands: RasterBands::new(vec![band]).unwrap(),
            bbox: Bbox::new(0.0, 0.0, width, height),
            resolution: 1.0,
            crs: Crs::wgs84(),
        }
    }

    fn float_chunk(width: usize, values: Vec<f64>) -> RasterChunk {
        let height = values.len() / width;
        chunk_of(TypedBand::F64(
            Raster::from_vec(width, height, values, 1.0, f64::NAN).unwrap(),
        ))
    }

    // output pixel corners land on input pixel corners scaled by `factor`, then shifted by `shift` input pixels
    fn resampled(
        method: &str,
        input: &RasterChunk,
        (cols, rows): (usize, usize),
        factor: f64,
        shift: (f64, f64),
    ) -> Vec<f64> {
        let whole_output = ScaleWindow {
            first_column: 0.0,
            first_row: 0.0,
            columns: cols,
            rows,
        };
        let to_input_pixel = |col, row| Some((col * factor + shift.0, row * factor + shift.1));
        let bands = resampled_bands(
            method.parse().unwrap(),
            input.bands.bands(),
            (cols, rows),
            factor,
            || kernel_scale(to_input_pixel, &whole_output),
            to_input_pixel,
        );
        bands.unwrap()[0].to_raster().unwrap().data().to_vec()
    }

    #[test]
    fn gdalwarp_names_parse_and_other_names_are_refused() {
        assert_eq!(
            "cubicspline".parse(),
            Ok(Resampling::Kernel(Kernel::CubicSpline))
        );
        assert_eq!("med".parse(), Ok(Resampling::Footprint(Footprint::Median)));
        assert_eq!("near".parse(), Ok(Resampling::Nearest));
        let refused = "bicubic".parse::<Resampling>().unwrap_err();
        assert!(refused.contains("near, bilinear, cubic"), "{refused}");
    }

    #[test]
    fn on_its_own_grid_cubic_and_lanczos_keep_each_cell_and_cubicspline_smooths() {
        let mut spike = vec![0.0; 25];
        spike[12] = 36.0;
        let input = float_chunk(5, spike.clone());
        assert_eq!(resampled("cubic", &input, (5, 5), 1.0, (0.0, 0.0)), spike);
        let lanczos = resampled("lanczos", &input, (5, 5), 1.0, (0.0, 0.0));
        assert!(
            lanczos
                .iter()
                .zip(&spike)
                .all(|(a, b)| (a - b).abs() < 1e-9),
            "{lanczos:?}"
        );
        // the cubic b-spline weighs a cell and its neighbours 4/6 and 1/6 along each axis
        let spline = resampled("cubicspline", &input, (5, 5), 1.0, (0.0, 0.0));
        for (at, expected) in [(12, 16.0), (11, 4.0), (6, 1.0), (0, 0.0)] {
            assert!((spline[at] - expected).abs() < 1e-9, "{at}: {spline:?}");
        }
    }

    #[test]
    fn gdals_cubic_b_spline_goes_negative_past_two_on_the_positive_side_only() {
        assert_eq!(Kernel::CubicSpline.weight(1.5), 0.125);
        assert_eq!(Kernel::CubicSpline.weight(-2.5), 0.0);
        assert_eq!(Kernel::CubicSpline.weight(2.5), -0.125);
    }

    #[test]
    fn kernels_downsampling_by_two_widen_and_average_out_a_one_cell_pattern() {
        let stripes: Vec<f64> = (0..16 * 16).map(|i| f64::from(i % 2) * 2.0).collect();
        let input = float_chunk(16, stripes);
        // output pixel (4, 4) centres on input cell (9, 9), which holds 2
        let at = 4 * 8 + 4;
        for method in ["bilinear", "cubic", "cubicspline", "lanczos"] {
            let widened = resampled(method, &input, (8, 8), 2.0, (0.5, 0.5));
            assert!(
                (widened[at] - 1.0).abs() < 0.01,
                "{method}: {}",
                widened[at]
            );
        }
        let unscaled = resampled("lanczos", &input, (16, 16), 1.0, (0.0, 0.0));
        assert!((unscaled[9 * 16 + 9] - 2.0).abs() < 1e-9);
    }

    #[test]
    fn cubic_next_to_nodata_falls_back_on_bilinear_and_a_nodata_centre_stays_nodata() {
        let squares: Vec<f64> = (0..16).map(|i| f64::from(i % 4).powi(2)).collect();
        // output pixel (1, 1) samples x 1.75, where keys reproduces x squared and bilinear does not
        let at = 4 + 1;
        let whole = resampled(
            "cubic",
            &float_chunk(4, squares.clone()),
            (4, 4),
            1.0,
            (0.25, 0.0),
        );
        assert!((whole[at] - 1.5625).abs() < 1e-12, "{}", whole[at]);
        let mut holed = squares;
        holed[15] = f64::NAN;
        let holed = resampled("cubic", &float_chunk(4, holed), (4, 4), 1.0, (0.25, 0.0));
        assert!((holed[at] - 1.75).abs() < 1e-12, "{}", holed[at]);
        assert!(holed[15].is_nan());
    }

    #[test]
    fn footprints_weigh_partly_covered_cells_and_median_takes_the_lower_middle() {
        let input = float_chunk(3, (1..=9).map(f64::from).collect());
        // output pixel (0, 0) covers cells 1, 2, 4 and 5 with weights 1, 0.5, 0.5 and 0.25
        let first = |method| resampled(method, &input, (2, 2), 1.5, (0.0, 0.0))[0];
        assert!((first("average") - 5.25 / 2.25).abs() < 1e-12);
        assert_eq!(first("med"), 2.0);
        assert_eq!(first("min"), 1.0);
        assert_eq!(first("max"), 5.0);
        assert_eq!(first("mode"), 1.0);
    }

    #[test]
    fn a_new_value_takes_the_mode_on_its_first_cell_only_in_gdals_histogram() {
        let cells = [(1.0, 0.25), (2.0, 1.0), (1.0, 0.25)];
        assert_eq!(
            weighted_mode(cells.into_iter(), ModeCounting::Histogram),
            Some(2.0)
        );
        assert_eq!(
            weighted_mode(cells.into_iter(), ModeCounting::List),
            Some(1.0)
        );
    }

    #[test]
    fn integer_outputs_round_halves_up() {
        let input = chunk_of(TypedBand::I16 {
            samples: SampleGrid::new(2, 2, 1.0, vec![-1i16, -2, -1, -2]).unwrap(),
            nodata: None,
        });
        assert_eq!(
            resampled("average", &input, (1, 1), 2.0, (0.0, 0.0)),
            [-1.0]
        );
    }

    #[test]
    fn a_scale_near_the_reciprocal_of_a_whole_number_moves_onto_it() {
        let window = ScaleWindow {
            first_column: 0.0,
            first_row: 0.0,
            columns: 8,
            rows: 8,
        };
        let scale =
            |factor: f64| kernel_scale(|col, row| Some((col * factor, row * factor)), &window);
        for (factor, expected) in [(1.97, 0.5), (1.9, 1.0 / 1.9), (0.5, 2.0)] {
            let (x, y) = scale(factor);
            assert!(
                (x - expected).abs() < 1e-12 && (y - expected).abs() < 1e-12,
                "{factor}: {x}, {y}"
            );
        }
    }
}
