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
    RasterOpSummary::Report {
        values,
        notes,
        shown: None,
    }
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
    RasterOpSummary::Report {
        values,
        notes,
        shown: None,
    }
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
    RasterOpSummary::Report {
        values: vec![
            value("Length", "length_metres", 1.0, "m"),
            value("Fall", "fall_metres", 1.0, "m"),
            value("Mean slope", "slope", 100.0, "%"),
        ],
        notes,
        shown: None,
    }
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
    Ok(RasterOpSummary::Report {
        values,
        notes,
        shown: None,
    })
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
