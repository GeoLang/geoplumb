use std::fs::File;

use geoplumb::elements::PathEnd;
use geoplumb::export::ExportGrid;
use geoplumb::{Crs, VectorFeature};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use terrano_core::SlopeState;

use super::summary::{RasterOpSummary, ShownBands, for_each_value, square_metres_of_a_cell_by_row};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReportValue {
    pub name: String,
    pub value: f64,
    pub unit: &'static str,
}

impl ReportValue {
    pub(super) fn new(name: impl Into<String>, value: f64, unit: &'static str) -> ReportValue {
        ReportValue {
            name: name.into(),
            value,
            unit,
        }
    }
}

const SQUARE_METRES_PER_ACRE: f64 = 4046.8564224;
const SQUARE_METRES_PER_SQUARE_MILE: f64 = 640.0 * SQUARE_METRES_PER_ACRE;

pub(super) fn report_of_basin(features: &[VectorFeature]) -> RasterOpSummary {
    let basin = &features.first().expect("a basin has its outlet").properties;
    let number = |property: &str| basin.get(property).and_then(Value::as_f64);
    let square_metres = number("square_metres").expect("every basin has an area");

    let mut values = Vec::new();
    let mut add = |property: &str, name: &str, factor: f64, unit: &'static str| {
        if let Some(value) = number(property) {
            values.push(ReportValue::new(name, value * factor, unit));
        }
    };
    add("square_metres", "Area", 1.0, "m²");
    add("mean_slope", "Mean slope", 100.0, "%");
    add("flow_path_metres", "Longest flow path", 1.0, "m");
    add(
        "flow_path_slope",
        "Slope of the longest flow path",
        100.0,
        "%",
    );
    add(
        "kirpich_minutes",
        "Time of concentration, Kirpich 1940",
        1.0,
        "min",
    );
    add(
        "watershed_lag_minutes",
        "Time of concentration, NRCS lag method",
        1.0,
        "min",
    );
    add("rain_mm", "Rain", 1.0, "mm");
    add("curve_number", "Curve number", 1.0, "");
    add("runoff_mm", "Runoff depth", 1.0, "mm");
    add("runoff_cubic_metres", "Runoff volume", 1.0, "m³");
    add(
        "outlet_moved_metres",
        "From the point to the outlet",
        1.0,
        "m",
    );
    add("mean_height", "Mean height", 1.0, "m");
    let curve = basin["height_curve"].as_array().expect("a list of heights");
    values.extend(curve.iter().enumerate().map(|(point, height)| {
        let share = 100 * point / (curve.len() - 1);
        let name = format!("Height with {share} % of the area above");
        ReportValue::new(name, height.as_f64().expect("a height"), "m")
    }));

    let mut notes = Vec::new();
    if basin["reaches_edge"] == true {
        notes.push(
            "The basin reaches the edge of the heights and is not complete. The real basin can be larger, and so can the flow path, the times and the volume. Run it again on a larger area.",
        );
    }
    if number("kirpich_minutes").is_none() {
        notes.push("Kirpich's formula needs a flow path that falls, and this one does not.");
    } else if !(1.25..=112.0).contains(&(square_metres / SQUARE_METRES_PER_ACRE)) {
        notes.push("Kirpich's formula was made from basins of 0.5 to 45 ha.");
    }
    if number("curve_number").is_some() {
        if number("watershed_lag_minutes").is_none() {
            notes.push(
                "The NRCS lag method is for curve numbers from 50 to 95 on sloping ground, so it is left out.",
            );
        } else if square_metres > 19.0 * SQUARE_METRES_PER_SQUARE_MILE {
            notes.push("The NRCS lag method is for basins up to 49 km².");
        }
    }
    RasterOpSummary::report(values, notes)
}

const COMPASS_POINTS: [&str; 8] = [
    "north",
    "north-east",
    "east",
    "south-east",
    "south",
    "south-west",
    "west",
    "north-west",
];
const MONTHS: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];

fn note_on_the_sun(date: &str, periods: &[Value]) -> String {
    let minute = |time: &Value| {
        let time = time.as_str().expect("a time as text");
        time[.."2026-12-21T08:12".len()].replace('T', " ")
    };
    let periods: Vec<String> = periods
        .iter()
        .map(|period| format!("from {} to {}", minute(&period[0]), minute(&period[1])))
        .collect();
    if periods.is_empty() {
        return format!("On {date} no direct sun reaches the point.");
    }
    format!(
        "On {date} the sun reaches the point {}, in UTC.",
        periods.join(", and ")
    )
}

const HIGHER_MOUNTAINS: &str =
    "If there are higher mountains around, choose an area that has them in it.";

pub(super) fn report_of_horizon(features: &[VectorFeature]) -> RasterOpSummary {
    let point = &features.first().expect("the point is a feature").properties;
    let number = |property: &str| point[property].as_f64().expect("a number");
    let numbers = |property: &str| -> Vec<f64> {
        let list = point[property].as_array().expect("a list");
        list.iter()
            .map(|value| value.as_f64().expect("a number"))
            .collect()
    };
    let date = point["date"].as_str().expect("a date");
    let year = &date[.."2026".len()];
    let horizon = numbers("horizon_degrees");
    let months = numbers("sun_hours_by_month");
    let in_the_open: f64 = numbers("sun_hours_by_month_above_level_horizon")
        .iter()
        .sum();

    let mut values = vec![
        ReportValue::new(format!("Sun on {date}"), number("sun_hours"), "h"),
        ReportValue::new(
            format!("Sun on {date} with a level horizon"),
            number("sun_hours_above_level_horizon"),
            "h",
        ),
        ReportValue::new(format!("Sun in {year}"), months.iter().sum(), "h"),
        ReportValue::new(
            format!("Sun in {year} with a level horizon"),
            in_the_open,
            "h",
        ),
    ];
    let by_month = MONTHS.iter().zip(&months);
    values.extend(
        by_month.map(|(month, hours)| ReportValue::new(format!("Sun in {month}"), *hours, "h")),
    );
    let degrees_apart = horizon.len() / COMPASS_POINTS.len();
    let by_direction = COMPASS_POINTS
        .iter()
        .zip(horizon.iter().step_by(degrees_apart));
    values.extend(by_direction.map(|(direction, height)| {
        ReportValue::new(format!("Horizon in the {direction}"), *height, "°")
    }));
    let (highest_azimuth, highest) = horizon
        .iter()
        .enumerate()
        .max_by(|(_, a), (_, b)| a.total_cmp(b))
        .expect("the horizon has directions");
    values.push(ReportValue::new(
        format!("Highest horizon, {highest_azimuth}° from north"),
        *highest,
        "°",
    ));
    let end = number("heights_end_metres");
    values.push(ReportValue::new(
        "From the point to the end of the heights",
        end,
        "m",
    ));

    let kilometres = |metres: f64| format!("{:.1} km", metres / 1000.0);
    let highest_cell = number("highest_height");
    let end = format!(
        "The heights end {} from the point, {}° from north, and at least as far away elsewhere.",
        kilometres(end),
        point["heights_end_azimuth"]
    );
    let open_directions = &point["open_directions"];
    let mut notes = vec![note_on_the_sun(
        date,
        point["sun_periods"].as_array().expect("a list of periods"),
    )];
    if open_directions == 0 {
        notes.push(format!(
            "{end} A mountain outside them changes this result only if it is higher than the highest cell, {highest_cell:.0} m. {HIGHER_MOUNTAINS}"
        ));
    } else {
        let reach = number("metres_to_hide_the_highest");
        values.push(ReportValue::new(
            "How far from the point the heights should reach",
            reach,
            "m",
        ));
        notes.push(format!(
            "{end} Ground outside them hides nothing here. In {open_directions} of {} directions a mountain there as high as the highest cell, {highest_cell:.0} m, could stand above this horizon, and the point then has less sun than this. Run it again on an area that reaches {} from the point to rule that out. {HIGHER_MOUNTAINS}",
            horizon.len(),
            kilometres(reach)
        ));
    }
    if point["crosses_gap"] == true {
        notes.push("The heights have gaps around the point, and a gap hides nothing.".into());
    }
    notes.push("The sky counts as clear, and trees and buildings count only where the heights include them. The times are those of the middle of the sun without the bending of light in the air, so with a level horizon it is seen some minutes longer, and near the polar night up to two hours.".into());
    RasterOpSummary::report(values, notes)
}

pub(super) fn report_of_streams(pieces: &[VectorFeature]) -> RasterOpSummary {
    let number = |piece: &VectorFeature, property: &str| {
        let value = piece.properties[property].as_f64();
        value.expect("every piece has its numbers")
    };
    // the sum of no f64 is -0.0
    let length = pieces
        .iter()
        .fold(0.0, |length, piece| length + number(piece, "length_metres"));
    let mut values = vec![
        ReportValue::new("Pieces of stream", pieces.len() as f64, ""),
        ReportValue::new("Length of all streams", length, "m"),
    ];
    let order = |piece| number(piece, "strahler_order");
    let mut notes = Vec::new();
    match pieces.iter().map(order).max_by(f64::total_cmp) {
        Some(highest) => {
            values.push(ReportValue::new("Highest Strahler order", highest, ""));
            notes.push("Water from outside the area is not counted, so a river that comes in from outside has too low an order and too small a catchment. Where streams meet in the last cell before the edge, the order they make together is not in the result.");
        }
        None => notes.push(
            "No stream here has a catchment that large. Choose a smaller one, or a larger area.",
        ),
    }
    RasterOpSummary::report(values, notes)
}

pub(super) fn report_of_raindrop(path: &[VectorFeature]) -> RasterOpSummary {
    let path = &path.first().expect("a raindrop has a path").properties;
    let value = |name: &str, property: &str, factor: f64, unit: &'static str| {
        let number = path[property].as_f64().expect("a path has its numbers");
        ReportValue::new(name, number * factor, unit)
    };
    let end = PathEnd::deserialize(&path["ends"]).expect("a path has its end");
    let note = match end {
        PathEnd::Edge => {
            "The path ends at the edge of the heights, and the water flows on from there. Run it again on a larger area to follow it further."
        }
        PathEnd::BesideNoHeight => {
            "The path ends at the border of the heights or beside a gap in them, such as a lake that is left out."
        }
        PathEnd::Hollow => {
            "The path ends in a hollow or on flat ground, where no neighbouring cell is lower."
        }
    };
    let mut notes = vec![note];
    if path["fall_metres"].as_f64() < Some(0.0) {
        notes.push("The path ends higher than it starts, because it leaves a hollow. Water does this only when the hollow is full or has a way out that the heights do not show.");
    }
    RasterOpSummary::report(
        vec![
            value("Length", "length_metres", 1.0, "m"),
            value("Fall", "fall_metres", 1.0, "m"),
            value("Mean slope", "slope", 100.0, "%"),
        ],
        notes,
    )
}

struct LargerHollows {
    cubic_metres: f64,
    count: usize,
    share: f64,
}

fn larger_hollows(hollows: &[&VectorFeature]) -> Option<LargerHollows> {
    const MANY_HOLLOWS: usize = 200;
    const NEARLY_ALL: f64 = 0.95;
    let volumes = hollows
        .iter()
        .filter_map(|hollow| hollow.properties["cubic_metres"].as_f64());
    let volumes: Vec<f64> = volumes.collect();
    if volumes.len() < MANY_HOLLOWS {
        return None;
    }
    let whole: f64 = volumes.iter().sum();
    let tens = std::iter::successors(Some(10.0), |volume| Some(volume * 10.0));
    let limits = tens.map(|cubic_metres| {
        let count = volumes.partition_point(|volume| *volume >= cubic_metres);
        LargerHollows {
            cubic_metres,
            count,
            share: volumes[..count].iter().sum::<f64>() / whole,
        }
    });
    let largest = limits
        .take_while(|larger| larger.share >= NEARLY_ALL)
        .last();
    largest.filter(|larger| larger.count <= volumes.len() / 2)
}

const GAPS_INSIDE_HOLLOWS: &str = "There are gaps in the heights, and water leaves into them, so a hollow with a gap inside is missing here or too small. Laser scans often have no heights of ponds. The points with the number of a gap show where the water leaves. Run Fill gaps on the heights first. A pond is then ground at the height of its shore, so the water in the pond itself is still not counted.";
const GAPS_BESIDE_HOLLOWS: &str = "There are gaps in the heights, and water leaves into them, so a hollow beside a gap or a pond inside one can be missing. The points with the number of a gap show where they are. Run Fill gaps on the heights first.";

pub(super) fn report_of_hollows(features: &[VectorFeature]) -> RasterOpSummary {
    let number = |hollow: &VectorFeature, property: &str| {
        hollow.properties[property]
            .as_f64()
            .expect("every hollow has its numbers")
    };
    let hollows: Vec<&VectorFeature> = features
        .iter()
        .filter(|feature| feature.properties.contains_key("cubic_metres"))
        .collect();
    let sum = |property: &str| {
        let numbers = hollows.iter().map(|hollow| number(hollow, property));
        // the sum of no f64 is -0
        numbers.fold(0.0, |sum, value| sum + value)
    };
    let mut values = vec![
        ReportValue::new("Hollows", hollows.len() as f64, ""),
        ReportValue::new("Area under water", sum("square_metres"), "m²"),
        ReportValue::new("Volume of water", sum("cubic_metres"), "m³"),
    ];
    let mut notes = Vec::new();
    match hollows.first() {
        None => notes.push("No hollow is as large as the smallest that counts."),
        Some(largest) => {
            let depths = hollows
                .iter()
                .map(|hollow| number(hollow, "greatest_depth"));
            let of_largest = |property: &str, name: &str, unit: &'static str| {
                ReportValue::new(name, number(largest, property), unit)
            };
            values.extend([
                ReportValue::new("Greatest depth", depths.fold(0.0, f64::max), "m"),
                of_largest("cubic_metres", "Largest hollow, volume", "m³"),
                of_largest("square_metres", "Largest hollow, area", "m²"),
                of_largest("greatest_depth", "Largest hollow, greatest depth", "m"),
                of_largest("mean_depth", "Largest hollow, mean depth", "m"),
                of_largest("water_level", "Largest hollow, water level", "m"),
            ]);
        }
    }
    if let Some(larger) = larger_hollows(&hollows) {
        values.extend([
            ReportValue::new(
                format!("Hollows of {} m³ or more", larger.cubic_metres),
                larger.count as f64,
                "",
            ),
            ReportValue::new("Their share of the water", 100.0 * larger.share, "%"),
        ]);
        notes.push("Few of these hollows have nearly all of the water, and the table says from which volume. Raise the smallest hollow that counts to that volume to see only those.");
    }
    let gap = features
        .iter()
        .find(|feature| feature.properties.contains_key("gaps_in_all"));
    if let Some(gap) = gap {
        values.push(ReportValue::new(
            "Gaps in the heights",
            number(gap, "gaps_in_all"),
            "",
        ));
        let in_hollows = number(gap, "gaps_in_hollows");
        if in_hollows > 0.0 {
            values.extend([
                ReportValue::new("Gaps inside a hollow", in_hollows, ""),
                ReportValue::new(
                    "Largest hollow with a gap inside, volume if the gap had ground",
                    number(gap, "cubic_metres_when_closed"),
                    "m³",
                ),
            ]);
            notes.push(GAPS_INSIDE_HOLLOWS);
        } else {
            notes.push(GAPS_BESIDE_HOLLOWS);
        }
    }
    notes.push("Water leaves over the edge of the area, and over the edge of the heights where they end before it, so a hollow cut there is missing or too small. Run it on a larger area if one matters.");
    notes.push("Each hollow is full to the point where it spills over. Rain, seepage, pipes and culverts are not known, and a lake counts only with the water above the level it has in the heights.");
    RasterOpSummary::report(values, notes)
}

pub(super) fn report_of_runoff(
    file: File,
    rain_mm: f64,
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<RasterOpSummary, String> {
    let row_square_metres = square_metres_of_a_cell_by_row(crs, grid)?;
    let (mut with_number, mut runoff_cubic_metres, mut curve_numbers) = (0.0, 0.0, 0.0);
    for_each_value(file, |band, row, value| {
        let square_metres = row_square_metres[row];
        match band {
            0 => {
                with_number += square_metres;
                runoff_cubic_metres += value / 1000.0 * square_metres;
            }
            _ => curve_numbers += value * square_metres,
        }
    })
    .map_err(|e| e.to_string())?;
    if with_number == 0.0 {
        return Err(
            "no cell has a class of the table: without a table of your own, the raster needs the classes of ESA WorldCover".into(),
        );
    }
    let whole: f64 = row_square_metres
        .iter()
        .map(|cell| cell * grid.cols as f64)
        .sum();
    let mut values = vec![
        ReportValue::new("Area with a curve number", with_number, "m²"),
        ReportValue::new("Mean curve number", curve_numbers / with_number, ""),
        ReportValue::new("Rain", rain_mm, "mm"),
        ReportValue::new(
            "Mean runoff depth",
            1000.0 * runoff_cubic_metres / with_number,
            "mm",
        ),
        ReportValue::new("Runoff volume", runoff_cubic_metres, "m³"),
    ];
    let without = whole - with_number;
    let mut notes = Vec::new();
    // sums of the same cells in another order differ in the last digits
    if without > whole * 1e-9 {
        values.push(ReportValue::new(
            "Area without a curve number",
            without,
            "m²",
        ));
        notes.push("Cells without a class, or with a class that is not in the table, have no runoff and are not in the volume.");
    }
    Ok(RasterOpSummary::report(values, notes))
}

pub(super) fn report_of_landslides(
    file: File,
    shown: Option<ShownBands>,
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<RasterOpSummary, String> {
    const STATE_BAND: usize = 1;
    let row_square_metres = square_metres_of_a_cell_by_row(crs, grid)?;
    let (mut dry, mut in_rain, mut never) = (0.0, 0.0, 0.0);
    for_each_value(file, |band, row, value| {
        if band != STATE_BAND {
            return;
        }
        let area = if value == f64::from(SlopeState::SlidesDry as u8) {
            &mut dry
        } else if value == f64::from(SlopeState::SlidesInRain as u8) {
            &mut in_rain
        } else {
            &mut never
        };
        *area += row_square_metres[row];
    })
    .map_err(|e| e.to_string())?;
    let whole: f64 = row_square_metres
        .iter()
        .map(|cell| cell * grid.cols as f64)
        .sum();
    let values = [
        ("Ground that can slide", dry + in_rain),
        ("1, slides even when dry", dry),
        ("2, slides in rain", in_rain),
        ("3, never slides", never),
        // sums of the same cells in another order differ in the last digits
        (
            "Not known, no heights around the cell",
            (whole - dry - in_rain - never).max(0.0),
        ),
    ];
    Ok(RasterOpSummary::Report {
        values: values
            .map(|(name, square_metres)| ReportValue::new(name, square_metres, "m²"))
            .into(),
        notes: Vec::new(),
        shown,
    })
}
