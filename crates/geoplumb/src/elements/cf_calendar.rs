use super::stac::{days_from_civil, days_in_month};

const COMMON_YEAR_MONTH_DAYS: [i64; 12] = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
const ALL_LEAP_MONTH_DAYS: [i64; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
const THIRTY_DAY_MONTHS: [i64; 12] = [30; 12];
const DAY_MS: i64 = 86_400_000;

#[derive(Clone, Copy)]
pub(crate) struct CalendarDate {
    pub(crate) year: i64,
    pub(crate) month: i64,
    pub(crate) day: i64,
}

#[derive(Clone, Copy)]
pub(crate) struct ReferenceTime {
    pub(crate) date: CalendarDate,
    pub(crate) ms_of_day: i64,
}

#[derive(Clone, Copy)]
pub(crate) enum CfCalendar {
    Standard,
    ProlepticGregorian,
    Julian,
    EqualYears { month_days: [i64; 12] },
}

impl CfCalendar {
    pub(crate) fn from_attribute(
        calendar: Option<&str>,
    ) -> core::result::Result<CfCalendar, String> {
        let equal_years = |month_days| CfCalendar::EqualYears { month_days };
        let calendar = calendar.map(str::to_ascii_lowercase);
        Ok(match calendar.as_deref() {
            None | Some("standard" | "gregorian") => CfCalendar::Standard,
            Some("proleptic_gregorian") => CfCalendar::ProlepticGregorian,
            Some("julian") => CfCalendar::Julian,
            Some("noleap" | "365_day") => equal_years(COMMON_YEAR_MONTH_DAYS),
            Some("all_leap" | "366_day") => equal_years(ALL_LEAP_MONTH_DAYS),
            Some("360_day") => equal_years(THIRTY_DAY_MONTHS),
            Some(other) => {
                return Err(format!(
                    "time calendar {other} is not read, only standard, proleptic_gregorian, \
                     julian, noleap, all_leap and 360_day"
                ));
            }
        })
    }

    pub(crate) fn has_date(self, date: CalendarDate) -> bool {
        let CalendarDate { year, month, day } = date;
        if !(1..=12).contains(&month) {
            return false;
        }
        let month_length = match self {
            CfCalendar::Standard | CfCalendar::ProlepticGregorian => days_in_month(year, month),
            CfCalendar::Julian if year < 1 => return false,
            CfCalendar::Julian if month == 2 && year % 4 == 0 => 29,
            CfCalendar::Julian => COMMON_YEAR_MONTH_DAYS[month as usize - 1],
            CfCalendar::EqualYears { month_days } => month_days[month as usize - 1],
        };
        (1..=month_length).contains(&day)
    }

    pub(crate) fn gregorian_instant_ms(
        self,
        reference: ReferenceTime,
        elapsed_ms: i64,
    ) -> Option<i64> {
        let ReferenceTime { date, ms_of_day } = reference;
        let since_day_start = ms_of_day + elapsed_ms;
        let month_days = match self {
            CfCalendar::Standard | CfCalendar::ProlepticGregorian => {
                return Some(gregorian_days(date) * DAY_MS + since_day_start);
            }
            CfCalendar::Julian => return Some(julian_days(date) * DAY_MS + since_day_start),
            CfCalendar::EqualYears { month_days } => month_days,
        };
        let days = equal_years_days(&month_days, date) + since_day_start.div_euclid(DAY_MS);
        let date = equal_years_date(&month_days, days);
        CfCalendar::ProlepticGregorian
            .has_date(date)
            .then(|| gregorian_days(date) * DAY_MS + since_day_start.rem_euclid(DAY_MS))
    }
}

fn gregorian_days(date: CalendarDate) -> i64 {
    days_from_civil(date.year, date.month, date.day)
}

fn julian_days(date: CalendarDate) -> i64 {
    // julian 0001-01-01 is 719164 days before gregorian 1970-01-01
    const FIRST_DAY: i64 = -719_164;
    let CalendarDate { year, month, day } = date;
    let past_years = year - 1;
    let leap_day = i64::from(month > 2 && year % 4 == 0);
    FIRST_DAY
        + past_years * 365
        + past_years / 4
        + COMMON_YEAR_MONTH_DAYS[..month as usize - 1]
            .iter()
            .sum::<i64>()
        + leap_day
        + day
        - 1
}

fn equal_years_days(month_days: &[i64; 12], date: CalendarDate) -> i64 {
    date.year * month_days.iter().sum::<i64>()
        + month_days[..date.month as usize - 1].iter().sum::<i64>()
        + date.day
        - 1
}

fn equal_years_date(month_days: &[i64; 12], days: i64) -> CalendarDate {
    let year_days = month_days.iter().sum::<i64>();
    let mut day = days.rem_euclid(year_days) + 1;
    let mut month = 1;
    for length in month_days {
        if day <= *length {
            break;
        }
        day -= length;
        month += 1;
    }
    CalendarDate {
        year: days.div_euclid(year_days),
        month,
        day,
    }
}
