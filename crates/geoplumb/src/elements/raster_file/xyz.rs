use std::path::Path;

use terrano_core::{Nodata, SampleFormat};

use super::{DecodedFile, cell_count, cell_sides, reserved_values, typed_band};
use crate::caps::Crs;
use crate::elements::square_grid::served_grid;

// gdal's XYZ driver allows a coordinate this many steps off the grid
const RELATIVE_ERROR: f64 = 1e-3;

// gdal's XYZ driver reads z as byte, widening to int16, int32 and float32 as the values need
const WIDENING: [SampleFormat; 4] = [
    SampleFormat::U8,
    SampleFormat::I16,
    SampleFormat::I32,
    SampleFormat::F32,
];

struct Point {
    x: f64,
    y: f64,
    z: f64,
    line: usize,
}

struct CoordinateColumns {
    x: usize,
    y: usize,
    z: usize,
}

fn header_columns(line: &str) -> CoordinateColumns {
    let mut x = None;
    let mut y = None;
    let mut z = None;
    let names = line
        .split([' ', ',', '\t', ';'])
        .filter(|name| !name.is_empty())
        .map(|name| name.trim_matches('"').to_ascii_lowercase());
    for (column, name) in names.enumerate() {
        if name == "x" || name.starts_with("lon") || name.starts_with("east") {
            x = Some(column);
        } else if name == "y" || name.starts_with("lat") || name.starts_with("north") {
            y = Some(column);
        } else if name == "z" || name.starts_with("alt") || name == "height" {
            z = Some(column);
        }
    }
    match (x, y, z) {
        (Some(x), Some(y), Some(z)) => CoordinateColumns { x, y, z },
        // gdal falls back to the first three columns when the header names fewer
        _ => CoordinateColumns { x: 0, y: 1, z: 2 },
    }
}

fn detected_decimal_point(line: &str) -> Option<char> {
    if line.contains('.') {
        return Some('.');
    }
    let mut commas = 0;
    let mut field_separators = 0;
    let mut last_was_separator = true;
    for character in line.chars() {
        match character {
            ',' => {
                commas += 1;
                last_was_separator = false;
            }
            ' ' if !last_was_separator => {
                field_separators += 1;
                last_was_separator = true;
            }
            '\t' | ';' => {
                field_separators += 1;
                last_was_separator = true;
            }
            ' ' => {}
            _ => last_was_separator = false,
        }
    }
    match (commas, field_separators) {
        (2.., 0) => Some('.'),
        (1.., 1..) => Some(','),
        _ => None,
    }
}

struct LineFields<'a> {
    tokens: Vec<(usize, &'a str)>,
    columns: usize,
}

fn line_fields(line: &str, decimal_point: char) -> Option<LineFields<'_>> {
    let mut tokens = Vec::new();
    let mut column = 0;
    let mut last_was_separator = true;
    let mut token_start = None;
    for (at, character) in line.char_indices() {
        let separator =
            matches!(character, ' ' | '\t' | ';') || (character == ',' && decimal_point != ',');
        if !separator {
            if last_was_separator {
                token_start = Some(at);
            }
            last_was_separator = false;
            continue;
        }
        if let Some(start) = token_start.take() {
            tokens.push((column, &line[start..at]));
        }
        // gdal's XYZ driver counts a run of spaces as one separator and every tab, semicolon or comma
        if character != ' ' || !last_was_separator {
            column += 1;
        }
        last_was_separator = true;
    }
    if let Some(start) = token_start {
        tokens.push((column, &line[start..]));
    }
    if last_was_separator && column == 0 {
        return None;
    }
    Some(LineFields {
        tokens,
        columns: column + 1,
    })
}

fn points(text: &str) -> Result<Vec<Point>, String> {
    let mut lines = text.lines().enumerate().peekable();
    // gdal's XYZ driver skips leading lines that start with a slash
    while lines.next_if(|(_, line)| line.starts_with('/')).is_some() {}
    let header = lines.next_if(|(_, line)| {
        line.chars().any(|character| {
            character == '"' || (character.is_ascii_alphabetic() && !matches!(character, 'e' | 'E'))
        })
    });
    let columns = match header {
        Some((_, line)) => header_columns(line),
        None => CoordinateColumns { x: 0, y: 1, z: 2 },
    };
    let needed = 1 + columns.x.max(columns.y).max(columns.z);
    let mut detected = None;
    let mut points = Vec::new();
    for (index, line) in lines {
        let line_number = index + 1;
        detected = detected.or_else(|| detected_decimal_point(line));
        let decimal_point = detected.unwrap_or('.');
        let Some(fields) = line_fields(line, decimal_point) else {
            continue;
        };
        if fields.columns < needed {
            return Err(format!(
                "line {line_number} has {} columns, the file needs {needed}",
                fields.columns
            ));
        }
        let value = |column: usize| -> Result<f64, String> {
            let (_, token) = fields
                .tokens
                .iter()
                .find(|(at, _)| *at == column)
                .ok_or_else(|| {
                    format!("line {line_number} has no value in column {}", column + 1)
                })?;
            token
                .replace(decimal_point, ".")
                .parse()
                .map_err(|_| format!("line {line_number}: {token} is not a number"))
        };
        let point = Point {
            x: value(columns.x)?,
            y: value(columns.y)?,
            z: value(columns.z)?,
            line: line_number,
        };
        if point.x.is_nan() || point.y.is_nan() {
            return Err(format!("line {line_number} has a NaN coordinate"));
        }
        points.push(point);
    }
    Ok(points)
}

struct Axis {
    first: f64,
    step: f64,
    count: usize,
}

fn axis(name: &str, coordinates: &[f64]) -> Result<Axis, String> {
    let step = coordinates
        .windows(2)
        .map(|pair| (pair[1] - pair[0]).abs())
        .filter(|step| *step > 0.0)
        .reduce(f64::min)
        .ok_or_else(|| {
            format!("no two points differ in {name}, so the {name} spacing is unknown")
        })?;
    let first = coordinates.iter().copied().fold(f64::INFINITY, f64::min);
    let last = coordinates
        .iter()
        .copied()
        .fold(f64::NEG_INFINITY, f64::max);
    // gdal's XYZ driver sizes the grid from the extent and then spreads the extent evenly over it
    let count = 1.0 + ((last - first) / step + 0.5).floor();
    // gdal's XYZDataset::Open refuses a side of the largest 32-bit signed integer or more
    let fits = count < f64::from(i32::MAX);
    if !fits {
        return Err(format!(
            "{name} from {first} to {last} in steps of {step} is {count} cells, too many"
        ));
    }
    let count = count as usize;
    Ok(Axis {
        first,
        step: (last - first) / (count - 1) as f64,
        count,
    })
}

fn grid_index(distance: f64, step: f64) -> Option<usize> {
    let position = distance / step;
    ((position - position.round()).abs() <= RELATIVE_ERROR).then_some(position.round() as usize)
}

fn widening_rank(z: f64) -> usize {
    let integer = z.fract() == 0.0 && (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&z);
    if !integer {
        return 3;
    }
    if (0.0..=255.0).contains(&z) {
        return 0;
    }
    match (-32768.0..=32767.0).contains(&z) {
        true => 1,
        false => 2,
    }
}

pub(super) fn read(path: &Path, configured_crs: Option<Crs>) -> Result<DecodedFile, String> {
    let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
    let points = points(&text)?;
    if points.is_empty() {
        return Err("the file holds no points".into());
    }
    // gdal's XYZ driver takes a file whose second point shares the first one's x as listed column by column
    let column_organized = points.len() >= 2 && points[1].x == points[0].x;
    let x: Vec<f64> = points.iter().map(|point| point.x).collect();
    let y: Vec<f64> = points.iter().map(|point| point.y).collect();
    let columns = axis("x", &x)?;
    let rows = axis("y", &y)?;
    let (cell_width, cell_height) = cell_sides(columns.step, rows.step)?;
    let cells = cell_count(columns.count, rows.count)?;
    let complete = points.len() == cells;
    if column_organized && !complete {
        return Err("the points are listed column by column with some missing, which gdal's XYZ driver refuses too".into());
    }

    let rank = points
        .iter()
        .map(|point| widening_rank(point.z))
        .max()
        .expect("the file holds points");
    let format = match (WIDENING[rank], column_organized) {
        // gdal's XYZ driver reads a file listed column by column as int16 or float32
        (SampleFormat::U8, true) => SampleFormat::I16,
        (SampleFormat::I32, true) => SampleFormat::F32,
        (format, _) => format,
    };
    let lowest = points
        .iter()
        .map(|point| point.z)
        .fold(f64::INFINITY, f64::min);
    // gdal's XYZRasterBand::GetNoDataValue gives a grid with missing points nodata 0 or -32768, or none
    let nodata = match (complete, format) {
        (true, _) => None,
        (false, SampleFormat::U8) => (lowest > 0.0).then_some(0.0),
        (false, _) if lowest > -32768.0 => Some(if lowest > 0.0 { 0.0 } else { -32768.0 }),
        (false, _) => None,
    };
    let mut values = reserved_values(cells)?;
    values.resize(cells, nodata.unwrap_or(0.0));
    let north = rows.first + (rows.count - 1) as f64 * rows.step;
    for point in &points {
        let off_grid = || {
            format!(
                "line {}: ({}, {}) is off the grid",
                point.line, point.x, point.y
            )
        };
        let column = grid_index(point.x - columns.first, columns.step).ok_or_else(off_grid)?;
        let row = grid_index(north - point.y, rows.step).ok_or_else(off_grid)?;
        values[row * columns.count + column] = match format {
            SampleFormat::F32 => f64::from(point.z as f32),
            // gdal's XYZ driver rounds a column-listed int16 value by adding a half and truncating
            SampleFormat::I16 if column_organized => (point.z + 0.5).trunc(),
            _ => point.z,
        };
    }
    let geotransform = [
        columns.first - cell_width / 2.0,
        cell_width,
        0.0,
        north + cell_height / 2.0,
        0.0,
        -cell_height,
    ];
    Ok(DecodedFile {
        bands: vec![typed_band(
            format,
            nodata,
            (columns.count, rows.count),
            served_grid(geotransform).pixel_size,
            values,
        )?],
        nodata: vec![nodata.map(Nodata::F64)],
        geotransform,
        crs: configured_crs,
    })
}
