use geoplumb::elements::{TREND_BANDS, trend_bands};
use serde::{Deserialize, Serialize};
use terrano_core::{
    FEWEST_VALUES_BEFORE, FEWEST_VALUES_OF_A_TREND, SeasonLimits, TrendTest, departure_of,
    season_of,
};

use super::collections::ImageMeasure;
use super::search::{FoundOverpasses, Period};
use super::{ImagePeriodRequest, PeriodStatistic};
use crate::raster_op::cost::{TREND_NANOSECONDS_PER_CELL, TREND_NANOSECONDS_PER_PAIR};
use crate::raster_op::{FirstBandDrawnAs, ShownBands};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageResult {
    #[default]
    Period,
    Trend,
    Unusual,
    Filled,
    Season,
}

const DAY_MS: i64 = 86_400_000;
const FEWEST_DAYS_OF_A_SEASON: i64 = 90;
const MOST_DAYS_OF_A_SEASON: i64 = 400;
const MOST_YEARS: i32 = 60;

impl ImageResult {
    pub(super) fn most_images_of_a_period(self) -> usize {
        match self {
            ImageResult::Season => 120,
            _ => 60,
        }
    }

    pub(super) fn bands(self) -> usize {
        match self {
            ImageResult::Period => 1,
            ImageResult::Trend => TREND_BANDS,
            ImageResult::Unusual | ImageResult::Filled => 2,
            ImageResult::Season => 3,
        }
    }

    fn fewest_years(self) -> Option<usize> {
        match self {
            ImageResult::Trend => Some(FEWEST_VALUES_OF_A_TREND),
            ImageResult::Unusual => Some(FEWEST_VALUES_BEFORE + 1),
            _ => None,
        }
    }

    pub(super) fn shown_bands(self) -> Option<ShownBands> {
        let shown = |band_names: &[&'static str], first_band_drawn_as| {
            Some(ShownBands {
                band_names: band_names.to_vec(),
                first_band_drawn_as,
            })
        };
        match self {
            ImageResult::Period => None,
            ImageResult::Trend => Some(ShownBands::of_a_trend()),
            ImageResult::Unusual => shown(
                &[
                    "Standard deviations from the mean",
                    "Difference from the mean",
                ],
                FirstBandDrawnAs::FallAndRise,
            ),
            ImageResult::Filled => shown(
                &["Value on the day", "Days to the nearest clear image"],
                FirstBandDrawnAs::Values,
            ),
            ImageResult::Season => shown(
                &[
                    "Start, day of the year",
                    "Peak, day of the year",
                    "End, day of the year",
                ],
                FirstBandDrawnAs::Values,
            ),
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub(super) struct ResultShape {
    pub(super) result: ImageResult,
    pub(super) periods: usize,
    pub(super) most_images: usize,
}

impl ResultShape {
    pub(super) fn nanoseconds_per_cell(self) -> f64 {
        match self.result {
            ImageResult::Trend => {
                let pairs = (self.periods as f64).powi(2) / 2.0;
                TREND_NANOSECONDS_PER_CELL + pairs * TREND_NANOSECONDS_PER_PAIR
            }
            ImageResult::Season => 400.0 + 20.0 * self.most_images as f64,
            _ => 0.0,
        }
    }
}

pub(super) fn check(request: &ImagePeriodRequest, measure: &ImageMeasure) -> Result<(), String> {
    let ImagePeriodRequest {
        result,
        period,
        compare_with,
        first_year,
        day,
        statistic,
        ..
    } = request;
    let (start, end) = period.milliseconds()?;
    let days = (end - start) / DAY_MS;
    if compare_with.is_some() && *result != ImageResult::Period {
        return Err("compare_with goes with the result period only".into());
    }
    if result.fewest_years().is_some() != first_year.is_some() {
        return Err(
            "first_year goes with the results trend and unusual, and only with them".into(),
        );
    }
    if (*result == ImageResult::Filled) != day.is_some() {
        return Err("day goes with the result filled, and only with it".into());
    }
    if matches!(result, ImageResult::Filled | ImageResult::Season)
        && *statistic != PeriodStatistic::Median
    {
        return Err("the results filled and season take no statistic".into());
    }
    if let (Some(first_year), Some(fewest)) = (first_year, result.fewest_years()) {
        if days > 366 {
            return Err("a year is compared with the same days of other years, so period has at most a year".into());
        }
        let last_year = period.first_year();
        let years = last_year.saturating_sub(*first_year).saturating_add(1);
        if years < fewest as i32 || years > MOST_YEARS {
            return Err(format!(
                "from {first_year} to {last_year} are {} years, and this result takes {fewest} to {MOST_YEARS}",
                years.max(0)
            ));
        }
    }
    if let Some(day) = day
        && !(start..end).contains(&Period::midnight(day)?)
    {
        return Err(format!(
            "day {day} has to be in period, whose other images fill the gaps"
        ));
    }
    if *result == ImageResult::Season {
        if measure.value_range.is_none() {
            return Err("a season needs an index, such as ndvi".into());
        }
        if !(FEWEST_DAYS_OF_A_SEASON..=MOST_DAYS_OF_A_SEASON).contains(&days) {
            return Err(format!(
                "a season is looked for in {FEWEST_DAYS_OF_A_SEASON} to {MOST_DAYS_OF_A_SEASON} days, and period has {days}"
            ));
        }
    }
    Ok(())
}

pub(super) fn check_years_with_images(
    result: ImageResult,
    periods: &[(Period, FoundOverpasses)],
) -> Result<(), String> {
    let Some(fewest) = result.fewest_years() else {
        return Ok(());
    };
    let with_images = periods
        .iter()
        .filter(|(_, found)| !found.used.is_empty())
        .count();
    match with_images >= fewest {
        true => Ok(()),
        false => Err(format!(
            "{with_images} of {} years have an image of this place in these days, and this result needs {fewest}: choose an earlier first year, more days or allow more cloud",
            periods.len()
        )),
    }
}

pub(super) enum YearlyResult {
    Trend(TrendTest),
    Unusual,
}

impl YearlyResult {
    // the values of a cell from the first year to the last, not a number in a year without one
    pub(super) fn bands_of(&self, years: &[f64], values: &[f64], bands: &mut Vec<f64>) {
        bands.clear();
        let is_known = |value: &f64| !value.is_nan();
        match self {
            YearlyResult::Trend(test) => {
                let (years, values): (Vec<f64>, Vec<f64>) = years
                    .iter()
                    .zip(values)
                    .filter(|(_, value)| is_known(value))
                    .unzip();
                bands.extend(trend_bands(test, &years, &values));
            }
            YearlyResult::Unusual => {
                let (last, before) = values.split_last().expect("there is a year");
                let before: Vec<f64> = before.iter().copied().filter(is_known).collect();
                let departure = Some(last)
                    .filter(|last| is_known(last))
                    .and_then(|last| departure_of(*last, &before));
                bands.extend(departure.map_or([f64::NAN; 2], |departure| {
                    [departure.in_standard_deviations, departure.from_the_mean]
                }));
            }
        }
    }
}

const SEASON_LIMITS: SeasonLimits = SeasonLimits {
    least_rise: 0.1,
    longest_gap: 45.0,
};

pub(super) fn season_bands(days: &[f64], values: &[f64]) -> [f64; 3] {
    let Some(season) = season_of(days, values, SEASON_LIMITS) else {
        return [f64::NAN; 3];
    };
    let or_none = |day: Option<f64>| day.unwrap_or(f64::NAN);
    [or_none(season.start), season.peak, or_none(season.end)]
}

const UNUSUAL_DEVIATIONS: f64 = 2.0;

// what the summary has beside the lowest, mean and highest value of each band
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Findings {
    Trend {
        first_year: i32,
        last_year: i32,
        fell_square_metres: f64,
        rose_square_metres: f64,
        not_significant_square_metres: f64,
        too_few_years_square_metres: f64,
    },
    Unusual {
        first_year: i32,
        deviations: f64,
        below_square_metres: f64,
        above_square_metres: f64,
    },
    Filled {
        day: String,
        filled_square_metres: f64,
        empty_square_metres: f64,
    },
    Season {
        without_season_square_metres: f64,
    },
}

pub(super) fn findings(
    request: &ImagePeriodRequest,
    bands: &[Vec<f64>],
    cell_square_metres: f64,
) -> Option<Findings> {
    let square_metres = |band: usize, is_counted: &dyn Fn(f64) -> bool| {
        bands[band]
            .iter()
            .filter(|value| is_counted(**value))
            .count() as f64
            * cell_square_metres
    };
    let first_year = request.first_year;
    match request.result {
        ImageResult::Period => None,
        ImageResult::Trend => {
            let (fell, rose) = (
                square_metres(0, &|change| change < 0.0),
                square_metres(0, &|change| change > 0.0),
            );
            Some(Findings::Trend {
                first_year: first_year?,
                last_year: request.period.first_year(),
                fell_square_metres: fell,
                rose_square_metres: rose,
                not_significant_square_metres: square_metres(1, &|change| !change.is_nan())
                    - fell
                    - rose,
                too_few_years_square_metres: square_metres(1, &f64::is_nan),
            })
        }
        ImageResult::Unusual => Some(Findings::Unusual {
            first_year: first_year?,
            deviations: UNUSUAL_DEVIATIONS,
            below_square_metres: square_metres(0, &|value| value <= -UNUSUAL_DEVIATIONS),
            above_square_metres: square_metres(0, &|value| value >= UNUSUAL_DEVIATIONS),
        }),
        ImageResult::Filled => Some(Findings::Filled {
            day: request.day.clone()?,
            filled_square_metres: square_metres(1, &|days| days > 0.0),
            empty_square_metres: square_metres(1, &f64::is_nan),
        }),
        ImageResult::Season => Some(Findings::Season {
            without_season_square_metres: square_metres(1, &f64::is_nan),
        }),
    }
}
