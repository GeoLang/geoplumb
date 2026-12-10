use std::path::Path;

use terrano_core::SampleFormat;

use super::{RasterFile, cell_count, reserved_values, square_cell_size, typed_band};
use crate::caps::Crs;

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

fn number(text: &str) -> Result<f64, String> {
    // gdal's CPLAtofM takes a comma as the decimal point too
    text.replace(',', ".")
        .parse()
        .map_err(|_| format!("{text} is not a number"))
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

fn arc_info_crs(prj: &str) -> Result<Crs, String> {
    // gdal's OSR_GDS takes the second word of the first line that starts with the keyword
    let value = |keyword: &str| {
        prj.lines()
            .find(|line| {
                line.get(..keyword.len())
                    .is_some_and(|start| start.eq_ignore_ascii_case(keyword))
            })
            .and_then(|line| line.split_whitespace().nth(1))
            .unwrap_or("")
            .to_ascii_uppercase()
    };
    let keyword_number = |keyword: &str| -> Result<f64, String> {
        match value(keyword).as_str() {
            // gdal's OSR_GDV reads a missing value as 0
            "" => Ok(0.0),
            text => number(text).map_err(|e| format!("{keyword}: {e}")),
        }
    };
    let (projection, datum, units) = (value("Projection"), value("Datum"), value("Units"));
    let code = match (projection.as_str(), datum.as_str(), units.as_str()) {
        ("GEOGRAPHIC", "WGS84", "" | "DD") => 4326,
        ("GEOGRAPHIC", "NAD83", "" | "DD") => 4269,
        ("UTM", "WGS84" | "NAD83", "" | "METERS") => {
            let zone = keyword_number("Zone")?;
            if !(1.0..61.0).contains(&zone) {
                return Err(format!("UTM zone {zone} is not 1 to 60"));
            }
            // gdal's importFromESRI puts a UTM zone with a nonzero Yshift south of the equator
            let south = keyword_number("Yshift")? != 0.0;
            match (datum.as_str(), south, zone as u32) {
                ("WGS84", false, zone) => 32600 + zone,
                ("WGS84", true, zone) => 32700 + zone,
                ("NAD83", false, zone @ 1..=23) => 26900 + zone,
                (_, _, zone) => {
                    return Err(format!(
                        "UTM zone {zone} on {datum} has no EPSG code geoplumb reads"
                    ));
                }
            }
        }
        _ => {
            return Err(format!(
                "projection {projection:?} on datum {datum:?} in units {units:?} is not read"
            ));
        }
    };
    Crs::from_epsg(code).map_err(|e| e.to_string())
}

fn prj_crs(path: &Path) -> Result<Option<Crs>, String> {
    let lower = path.with_extension("prj");
    let upper = path.with_extension("PRJ");
    let Some(prj) = [lower, upper].into_iter().find(|prj| prj.is_file()) else {
        return Ok(None);
    };
    let text = std::fs::read_to_string(&prj).map_err(|e| format!("{}: {e}", prj.display()))?;
    // arc/info .prj files list keywords one per line, without the brackets of wkt
    let crs = match text.contains('[') {
        true => Crs::from_esri_wkt(text.trim()).map_err(|e| e.to_string()),
        false => arc_info_crs(&text),
    };
    crs.map(Some).map_err(|e| format!("{}: {e}", prj.display()))
}

pub(super) fn read(path: &Path, configured_crs: Option<Crs>) -> Result<RasterFile, String> {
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
    let cell_size = square_cell_size(cell_width, cell_height)?;
    let center = (header.number("xllcenter")?, header.number("yllcenter")?);
    let (west, south) = match (corner, center) {
        ((Some(x), Some(y)), _) => (x, y),
        (_, (Some(x), Some(y))) => (x - cell_size / 2.0, y - cell_size / 2.0),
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
    Ok(RasterFile {
        bands: vec![typed_band(
            format,
            nodata,
            (columns, rows),
            cell_size,
            values,
        )?],
        nodata: vec![nodata],
        origin_x: west,
        origin_y: south + rows as f64 * cell_size,
        cell_size,
        crs: match configured_crs {
            Some(crs) => Some(crs),
            None => prj_crs(path)?,
        },
    })
}
