use std::borrow::Cow;

use terrano_core::{FEWEST_VALUES_OF_A_TREND, Raster, TrendTest};

use crate::bands::RasterBands;
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::stac::{days_from_civil, parse_rfc3339};
use crate::error::{Error, Result};
use crate::window::WindowReq;

pub const TREND_BANDS: usize = 3;
pub const TREND_BAND_NAMES: [&str; TREND_BANDS] = [
    "Change per year, significant only",
    "Change per year",
    "Chance without a trend",
];
// a trend is significant when values in random order have one as strong in at most this share
pub const SIGNIFICANT_CHANCE: f64 = 0.05;

// not a number where there are too few values
pub fn trend_bands(test: &TrendTest, years: &[f64], values: &[f64]) -> [f64; TREND_BANDS] {
    let Some(trend) = test.trend_of(years, values) else {
        return [f64::NAN; TREND_BANDS];
    };
    let is_significant = trend.chance <= SIGNIFICANT_CHANCE;
    let change = trend.change_per_time;
    [
        if is_significant { change } else { f64::NAN },
        change,
        trend.chance,
    ]
}

fn year_of(date: &str) -> Result<f64> {
    let refuse = || {
        Error::Trend(format!(
            "{date:?} is neither a year such as 2024 nor a day such as 2024-06-30"
        ))
    };
    let is_year = date.len() == 4 && date.bytes().all(|byte| byte.is_ascii_digit());
    let first_day = if is_year { "-01-01" } else { "" };
    const DAY_MS: i64 = 86_400_000;
    let midnight = format!("{date}{first_day}T00:00:00Z");
    let day = parse_rfc3339(&midnight).map_err(|_| refuse())? / DAY_MS;
    let year: i64 = date
        .get(..4)
        .and_then(|year| year.parse().ok())
        .ok_or_else(refuse)?;
    let new_year = days_from_civil(year, 1, 1);
    let days_in_year = days_from_civil(year + 1, 1, 1) - new_year;
    Ok(year as f64 + (day - new_year) as f64 / days_in_year as f64)
}

#[derive(Debug)]
pub struct BandTrend {
    // by time, with the band of each
    years: Vec<(f64, usize)>,
    test: TrendTest,
}

impl BandTrend {
    // one date for each band, separated by commas
    pub fn new(dates: &str) -> Result<BandTrend> {
        let mut years = dates
            .split(',')
            .map(|date| year_of(date.trim()))
            .collect::<Result<Vec<f64>>>()?
            .into_iter()
            .enumerate()
            .map(|(band, year)| (year, band))
            .collect::<Vec<_>>();
        if years.len() < FEWEST_VALUES_OF_A_TREND {
            return Err(Error::Trend(format!(
                "at least {FEWEST_VALUES_OF_A_TREND} dates are needed, and there are {}",
                years.len()
            )));
        }
        years.sort_by(|a, b| a.0.total_cmp(&b.0));
        if years.windows(2).any(|two| two[0].0 == two[1].0) {
            return Err(Error::Trend("two bands have the same date".into()));
        }
        Ok(BandTrend {
            test: TrendTest::new(years.len()),
            years,
        })
    }

    pub fn dates(&self) -> usize {
        self.years.len()
    }
}

impl Transform for BandTrend {
    fn identity(&self) -> String {
        format!("BandTrend years={:?}", self.years)
    }

    fn constraint(&self) -> Constraint {
        let bands = u16::try_from(self.years.len()).unwrap_or(u16::MAX);
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Raster(RasterPattern {
                bands: SetField::one(bands),
                ..RasterPattern::default()
            })),
            passthrough: FieldMask {
                dtypes: false,
                bands: false,
                crs: true,
                resolution: true,
                chunk_px: true,
                value_kinds: false,
                masked: false,
            },
            output: CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                bands: SetField::one(TREND_BANDS as u16),
                value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                ..RasterPattern::default()
            }),
        }
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let planes: Vec<(f64, Cow<'_, Raster>)> = self
            .years
            .iter()
            .map(|&(year, band)| {
                let plane = input.bands.band(band).expect("negotiated bands");
                Ok((year, plane.to_raster()?))
            })
            .collect::<core::result::Result<_, terrano_core::Error>>()?;
        let (cols, rows) = (input.width(), input.height());
        let mut bands: Vec<Vec<f64>> = (0..TREND_BANDS)
            .map(|_| Vec::with_capacity(cols * rows))
            .collect();
        let (mut years, mut values) = (Vec::new(), Vec::new());
        for cell in 0..cols * rows {
            years.clear();
            values.clear();
            for (year, plane) in &planes {
                let value = plane.data()[cell];
                if value.is_finite() && !plane.is_nodata(value) {
                    years.push(*year);
                    values.push(value);
                }
            }
            for (band, value) in bands
                .iter_mut()
                .zip(trend_bands(&self.test, &years, &values))
            {
                band.push(value);
            }
        }
        let bands = bands
            .into_iter()
            .map(|band| Raster::from_vec(cols, rows, band, input.resolution, f64::NAN))
            .collect::<core::result::Result<Vec<_>, _>>()?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(bands).expect("three bands of one size"),
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_date_is_a_year_or_the_part_of_it_that_has_passed() {
        assert_eq!(year_of("2024").unwrap(), 2024.0);
        assert_eq!(year_of("2024-07-01").unwrap(), 2024.0 + 182.0 / 366.0);
        assert_eq!(year_of("1965-01-01").unwrap(), 1965.0);
        for wrong in [
            "",
            "24",
            "2024-13-01",
            "2024-06-31",
            "June 2024",
            "20240630",
        ] {
            assert!(year_of(wrong).is_err(), "{wrong}");
        }
    }

    #[test]
    fn dates_that_give_no_trend_are_refused() {
        for (dates, reason) in [
            ("2020, 2021, 2022, 2023", "at least 5 dates"),
            ("2020, 2021, 2022, 2023, 2020-01-01", "the same date"),
            ("2020, 2021, 2022, 2023,", "is neither a year"),
        ] {
            let refused = BandTrend::new(dates).unwrap_err().to_string();
            assert!(refused.contains(reason), "{refused}");
        }
    }
}
