mod collections;
mod compute;
mod results;
mod search;

use std::time::Duration;

use geoplumb::caps::ValueKind;
use geoplumb::elements::{PlacedImage, projected_envelope, ranges_of_blocks};
use geoplumb::export::ExportGrid;
use geoplumb::{Bbox, Crs};
use results::ResultShape;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use terrano_core::CogReader;

use crate::raster_op::{RasterOpRefusal, check_region, grid_over, seconds_or_minutes, utm_crs};
use collections::measure_of;
pub use collections::{
    DownloadToken, ImageBand, ImageCollection, ImageCollections, ImageMeasure, image_measures,
};
pub use compute::{ImagesOfPeriod, PeriodSummary, write_result};
pub use results::{Findings, ImageResult};
pub use search::{FoundImage, ImageFile, Period, SearchPage};
use search::{FoundOverpasses, Overpass, overpasses, read_search_page, search_urls};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeriodStatistic {
    Median,
    Mean,
    Lowest,
    Highest,
    Latest,
    StandardDeviation,
    Percentile,
    Count,
}

impl PeriodStatistic {
    pub const ALL: [(PeriodStatistic, &'static str); 8] = [
        (PeriodStatistic::Median, "Median"),
        (PeriodStatistic::Mean, "Mean"),
        (PeriodStatistic::Lowest, "Lowest"),
        (PeriodStatistic::Highest, "Highest"),
        (PeriodStatistic::Latest, "Latest clear image"),
        (PeriodStatistic::StandardDeviation, "Standard deviation"),
        (PeriodStatistic::Percentile, "Percentile"),
        (PeriodStatistic::Count, "Number of clear images"),
    ];
}

fn most_cloud_percent() -> f64 {
    60.0
}

fn median() -> PeriodStatistic {
    PeriodStatistic::Median
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImagePeriodRequest {
    pub collection: String,
    pub measure: String,
    #[serde(default = "median")]
    pub statistic: PeriodStatistic,
    pub percent: Option<f64>,
    #[serde(default)]
    pub result: ImageResult,
    pub period: Period,
    // the result is then the statistic of period minus the one of compare_with
    pub compare_with: Option<Period>,
    // trend and unusual: the same days of each year from this one on
    pub first_year: Option<i32>,
    // filled: the day to fill from the others of the period
    pub day: Option<String>,
    // the least fall and rise that count into the areas of a comparison
    pub least_change: Option<f64>,
    // west, south, east and north in degrees
    pub region: [f64; 4],
    pub cell_size: Option<f64>,
    #[serde(default = "most_cloud_percent")]
    pub most_cloud_percent: f64,
}

// a request whose values are all in range
#[derive(Debug, Clone)]
pub struct ImageSearch {
    request: ImagePeriodRequest,
    collection: ImageCollection,
    measure: ImageMeasure,
}

impl ImageSearch {
    pub fn new(
        request: ImagePeriodRequest,
        collections: &ImageCollections,
    ) -> Result<ImageSearch, String> {
        let collection = collections.with_id(&request.collection)?.clone();
        let measure = measure_of(&request.measure)?.clone();
        if !collection.has_bands_of(&measure) {
            return Err(format!(
                "the images of {} have no band for {}",
                collection.id, measure.kind
            ));
        }
        check_region(request.region)?;
        utm_crs(&region_box(request.region))?;
        let (start, _) = request.period.milliseconds()?;
        if let Some(earlier) = &request.compare_with {
            let (earlier_start, _) = earlier.milliseconds()?;
            if earlier_start >= start {
                return Err(
                    "compare_with has to start before period: the result is period minus compare_with"
                        .into(),
                );
            }
        }
        if (request.statistic == PeriodStatistic::Percentile) != request.percent.is_some() {
            return Err("percent goes with the statistic percentile, and only with it".into());
        }
        for (name, value) in [
            ("percent", request.percent),
            ("most_cloud_percent", Some(request.most_cloud_percent)),
        ] {
            if value.is_some_and(|value| !(0.0..=100.0).contains(&value)) {
                return Err(format!("{name} goes from 0 to 100"));
            }
        }
        if request.least_change.is_some() && request.compare_with.is_none() {
            return Err("least_change needs compare_with, a period to compare with".into());
        }
        if request
            .least_change
            .is_some_and(|change| !(change.is_finite() && change > 0.0))
        {
            return Err("least_change has to be above 0".into());
        }
        results::check(&request, &measure)?;
        let finest = collection.cell_size_metres;
        if request
            .cell_size
            .is_some_and(|cell_size| !(cell_size.is_finite() && cell_size >= finest))
        {
            return Err(format!(
                "cell_size is in metres, and the finest one of these images is {finest}"
            ));
        }
        Ok(ImageSearch {
            request,
            collection,
            measure,
        })
    }

    pub fn collection(&self) -> &ImageCollection {
        &self.collection
    }

    pub fn title(&self) -> String {
        let days = |Period([first, last]): &Period| format!("{first} to {last}");
        let period = days(&self.request.period);
        let title = &self.measure.title;
        let ImagePeriodRequest {
            compare_with,
            first_year,
            day,
            ..
        } = &self.request;
        match (self.request.result, compare_with, first_year, day) {
            (ImageResult::Period, Some(earlier), _, _) => {
                format!("{title}, {period} minus {}", days(earlier))
            }
            (ImageResult::Trend, _, Some(year), _) => {
                format!("Trend of {title} since {year}, {period} of each year")
            }
            (ImageResult::Unusual, _, Some(year), _) => {
                format!("{title}, {period} against the years since {year}")
            }
            (ImageResult::Filled, _, _, Some(day)) => format!("{title}, {day}, gaps filled"),
            (ImageResult::Season, ..) => format!("Season of {title}, {period}"),
            _ => format!("{title}, {period}"),
        }
    }

    pub fn periods(&self) -> Vec<Period> {
        let ImagePeriodRequest {
            period,
            compare_with,
            first_year,
            ..
        } = &self.request;
        let earlier_years = first_year.map_or(0, |first| period.first_year() - first);
        [period]
            .into_iter()
            .chain(compare_with)
            .cloned()
            .chain((1..=earlier_years).map(|years| period.years_earlier(years)))
            .collect()
    }

    // the first page of each search
    pub fn urls(&self) -> Vec<String> {
        search_urls(&self.collection, self.request.region, &self.periods())
    }

    pub fn read_page(&self, answer: &Value) -> Result<SearchPage, String> {
        read_search_page(&self.collection, &self.measure, answer)
    }

    pub fn found(self, mut images: Vec<FoundImage>) -> Result<FoundPeriods, String> {
        const MOST_IMAGES_OF_A_RUN: usize = 600;
        let most_images = self.request.result.most_images_of_a_period();
        let most_cloud = self.request.most_cloud_percent;
        // a search also gives images that only touch the region
        images.retain(|image| image.share_of(self.request.region) > 0.0);
        // two periods can have days in common, and each has a search
        images.sort_by(|a, b| a.id.cmp(&b.id));
        images.dedup_by(|a, b| a.id == b.id);
        let mut periods = Vec::new();
        for (index, period) in self.periods().into_iter().enumerate() {
            let (start, end) = period.milliseconds()?;
            let of_period = images
                .iter()
                .filter(|image| (start..end).contains(&image.taken_ms))
                .cloned()
                .collect();
            let Period([first, last]) = &period;
            let found = overpasses(of_period, most_cloud);
            let can_be_empty = self.request.result == ImageResult::Trend
                || self.request.result == ImageResult::Unusual && index > 0;
            if found.used.is_empty() && !can_be_empty {
                return Err(match found.found {
                    0 => format!("there is no image of this place from {first} to {last}"),
                    1 => format!(
                        "the only image from {first} to {last} is more than {most_cloud} % cloud: choose a longer period or allow more cloud"
                    ),
                    count => format!(
                        "all {count} images from {first} to {last} are more than {most_cloud} % cloud: choose a longer period or allow more cloud"
                    ),
                });
            }
            if found.used.len() > most_images {
                return Err(format!(
                    "there are {} images from {first} to {last} with at most {most_cloud} % cloud, and one period takes {most_images}: choose a shorter period or allow less cloud",
                    found.used.len()
                ));
            }
            periods.push((period, found));
        }
        results::check_years_with_images(self.request.result, &periods)?;
        let all_images: usize = periods.iter().map(|(_, found)| found.used.len()).sum();
        if all_images > MOST_IMAGES_OF_A_RUN {
            return Err(format!(
                "there are {all_images} images in {} years, and one run takes {MOST_IMAGES_OF_A_RUN}: choose fewer days of the year or a later first year",
                periods.len()
            ));
        }
        Ok(FoundPeriods {
            search: self,
            periods,
        })
    }
}

fn region_box([west, south, east, north]: [f64; 4]) -> Bbox {
    Bbox::new(west, south, east, north)
}

pub struct FoundPeriods {
    search: ImageSearch,
    periods: Vec<(Period, FoundOverpasses)>,
}

#[derive(Debug, Clone, Copy)]
pub struct ImagePeriodLimits {
    pub memory_bytes: u64,
    pub download_bytes: u64,
    pub time: Duration,
}

const WINDOW_CELLS: usize = 512;
const MOST_CELLS: usize = 4096 * 4096;
const FEWEST_CELLS: usize = 3;

fn windows_of(grid: &ExportGrid) -> impl Iterator<Item = (usize, usize, ExportGrid)> {
    let grid = *grid;
    let first_cells = |count: usize| (0..count).step_by(WINDOW_CELLS);
    first_cells(grid.rows).flat_map(move |row| {
        first_cells(grid.cols).map(move |col| {
            let window = ExportGrid {
                origin_x: grid.origin_x + col as f64 * grid.pixel_size,
                origin_y: grid.origin_y - row as f64 * grid.pixel_size,
                pixel_size: grid.pixel_size,
                cols: WINDOW_CELLS.min(grid.cols - col),
                rows: WINDOW_CELLS.min(grid.rows - row),
            };
            (col, row, window)
        })
    })
}

fn mebibytes(bytes: f64) -> u64 {
    (bytes / f64::from(1 << 20)).ceil() as u64
}

impl FoundPeriods {
    // the image that covers most of the area, whose files stand for those of all
    pub fn sample(&self) -> &FoundImage {
        let region = self.search.request.region;
        self.images()
            .max_by(|a, b| a.share_of(region).total_cmp(&b.share_of(region)))
            .expect("every period has an image")
    }

    fn images(&self) -> impl Iterator<Item = &FoundImage> {
        self.periods
            .iter()
            .flat_map(|(_, found)| &found.used)
            .flat_map(|overpass| &overpass.images)
    }

    // starts_of_files are of the sample's files, in their order
    pub fn planned(
        self,
        starts_of_files: &[Vec<u8>],
        limits: ImagePeriodLimits,
    ) -> Result<PeriodPlan, RasterOpRefusal> {
        let region = self.search.request.region;
        let crs = utm_crs(&region_box(region))?;
        let area = projected_envelope(&Crs::wgs84(), &crs, &region_box(region))
            .map_err(|error| error.to_string())?;
        let corner_on_the_grid = starts_of_files
            .iter()
            .map(|start| PlacedImage::open(start.as_slice(), &crs)?.corner_on_the_grid_crs())
            .collect::<geoplumb::Result<Vec<_>>>()
            .map_err(|error| error.to_string())?
            .into_iter()
            .flatten()
            .next();
        let corner = corner_on_the_grid.unwrap_or((0.0, 0.0));
        let grid_at = |cell_size: f64| {
            let snapped = |value: f64, origin: f64| {
                origin + ((value - origin) / cell_size + 1e-6).floor() * cell_size
            };
            let from_the_corner = Bbox {
                min_x: snapped(area.min_x, corner.0),
                max_y: -snapped(-area.max_y, -corner.1),
                ..area
            };
            grid_over(&from_the_corner, cell_size)
        };

        let band_count = self.search.measure.bands.len();
        let sample_share = self.sample().share_of(region);
        let all_shares: f64 = self.images().map(|image| image.share_of(region)).sum();
        let download_bytes = |grid: &ExportGrid| -> Result<f64, String> {
            let mut bytes = 0;
            for (index, start) in starts_of_files.iter().enumerate() {
                let blocks = blocks_of_file(start, &crs, grid, value_kind_of(index, band_count))?;
                bytes += start.len() as u64;
                bytes += blocks.iter().map(|(_, length)| length).sum::<u64>();
            }
            Ok(bytes as f64 * all_shares / sample_share)
        };
        let most_images = self
            .periods
            .iter()
            .map(|(_, found)| found.used.len())
            .max()
            .expect("there is a period");
        let shape = ResultShape {
            result: self.search.request.result,
            periods: self.periods.len(),
            most_images,
        };
        let memory_bytes = |grid: &ExportGrid| compute::memory_bytes(grid, shape);
        let seconds = |grid: &ExportGrid| {
            let files_read = all_shares * starts_of_files.len() as f64;
            compute::seconds(grid, shape, files_read, corner_on_the_grid.is_none())
        };
        // the blocks of a very large area are not listed, so its size is checked first
        let problem = |grid: &ExportGrid| -> Result<Option<String>, String> {
            if grid.cols * grid.rows > MOST_CELLS || memory_bytes(grid) > limits.memory_bytes {
                return Ok(Some(format!(
                    "{} x {} cells are too many, one run takes {MOST_CELLS} cells and {} MiB of memory.",
                    grid.cols,
                    grid.rows,
                    limits.memory_bytes >> 20
                )));
            }
            if seconds(grid) > limits.time.as_secs_f64() {
                return Ok(Some(format!(
                    "Computing it takes about {}, and {} is the most.",
                    seconds_or_minutes(seconds(grid)),
                    seconds_or_minutes(limits.time.as_secs_f64())
                )));
            }
            let download = download_bytes(grid)?;
            Ok((download > limits.download_bytes as f64).then(|| {
                format!(
                    "About {} MiB of images would have to be downloaded, and one run takes {} MiB.",
                    mebibytes(download),
                    mebibytes(limits.download_bytes as f64)
                )
            }))
        };

        let cell_size = self
            .search
            .request
            .cell_size
            .unwrap_or(self.search.collection.cell_size_metres);
        let grid = grid_at(cell_size);
        if grid.cols.min(grid.rows) < FEWEST_CELLS {
            return Err(RasterOpRefusal::Invalid(format!(
                "the area has {} x {} cells, and the least is {FEWEST_CELLS} a side: choose a larger one",
                grid.cols, grid.rows
            )));
        }
        if let Some(reason) = problem(&grid)? {
            // each step takes the images at the next smaller stored size
            const MOST_STEPS: usize = 12;
            let mut finest = None;
            for step in 1..=MOST_STEPS {
                let coarser = cell_size * f64::from(1 << step);
                let grid = grid_at(coarser);
                if grid.cols.min(grid.rows) < FEWEST_CELLS {
                    break;
                }
                if problem(&grid)?.is_none() {
                    finest = Some(coarser);
                    break;
                }
            }
            let advice = match finest {
                Some(finest) => format!(
                    "A cell size of {finest} m fits. A smaller region or a shorter period can fit too."
                ),
                None => "Choose a smaller region or a shorter period.".to_string(),
            };
            return Err(RasterOpRefusal::TooLarge {
                reason: format!("{reason} {advice}"),
                finest_cell_size_metres: finest,
            });
        }
        let memory_bytes = memory_bytes(&grid);
        let ImageSearch {
            request,
            collection,
            measure,
        } = self.search;
        Ok(PeriodPlan {
            epsg: crs.epsg().expect("the UTM zones have a code"),
            grid,
            download_bytes: download_bytes(&grid)? as u64,
            memory_bytes,
            periods: self.periods,
            request,
            collection,
            measure,
        })
    }
}

pub fn has_whole_header(start_of_file: &[u8]) -> bool {
    CogReader::open(start_of_file).is_ok()
}

// the file with the clouds comes after the bands
fn value_kind_of(file_of_the_image: usize, bands_of_the_image: usize) -> ValueKind {
    match file_of_the_image < bands_of_the_image {
        true => ValueKind::Continuous,
        false => ValueKind::Categorical,
    }
}

fn blocks_of_file(
    start_of_file: &[u8],
    crs: &Crs,
    grid: &ExportGrid,
    value_kind: ValueKind,
) -> Result<Vec<(u64, u64)>, String> {
    let windows = windows_of(grid).map(|(_, _, window)| window);
    ranges_of_blocks(start_of_file, crs, windows, &grid.bbox(), value_kind)
        .map_err(|error| error.to_string())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PeriodPlan {
    request: ImagePeriodRequest,
    pub collection: ImageCollection,
    measure: ImageMeasure,
    periods: Vec<(Period, FoundOverpasses)>,
    pub epsg: u32,
    pub grid: ExportGrid,
    pub download_bytes: u64,
    pub memory_bytes: u64,
}

// a file of an image that has to be on the disk before the plan is computed
#[derive(Debug, Clone)]
pub struct PlannedFile {
    pub name: String,
    pub url: String,
    value_kind: ValueKind,
}

fn file_name(period: usize, overpass: usize, image: usize, file: usize) -> String {
    format!("{period}-{overpass}-{image}-{file}.tif")
}

impl PeriodPlan {
    pub fn files(&self) -> Vec<PlannedFile> {
        let mut files = Vec::new();
        for (period, (_, found)) in self.periods.iter().enumerate() {
            for (overpass, Overpass { images, .. }) in found.used.iter().enumerate() {
                for (image, found) in images.iter().enumerate() {
                    for (file, ImageFile { url, .. }) in found.files().enumerate() {
                        files.push(PlannedFile {
                            name: file_name(period, overpass, image, file),
                            url: url.clone(),
                            value_kind: value_kind_of(file, found.bands.len()),
                        });
                    }
                }
            }
        }
        files
    }

    pub fn crs(&self) -> Result<Crs, String> {
        Crs::from_epsg(self.epsg).map_err(|error| error.to_string())
    }

    // the offsets and lengths of the parts of the file that the plan reads
    pub fn blocks(
        &self,
        file: &PlannedFile,
        start_of_file: &[u8],
    ) -> Result<Vec<(u64, u64)>, String> {
        blocks_of_file(start_of_file, &self.crs()?, &self.grid, file.value_kind)
    }
}
