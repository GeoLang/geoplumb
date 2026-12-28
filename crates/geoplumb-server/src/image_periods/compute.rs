use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::elements::stac::{format_rfc3339, reduce_values};
use geoplumb::elements::{BandMath, Cast, Composite, PlacedImage, RasterSrc};
use geoplumb::export::{ExportGrid, TiffOptions, write_geotiff};
use geoplumb::{Crs, Engine, Graph};
use serde::Serialize;
use terrano_core::{BandedRaster, Raster};

use super::search::{FoundImage, FoundOverpasses, Overpass};
use super::{PeriodPlan, PeriodStatistic, WINDOW_CELLS, file_name, value_kind_of, windows_of};
use crate::raster_op::cost::processors;
use crate::raster_op::summary::{RasterOpSummary, summary_of_values};

const MOST_WORKERS: usize = 4;

pub(super) fn memory_bytes(grid: &ExportGrid, periods: usize, images: usize) -> u64 {
    // the program, the blocks being decoded and the cache of the writer
    const BESIDE_THE_CELLS: usize = 192 << 20;
    let cells = grid.cols * grid.rows;
    let window_cells = cells.min(WINDOW_CELLS * WINDOW_CELLS);
    // an f64 result and a count for each period, and an f32 of every image for each window at work
    let bytes = cells * periods * 9 + MOST_WORKERS * window_cells * images * 4;
    (bytes + BESIDE_THE_CELLS) as u64
}

// files_read counts a file that covers half of the grid as a half
pub(super) fn seconds(grid: &ExportGrid, files_read: f64, are_in_another_crs: bool) -> f64 {
    // 4 threads of an ARM server took 150 to 220, and 700 to 720 with a change of crs
    let nanoseconds_per_cell_of_a_file = match are_in_another_crs {
        true => 1000.0,
        false => 300.0,
    };
    const NANOSECONDS_PER_CELL_WRITTEN: f64 = 260.0;
    let cells = (grid.cols * grid.rows) as f64;
    let threads = processors().min(MOST_WORKERS as f64);
    let read = cells * files_read * nanoseconds_per_cell_of_a_file / threads;
    (read + cells * NANOSECONDS_PER_CELL_WRITTEN) * 1e-9
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ImagesOfPeriod {
    pub period: super::Period,
    pub found: usize,
    pub too_cloudy: usize,
    pub used: usize,
    pub days: Vec<String>,
    pub fewest_per_cell: u8,
    pub most_per_cell: u8,
    pub square_metres_without_image: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct AreasOfChange {
    pub least_change: f64,
    pub fell_square_metres: f64,
    pub rose_square_metres: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct PeriodSummary {
    #[serde(flatten)]
    pub values: RasterOpSummary,
    // the period first, then the one it is compared with
    pub images: Vec<ImagesOfPeriod>,
    pub change: Option<AreasOfChange>,
    pub credit: String,
}

struct StatisticOfPeriod {
    values: Vec<f64>,
    images: ImagesOfPeriod,
}

struct Reduction<'a> {
    plan: &'a PeriodPlan,
    files: &'a Path,
    crs: &'a Crs,
    formula: &'a BandMath,
    composite: Composite,
}

struct WindowValues {
    values: Vec<f64>,
    counts: Vec<u8>,
}

impl Reduction<'_> {
    // cells that are cloudy or outside the image stay NaN
    fn add_image(
        &self,
        cells: &mut [f32],
        window: &ExportGrid,
        image: &FoundImage,
        name_of_file: impl Fn(usize) -> String,
    ) -> Result<(), String> {
        let files: Vec<_> = image.files().collect();
        let read = |index: usize| -> geoplumb::Result<_> {
            let path = self.files.join(name_of_file(index));
            let file = File::open(&path)
                .map_err(|error| geoplumb::Error::Source(format!("{}: {error}", path.display())))?;
            let placed = PlacedImage::open(file, self.crs)?;
            let value_kind = value_kind_of(index, files.len());
            if value_kind == ValueKind::Continuous && !placed.marks_absent_cells()? {
                return Err(geoplumb::Error::Source(
                    "the file of a band has no value for cells without one".into(),
                ));
            }
            placed.read(window, &self.plan.grid.bbox(), value_kind)
        };
        let in_image = |error: geoplumb::Error| format!("an image could not be read: {error}");
        let codes = read(files.len() - 1).map_err(in_image)?;
        let codes = codes.to_raster().map_err(|error| error.to_string())?;
        let clear_cells = &self.plan.collection.clear_cells;
        let is_needed: Vec<bool> = codes
            .data()
            .iter()
            .zip(cells.iter())
            .map(|(code, cell)| cell.is_nan() && clear_cells.is_clear(*code))
            .collect();
        if !is_needed.contains(&true) {
            return Ok(());
        }
        let bands = (0..image.bands.len())
            .map(read)
            .collect::<geoplumb::Result<Vec<_>>>()
            .map_err(in_image)?;
        let bands = bands
            .iter()
            .map(|band| band.to_raster().map_err(|error| error.to_string()))
            .collect::<Result<Vec<_>, _>>()?;
        let mut measured = vec![0.0; bands.len()];
        for (index, cell) in cells.iter_mut().enumerate() {
            if !is_needed[index] {
                continue;
            }
            for ((value, band), file) in measured.iter_mut().zip(&bands).zip(&image.bands) {
                let stored = band.data()[index];
                // the atmosphere is taken off dark cells with an error that can leave them below 0
                *value = match stored.is_finite() {
                    true => (stored * file.scale + file.offset).max(0.0),
                    false => f64::NAN,
                };
            }
            let value = self.formula.value(&measured);
            let is_in_range = match self.plan.measure.value_range {
                Some([lowest, highest]) => (lowest..=highest).contains(&value),
                None => value.is_finite(),
            };
            if is_in_range {
                *cell = value as f32;
            }
        }
        Ok(())
    }

    fn window(
        &self,
        period: usize,
        found: &FoundOverpasses,
        window: &ExportGrid,
        is_used: &[AtomicBool],
    ) -> Result<WindowValues, String> {
        let cells = window.cols * window.rows;
        let mut stack = Vec::with_capacity(found.used.len());
        for (index, Overpass { images, .. }) in found.used.iter().enumerate() {
            let mut of_overpass = vec![f32::NAN; cells];
            for (image, found) in images.iter().enumerate() {
                let name = |file| file_name(period, index, image, file);
                self.add_image(&mut of_overpass, window, found, name)?;
            }
            if of_overpass.iter().any(|value| !value.is_nan()) {
                is_used[index].store(true, Ordering::Relaxed);
                stack.push(of_overpass);
            }
        }
        let mut values = Vec::with_capacity(cells);
        let mut counts = Vec::with_capacity(cells);
        let mut of_cell = Vec::with_capacity(stack.len());
        for cell in 0..cells {
            of_cell.clear();
            of_cell.extend(
                stack
                    .iter()
                    .map(|image| f64::from(image[cell]))
                    .filter(|value| !value.is_nan()),
            );
            counts.push(of_cell.len() as u8);
            values.push(reduce_values(&mut of_cell, self.composite));
        }
        Ok(WindowValues { values, counts })
    }

    fn period(&self, index: usize) -> Result<StatisticOfPeriod, String> {
        let grid = &self.plan.grid;
        let (period, found) = &self.plan.periods[index];
        let is_used: Vec<AtomicBool> = found.used.iter().map(|_| AtomicBool::default()).collect();
        let windows: Vec<_> = windows_of(grid).collect();
        let next = AtomicUsize::new(0);
        let cells = grid.cols * grid.rows;
        let whole = Mutex::new(Ok(WindowValues {
            values: vec![f64::NAN; cells],
            counts: vec![0; cells],
        }));
        let work = || {
            while let Some((col, row, window)) = windows.get(next.fetch_add(1, Ordering::Relaxed)) {
                let computed = self.window(index, found, window, &is_used);
                let mut whole = whole.lock().expect("no worker panics with the lock");
                let Ok(result) = whole.as_mut() else { return };
                match computed {
                    Ok(computed) => {
                        for line in 0..window.rows {
                            let to = (row + line) * grid.cols + col;
                            let from = line * window.cols;
                            result.values[to..to + window.cols]
                                .copy_from_slice(&computed.values[from..from + window.cols]);
                            result.counts[to..to + window.cols]
                                .copy_from_slice(&computed.counts[from..from + window.cols]);
                        }
                    }
                    Err(reason) => {
                        *whole = Err(reason);
                        return;
                    }
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..(processors() as usize).min(MOST_WORKERS) {
                scope.spawn(work);
            }
        });
        let WindowValues { values, counts } = whole
            .into_inner()
            .expect("no worker panics with the lock")?;
        let mut days: Vec<String> = found
            .used
            .iter()
            .zip(&is_used)
            .filter(|(_, is_used)| is_used.load(Ordering::Relaxed))
            .map(|(overpass, _)| format_rfc3339(overpass.taken_ms)[..10].to_string())
            .collect();
        days.reverse();
        let without_image = counts.iter().filter(|count| **count == 0).count();
        Ok(StatisticOfPeriod {
            values,
            images: ImagesOfPeriod {
                period: period.clone(),
                found: found.found,
                too_cloudy: found.too_cloudy,
                used: days.len(),
                days,
                fewest_per_cell: counts.iter().copied().min().unwrap_or(0),
                most_per_cell: counts.iter().copied().max().unwrap_or(0),
                square_metres_without_image: without_image as f64 * grid.pixel_size.powi(2),
            },
        })
    }
}

fn composite_of(plan: &PeriodPlan) -> Composite {
    match plan.request.statistic {
        PeriodStatistic::Median => Composite::Median,
        PeriodStatistic::Mean => Composite::Mean,
        PeriodStatistic::Lowest => Composite::Min,
        PeriodStatistic::Highest => Composite::Max,
        PeriodStatistic::Latest => Composite::Latest,
        PeriodStatistic::StandardDeviation => Composite::StdDev,
        PeriodStatistic::Count => Composite::Count,
        PeriodStatistic::Percentile => {
            Composite::Percentile(plan.request.percent.expect("a percentile has a percent"))
        }
    }
}

fn areas_of_change(plan: &PeriodPlan, values: &[f64]) -> Option<AreasOfChange> {
    plan.request.compare_with.as_ref()?;
    // the least change of a measure is one of its values, and a count or a deviation is not
    let is_of_values = !matches!(
        plan.request.statistic,
        PeriodStatistic::Count | PeriodStatistic::StandardDeviation
    );
    let of_measure = plan.measure.least_change.filter(|_| is_of_values);
    let least_change = plan.request.least_change.or(of_measure)?;
    // a difference of f32 values can be a hair below the change they have in decimals
    let least = least_change - 1e-6;
    let square_metres = |is_counted: &dyn Fn(f64) -> bool| {
        values.iter().filter(|value| is_counted(**value)).count() as f64
            * plan.grid.pixel_size.powi(2)
    };
    Some(AreasOfChange {
        least_change,
        fell_square_metres: square_metres(&|value| value <= -least),
        rose_square_metres: square_metres(&|value| value >= least),
    })
}

async fn write_cells(
    grid: ExportGrid,
    crs: &Crs,
    values: Vec<f64>,
    output: &Path,
) -> Result<(), String> {
    let band = Raster::from_vec(grid.cols, grid.rows, values, grid.pixel_size, f64::NAN)
        .and_then(|band| BandedRaster::new(vec![band]))
        .map_err(|error| error.to_string())?;
    let cells = RasterSrc::new(
        band,
        grid.origin_x,
        grid.origin_y,
        crs.clone(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let cells = graph.add_source(Box::new(cells));
    let node = graph.add_transform(cells, Box::new(Cast::new(Dtype::F32.into())));
    const CACHE_BYTES: usize = 32 << 20;
    let engine = Engine::new(graph, CACHE_BYTES).map_err(|error| error.to_string())?;
    let not_written = |error: std::io::Error| format!("{}: {error}", output.display());
    let file = File::create(output).map_err(not_written)?;
    write_geotiff(
        Arc::new(engine),
        node,
        grid,
        None,
        TiffOptions::DEFLATE_COG,
        file,
    )
    .await
    .map(drop)
    .map_err(|error| error.to_string())
}

// files has the planned files by their names
pub async fn write_result(
    plan: &PeriodPlan,
    files: &Path,
    output: &Path,
) -> Result<PeriodSummary, String> {
    let crs = plan.crs()?;
    let formula = plan.measure.band_math()?;
    let reduction = Reduction {
        plan,
        files,
        crs: &crs,
        formula: &formula,
        composite: composite_of(plan),
    };
    let StatisticOfPeriod { mut values, images } = reduction.period(0)?;
    let mut images = vec![images];
    if plan.periods.len() > 1 {
        let earlier = reduction.period(1)?;
        for (value, earlier) in values.iter_mut().zip(earlier.values) {
            *value -= earlier;
        }
        images.push(earlier.images);
    }
    if values.iter().all(|value| value.is_nan()) {
        return Err(match images.len() {
            1 => "every image is cloudy over all of this area: choose a longer period".into(),
            _ => "no cell of this area has a clear image in both periods: choose longer periods"
                .to_string(),
        });
    }
    let change = areas_of_change(plan, &values);
    write_cells(plan.grid, &crs, values, output).await?;
    let written = File::open(output).map_err(|error| format!("{}: {error}", output.display()))?;
    Ok(PeriodSummary {
        values: summary_of_values(written, 1)?,
        images,
        change,
        credit: plan.collection.credit.clone(),
    })
}
