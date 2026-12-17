use std::path::Path;

use terrano_core::{Nodata, SampleFormat};

use super::{DecodedFile, cell_count, cell_sides, number, prj_crs, reserved_values, typed_band};
use crate::caps::Crs;
use crate::elements::square_grid::served_grid;

// gdal's AAIGDataset::Identify takes a file of 40 bytes or more that starts with one of these
const HEADER_KEYWORDS: [&str; 9] = [
    "ncols",
    "nrows",
    "xllcorner",
    "yllcorner",
    "xllcenter",
    "yllcenter",
    "dx",
    "dy",
    "cellsize",
];

pub(super) fn starts_with_keyword(head: &[u8]) -> bool {
    head.len() >= 40
        && HEADER_KEYWORDS
            .iter()
            .any(|keyword| head[..keyword.len()].eq_ignore_ascii_case(keyword.as_bytes()))
}

fn data_start(text: &[u8]) -> Option<usize> {
    let line_break = |byte: u8| byte == b'\n' || byte == b'\r';
    (2..text.len()).find(|&at| {
        let rest = &text[at..];
        // gdal's CommonOpen takes the first line not starting with a letter, or starting with a null or nan value
        let value_word = rest.starts_with(b"null ")
            || (rest.len() > 4 && rest[..4].eq_ignore_ascii_case(b"nan "));
        (line_break(text[at - 1]) || line_break(text[at - 2]))
            && !line_break(text[at])
            && (!text[at].is_ascii_alphabetic() || value_word)
    })
}

fn float32_clamped(value: f64) -> f64 {
    // gdal's DoubleToFloatClamp turns values past the float32 range into its lowest or largest value
    f64::from(value.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32)
}

fn float32_nodata(value: f64) -> f64 {
    // gdal's MapNoDataToFloat keeps infinities
    match value.is_infinite() {
        true => value,
        false => float32_clamped(value),
    }
}

struct Header<'a> {
    tokens: Vec<&'a str>,
}

impl<'a> Header<'a> {
    fn value(&self, key: &str) -> Option<&'a str> {
        let at = self
            .tokens
            .iter()
            .position(|token| token.eq_ignore_ascii_case(key))?;
        self.tokens.get(at + 1).copied()
    }

    fn number(&self, key: &str) -> Result<Option<f64>, String> {
        self.value(key)
            .map(|text| number(text).map_err(|e| format!("{key}: {e}")))
            .transpose()
    }

    fn count(&self, key: &str) -> Result<usize, String> {
        let text = self
            .value(key)
            .ok_or_else(|| format!("the header has no {key}"))?;
        match text.parse() {
            Ok(count) if count > 0 => Ok(count),
            _ => Err(format!("{key} {text} is not a positive count")),
        }
    }
}

fn header_format(nodata: Option<&str>) -> Result<(SampleFormat, Option<f64>), String> {
    let Some(text) = nodata else {
        return Ok((SampleFormat::I32, None));
    };
    // gdal reads a null value from D12 software as the lowest float32
    if text == "null" {
        return Ok((SampleFormat::F32, Some(f64::from(f32::MIN))));
    }
    let value = number(text).map_err(|e| format!("NODATA_value: {e}"))?;
    let integer =
        !text.contains(['.', ',']) && (f64::from(i32::MIN)..=f64::from(i32::MAX)).contains(&value);
    let float32 = value.is_infinite()
        || value.is_nan()
        || (f64::from(f32::MIN_POSITIVE)..=f64::from(f32::MAX)).contains(&value.abs());
    Ok(match (integer, float32) {
        (true, _) => (SampleFormat::I32, Some(value)),
        (false, true) => (SampleFormat::F32, Some(float32_nodata(value))),
        (false, false) => (SampleFormat::F64, Some(value)),
    })
}

fn cell_value(token: &str, format: SampleFormat) -> Result<f64, String> {
    match (format, token) {
        (SampleFormat::F32, "null") => Ok(f64::from(f32::MIN)),
        (SampleFormat::F64, "null") => Ok(f64::MIN),
        (SampleFormat::F32, _) => number(token).map(float32_clamped),
        (SampleFormat::F64, _) => number(token),
        _ => token
            .parse::<i32>()
            .map(f64::from)
            .map_err(|_| format!("{token} is not an integer")),
    }
}

pub(super) fn read(path: &Path, configured_crs: Option<Crs>) -> Result<DecodedFile, String> {
    let text = std::fs::read(path).map_err(|e| e.to_string())?;
    let start = data_start(&text).ok_or("no data values follow the header")?;
    let header_text = std::str::from_utf8(&text[..start]).map_err(|e| e.to_string())?;
    let header = Header {
        tokens: header_text.split_ascii_whitespace().collect(),
    };
    let columns = header.count("ncols")?;
    let rows = header.count("nrows")?;
    let (mut cell_width, mut cell_height) = match header.number("cellsize")? {
        Some(cell_size) => (cell_size, cell_size),
        None => (
            header
                .number("dx")?
                .ok_or("the header has no cellsize or dx")?,
            header
                .number("dy")?
                .ok_or("the header has no cellsize or dy")?,
        ),
    };
    let corner = (header.number("xllcorner")?, header.number("yllcorner")?);
    // gdal's AAIGDataset::ParseHeader snaps the cell size of a global grid that starts at -180 to 360 / ncols
    let global = matches!(corner, (Some(x), Some(_)) if (x + 180.0).abs() < 1e-12)
        && columns % 360 == 0
        && cell_width == cell_height
        && (cell_width - 360.0 / columns as f64).abs() < 1e-9;
    if global {
        cell_width = 360.0 / columns as f64;
        cell_height = cell_width;
    }
    let (cell_width, cell_height) = cell_sides(cell_width, cell_height)?;
    let center = (header.number("xllcenter")?, header.number("yllcenter")?);
    let (west, south) = match (corner, center) {
        ((Some(x), Some(y)), _) => (x, y),
        (_, (Some(x), Some(y))) => (x - cell_width / 2.0, y - cell_height / 2.0),
        _ => {
            return Err(
                "the header gives no xllcorner and yllcorner or xllcenter and yllcenter".into(),
            );
        }
    };

    let data = &text[start..];
    let (mut format, nodata) = header_format(header.value("NODATA_value"))?;
    // gdal's CommonOpen reads an integer grid as float32 when any value has a decimal point or exponent
    if format == SampleFormat::I32 && data.iter().any(|byte| b".,eE".contains(byte)) {
        format = SampleFormat::F32;
    }
    let data = std::str::from_utf8(data).map_err(|e| e.to_string())?;
    let mut tokens = data.split_ascii_whitespace();
    let cells = cell_count(columns, rows)?;
    // gdal's AAIGDataset::CommonOpen needs a digit and a separator, two bytes, per cell
    if cells > text.len() / 2 {
        return Err(format!(
            "{columns} by {rows} cells need more than the {} bytes in the file",
            text.len()
        ));
    }
    let mut values = reserved_values(cells)?;
    for read in 0..cells {
        let token = tokens
            .next()
            .ok_or_else(|| format!("the file ends after {read} of {cells} values"))?;
        values.push(cell_value(token, format)?);
    }
    let geotransform = [
        west,
        cell_width,
        0.0,
        south + rows as f64 * cell_height,
        0.0,
        -cell_height,
    ];
    Ok(DecodedFile {
        bands: vec![typed_band(
            format,
            nodata,
            (columns, rows),
            served_grid(geotransform).pixel_size,
            values,
        )?],
        nodata: vec![nodata.map(Nodata::F64)],
        geotransform,
        crs: match configured_crs {
            Some(crs) => Some(crs),
            None => prj_crs(path)?,
        },
    })
}
