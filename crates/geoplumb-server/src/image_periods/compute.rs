use std::fs::File;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::elements::stac::{format_rfc3339, reduce_values};
use geoplumb::elements::{BandMath, Cast, Composite, PlacedImage, RasterSrc};
use geoplumb::export::{ExportGrid, TiffOptions, write_geotiff};
use geoplumb::{Crs, Engine, Graph};
use serde::Serialize;
use terrano_core::{BandedRaster, GapFill, Raster, TrendTest};

use super::results::{Findings, ImageResult, ResultShape, YearlyResult, findings, season_bands};
use super::search::{FoundImage, Overpass, Period, day_number};
use super::{PeriodPlan, PeriodStatistic, WINDOW_CELLS, file_name, value_kind_of, windows_of};
use crate::raster_op::cost::processors;
use crate::raster_op::summary::{RasterOpSummary, summary_of_values};

const MOST_WORKERS: usize = 4;

pub(super) fn memory_bytes(grid: &ExportGrid, shape: ResultShape) -> u64 {
    // the program, the blocks being decoded and the cache of the writer
    const BESIDE_THE_CELLS: usize = 192 << 20;
    let cells = grid.cols * grid.rows;
    let window_cells = cells.min(WINDOW_CELLS * WINDOW_CELLS);
    // an f32 of every image, an f64 of every year, and the f64 bands of the window with what they are made of
    let bytes_of_a_cell_at_work = shape.most_images * 4 + shape.periods * 8 + 64;
    let bytes =
        cells * shape.result.bands() * 8 + MOST_WORKERS * window_cells * bytes_of_a_cell_at_work;
    (bytes + BESIDE_THE_CELLS) as u64
}

// files_read counts a file that covers half of the grid as a half
pub(super) fn seconds(
    grid: &ExportGrid,
    shape: ResultShape,
    files_read: f64,
    are_in_another_crs: bool,
) -> f64 {
    // 4 threads of an ARM server took 150 to 220, and 700 to 720 with a change of crs
    let nanoseconds_per_cell_of_a_file = match are_in_another_crs {
        true => 1000.0,
        false => 300.0,
    };
    const NANOSECONDS_PER_CELL_WRITTEN: f64 = 260.0;
    let cells = (grid.cols * grid.rows) as f64;
    let threads = processors().min(MOST_WORKERS as f64);
    let computed = files_read * nanoseconds_per_cell_of_a_file + shape.nanoseconds_per_cell();
    let written = shape.result.bands() as f64 * NANOSECONDS_PER_CELL_WRITTEN;
    cells * (computed / threads + written) * 1e-9
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ImagesOfPeriod {
    pub period: Period,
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
    #[serde(flatten)]
    pub findings: Option<Findings>,
    pub credit: String,
}

struct Reduction<'a> {
    plan: &'a PeriodPlan,
    files: &'a Path,
    crs: &'a Crs,
    formula: &'a BandMath,
    composite: Composite,
    yearly: Option<YearlyResult>,
}

// the day of an image and its values, not a number where it is cloudy
struct ImageCells {
    day: i64,
    values: Vec<f32>,
}

struct CellCounts {
    is_used: Vec<bool>,
    fewest: u8,
    most: u8,
    cells_without_image: usize,
}

impl CellCounts {
    fn none(images: usize) -> CellCounts {
        CellCounts {
            is_used: vec![false; images],
            fewest: u8::MAX,
            most: 0,
            cells_without_image: 0,
        }
    }

    fn add_cell(&mut self, images: usize) {
        let images = images as u8;
        self.fewest = self.fewest.min(images);
        self.most = self.most.max(images);
        self.cells_without_image += usize::from(images == 0);
    }

    fn add(&mut self, other: &CellCounts) {
        for (is_used, other) in self.is_used.iter_mut().zip(&other.is_used) {
            *is_used |= other;
        }
        self.fewest = self.fewest.min(other.fewest);
        self.most = self.most.max(other.most);
        self.cells_without_image += other.cells_without_image;
    }
}

struct WindowBands {
    bands: Vec<Vec<f64>>,
    // of each period
    counts: Vec<CellCounts>,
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
        let read = |index: usize| -> geoplumb::Result<_> {
            let path = self.files.join(name_of_file(index));
            let file = File::open(&path)
                .map_err(|error| geoplumb::Error::Source(format!("{}: {error}", path.display())))?;
            let placed = PlacedImage::open(file, self.crs)?;
            let value_kind = value_kind_of(index, image.bands.len());
            if value_kind == ValueKind::Continuous && !placed.marks_absent_cells()? {
                return Err(geoplumb::Error::Source(
                    "the file of a band has no value for cells without one".into(),
                ));
            }
            placed.read(window, &self.plan.grid.bbox(), value_kind)
        };
        let in_image = |error: geoplumb::Error| format!("an image could not be read: {error}");
        let mut is_needed: Vec<bool> = cells.iter().map(|cell| cell.is_nan()).collect();
        if let Some(clear_cells) = &self.plan.collection.clear_cells {
            let codes = read(image.bands.len()).map_err(in_image)?;
            let codes = codes.to_raster().map_err(|error| error.to_string())?;
            for (is_needed, code) in is_needed.iter_mut().zip(codes.data()) {
                *is_needed &= clear_cells.is_clear(*code);
            }
        }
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

    // the newest first
    fn images(
        &self,
        period: usize,
        window: &ExportGrid,
        counts: &mut CellCounts,
    ) -> Result<Vec<ImageCells>, String> {
        let cells = window.cols * window.rows;
        let (_, found) = &self.plan.periods[period];
        let mut stack = Vec::with_capacity(found.used.len());
        for (index, Overpass { images, taken_ms }) in found.used.iter().enumerate() {
            let mut values = vec![f32::NAN; cells];
            for (image, found) in images.iter().enumerate() {
                let name = |file| file_name(period, index, image, file);
                self.add_image(&mut values, window, found, name)?;
            }
            if values.iter().any(|value| !value.is_nan()) {
                counts.is_used[index] = true;
                let day = day_number(*taken_ms);
                stack.push(ImageCells { day, values });
            }
        }
        Ok(stack)
    }

    fn statistic(
        &self,
        period: usize,
        window: &ExportGrid,
        counts: &mut CellCounts,
    ) -> Result<Vec<f64>, String> {
        let stack = self.images(period, window, counts)?;
        let mut of_cell = Vec::with_capacity(stack.len());
        Ok((0..window.cols * window.rows)
            .map(|cell| {
                of_cell.clear();
                of_cell.extend(values_of_cell(&stack, cell).map(|(_, value)| value));
                counts.add_cell(of_cell.len());
                reduce_values(&mut of_cell, self.composite)
            })
            .collect())
    }

    fn yearly(
        &self,
        result: &YearlyResult,
        window: &ExportGrid,
        counts: &mut [CellCounts],
    ) -> Result<Vec<Vec<f64>>, String> {
        let first_to_last = (0..counts.len()).rev();
        let years: Vec<f64> = first_to_last
            .clone()
            .map(|period| f64::from(self.plan.periods[period].0.first_year()))
            .collect();
        let of_years = first_to_last
            .map(|period| self.statistic(period, window, &mut counts[period]))
            .collect::<Result<Vec<_>, _>>()?;
        let cells = window.cols * window.rows;
        let mut bands = self.empty_bands(cells);
        let mut of_cell = Vec::with_capacity(years.len());
        let mut result_of_cell = Vec::with_capacity(bands.len());
        for cell in 0..cells {
            of_cell.clear();
            of_cell.extend(of_years.iter().map(|values| values[cell]));
            result.bands_of(&years, &of_cell, &mut result_of_cell);
            for (band, value) in bands.iter_mut().zip(&result_of_cell) {
                band.push(*value);
            }
        }
        Ok(bands)
    }

    fn filled(
        &self,
        day: &str,
        window: &ExportGrid,
        counts: &mut CellCounts,
    ) -> Result<Vec<Vec<f64>>, String> {
        let stack = self.images(0, window, counts)?;
        for cell in 0..window.cols * window.rows {
            counts.add_cell(values_of_cell(&stack, cell).count());
        }
        let day = day_number(Period::midnight(day)?);
        let (cols, rows) = (window.cols, window.rows);
        // the period is the longest gap
        let mut filled = GapFill::new(cols, rows, window.pixel_size, 1, f64::MAX);
        for image in stack {
            let values = image.values.into_iter().map(f64::from).collect();
            Raster::from_vec(cols, rows, values, window.pixel_size, f64::NAN)
                .and_then(|band| filled.add_date(&[band], (image.day - day) as f64))
                .map_err(|error| error.to_string())?;
        }
        let filled = filled.finish();
        Ok(filled
            .bands
            .iter()
            .chain([&filled.days_to_nearest_clear])
            .map(|band| band.data().to_vec())
            .collect())
    }

    fn season(
        &self,
        window: &ExportGrid,
        counts: &mut CellCounts,
    ) -> Result<Vec<Vec<f64>>, String> {
        let stack = self.images(0, window, counts)?;
        let first_year = self.plan.periods[0].0.first_year();
        let day_before_the_year =
            day_number(Period::midnight(&format!("{first_year:04}-01-01"))?) - 1;
        let cells = window.cols * window.rows;
        let mut bands = self.empty_bands(cells);
        for cell in 0..cells {
            let (mut days, mut values): (Vec<f64>, Vec<f64>) = values_of_cell(&stack, cell)
                .map(|(day, value)| ((day - day_before_the_year) as f64, value))
                .unzip();
            counts.add_cell(days.len());
            days.reverse();
            values.reverse();
            for (band, value) in bands.iter_mut().zip(season_bands(&days, &values)) {
                band.push(value);
            }
        }
        Ok(bands)
    }

    fn empty_bands(&self, cells: usize) -> Vec<Vec<f64>> {
        (0..self.plan.request.result.bands())
            .map(|_| Vec::with_capacity(cells))
            .collect()
    }

    fn no_counts(&self) -> Vec<CellCounts> {
        self.plan
            .periods
            .iter()
            .map(|(_, found)| CellCounts::none(found.used.len()))
            .collect()
    }

    fn window(&self, window: &ExportGrid) -> Result<WindowBands, String> {
        let mut counts = self.no_counts();
        let bands = match (&self.yearly, self.plan.request.result) {
            (Some(yearly), _) => self.yearly(yearly, window, &mut counts)?,
            (None, ImageResult::Filled) => {
                let day = self.plan.request.day.as_ref();
                self.filled(day.expect("filled has a day"), window, &mut counts[0])?
            }
            (None, ImageResult::Season) => self.season(window, &mut counts[0])?,
            (None, _) => {
                let mut values = self.statistic(0, window, &mut counts[0])?;
                if let Some(counts) = counts.get_mut(1) {
                    let earlier = self.statistic(1, window, counts)?;
                    for (value, earlier) in values.iter_mut().zip(earlier) {
                        *value -= earlier;
                    }
                }
                vec![values]
            }
        };
        Ok(WindowBands { bands, counts })
    }

    fn whole(&self) -> Result<WindowBands, String> {
        let grid = &self.plan.grid;
        let windows: Vec<_> = windows_of(grid).collect();
        let next = AtomicUsize::new(0);
        let whole = Mutex::new(Ok(WindowBands {
            bands: vec![vec![f64::NAN; grid.cols * grid.rows]; self.plan.request.result.bands()],
            counts: self.no_counts(),
        }));
        let work = || {
            while let Some((col, row, window)) = windows.get(next.fetch_add(1, Ordering::Relaxed)) {
                let computed = self.window(window);
                let mut whole = whole.lock().expect("no worker panics with the lock");
                let Ok(result) = whole.as_mut() else { return };
                let computed = match computed {
                    Ok(computed) => computed,
                    Err(reason) => {
                        *whole = Err(reason);
                        return;
                    }
                };
                for (band, values) in result.bands.iter_mut().zip(&computed.bands) {
                    for (line, values) in values.chunks(window.cols).enumerate() {
                        let to = (row + line) * grid.cols + col;
                        band[to..to + window.cols].copy_from_slice(values);
                    }
                }
                for (counts, of_window) in result.counts.iter_mut().zip(&computed.counts) {
                    counts.add(of_window);
                }
            }
        };
        std::thread::scope(|scope| {
            for _ in 0..(processors() as usize).min(MOST_WORKERS) {
                scope.spawn(work);
            }
        });
        whole.into_inner().expect("no worker panics with the lock")
    }

    fn images_of_period(&self, period: usize, counts: &CellCounts) -> ImagesOfPeriod {
        let (period, found) = &self.plan.periods[period];
        let mut days: Vec<String> = found
            .used
            .iter()
            .zip(&counts.is_used)
            .filter(|(_, is_used)| **is_used)
            .map(|(overpass, _)| format_rfc3339(overpass.taken_ms)[..10].to_string())
            .collect();
        days.reverse();
        ImagesOfPeriod {
            period: period.clone(),
            found: found.found,
            too_cloudy: found.too_cloudy,
            used: days.len(),
            days,
            fewest_per_cell: counts.fewest,
            most_per_cell: counts.most,
            square_metres_without_image: counts.cells_without_image as f64
                * self.plan.grid.pixel_size.powi(2),
        }
    }
}

fn values_of_cell(stack: &[ImageCells], cell: usize) -> impl Iterator<Item = (i64, f64)> {
    stack
        .iter()
        .map(move |image| (image.day, f64::from(image.values[cell])))
        .filter(|(_, value)| !value.is_nan())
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
    bands: Vec<Vec<f64>>,
    output: &Path,
) -> Result<(), String> {
    let bands = bands
        .into_iter()
        .map(|values| Raster::from_vec(grid.cols, grid.rows, values, grid.pixel_size, f64::NAN))
        .collect::<Result<Vec<_>, _>>()
        .and_then(BandedRaster::new)
        .map_err(|error| error.to_string())?;
    let cells = RasterSrc::new(
        bands,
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
    let result = plan.request.result;
    let reduction = Reduction {
        plan,
        files,
        crs: &crs,
        formula: &formula,
        composite: composite_of(plan),
        yearly: match result {
            ImageResult::Trend => Some(YearlyResult::Trend(TrendTest::new(plan.periods.len()))),
            ImageResult::Unusual => Some(YearlyResult::Unusual),
            _ => None,
        },
    };
    let WindowBands { bands, counts } = reduction.whole()?;
    // the first band of a trend is empty where no cell has a significant one
    if bands.iter().flatten().all(|value| value.is_nan()) {
        return Err(no_value_text(result, counts.len()).into());
    }
    let images = counts
        .iter()
        .enumerate()
        .map(|(period, counts)| reduction.images_of_period(period, counts))
        .collect();
    let change = areas_of_change(plan, &bands[0]);
    let findings = findings(&plan.request, &bands, plan.grid.pixel_size.powi(2));
    write_cells(plan.grid, &crs, bands, output).await?;
    let written = File::open(output).map_err(|error| format!("{}: {error}", output.display()))?;
    Ok(PeriodSummary {
        values: summary_of_values(written, result.bands() as u16, result.shown_bands())?,
        images,
        change,
        findings,
        credit: plan.collection.credit.clone(),
    })
}

fn no_value_text(result: ImageResult, periods: usize) -> &'static str {
    match result {
        ImageResult::Trend | ImageResult::Unusual => {
            "no cell of this area has a clear image in enough years: choose more days of the year or an earlier first year"
        }
        ImageResult::Filled => {
            "no cell of this area has a clear image both before and after the day: choose a longer period"
        }
        ImageResult::Season => {
            "no cell of this area has a season in this period: choose a period from before the green-up to after the fall, or an index of vegetation"
        }
        ImageResult::Period if periods == 1 => {
            "every image is cloudy over all of this area: choose a longer period"
        }
        ImageResult::Period => {
            "no cell of this area has a clear image in both periods: choose longer periods"
        }
    }
}
