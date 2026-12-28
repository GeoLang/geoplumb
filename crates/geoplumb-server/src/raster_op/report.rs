use std::fs::File;

use geoplumb::export::ExportGrid;
use geoplumb::{Crs, VectorFeature};
use serde::Serialize;
use serde_json::Value;

use super::summary::{RasterOpSummary, for_each_value, square_metres_of_a_cell_by_row};

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ReportValue {
    pub name: String,
    pub value: f64,
    pub unit: &'static str,
}

impl ReportValue {
    fn new(name: impl Into<String>, value: f64, unit: &'static str) -> ReportValue {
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
    RasterOpSummary::Report { values, notes }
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
    Ok(RasterOpSummary::Report { values, notes })
}
