use std::path::{Path, PathBuf};

use terrano_core::SampleFormat;

use super::{
    RasterFile, arc_info_crs, cell_count, decoded_sample, leading_integer, number, prj_crs,
    square_cell_size, typed_band,
};
use crate::caps::Crs;

fn header_lines(text: &str) -> impl Iterator<Item = Vec<&str>> {
    // gdal's EHdr driver reads at most 50 lines and stops at one longer than 1000 bytes
    text.lines()
        .take(50)
        .take_while(|line| line.len() <= 1000)
        .map(|line| {
            line.split([' ', '\t'])
                .filter(|token| !token.is_empty())
                .collect::<Vec<_>>()
        })
        .filter(|tokens| tokens.len() >= 2)
}

pub(super) fn header_path(path: &Path) -> Option<PathBuf> {
    let header = [path.with_extension("hdr"), path.with_extension("HDR")]
        .into_iter()
        .find(|candidate| candidate.is_file())?;
    let text = std::fs::read_to_string(&header).ok()?;
    let has =
        |keyword: &str| header_lines(&text).any(|tokens| tokens[0].eq_ignore_ascii_case(keyword));
    (has("ncols") && has("nrows")).then_some(header)
}

#[derive(Clone, Copy)]
enum Layout {
    Bil,
    Bip,
    Bsq,
}

struct Header {
    columns: Option<i64>,
    rows: Option<i64>,
    bands: i64,
    skip_bytes: i64,
    upper_left_x: f64,
    upper_left_y: f64,
    lower_left_y: Option<f64>,
    centered: bool,
    cell_width: f64,
    cell_height: f64,
    nodata: Option<f64>,
    bits: Option<i64>,
    pixel_type: Option<char>,
    little_endian: bool,
    layout: Layout,
    names_projection: bool,
}

fn header(text: &str) -> Result<Header, String> {
    let integer = |key: &str, text: &str| {
        leading_integer(text).ok_or_else(|| format!("{key} {text} is not an integer"))
    };
    // gdal's EHdr driver starts from these values and overwrites each with the last line naming it
    let mut header = Header {
        columns: None,
        rows: None,
        bands: 1,
        skip_bytes: 0,
        upper_left_x: 0.5,
        upper_left_y: 0.5,
        lower_left_y: None,
        centered: true,
        cell_width: 1.0,
        cell_height: 1.0,
        nodata: None,
        bits: None,
        pixel_type: None,
        little_endian: false,
        layout: Layout::Bil,
        names_projection: false,
    };
    for tokens in header_lines(text) {
        let (key, value) = (tokens[0].to_ascii_lowercase(), tokens[1]);
        let first_letter = || {
            value
                .chars()
                .next()
                .map(|letter| letter.to_ascii_uppercase())
        };
        match key.as_str() {
            "ncols" => header.columns = Some(integer("ncols", value)?),
            "nrows" => header.rows = Some(integer("nrows", value)?),
            "skipbytes" => header.skip_bytes = integer("skipbytes", value)?,
            "ulxmap" | "xllcenter" => header.upper_left_x = number(value)?,
            "xllcorner" => {
                header.upper_left_x = number(value)?;
                header.centered = false;
            }
            "ulymap" => header.upper_left_y = number(value)?,
            "yllcenter" => header.lower_left_y = Some(number(value)?),
            "yllcorner" => {
                header.lower_left_y = Some(number(value)?);
                header.centered = false;
            }
            "xdim" => header.cell_width = number(value)?,
            "ydim" => header.cell_height = number(value)?,
            "cellsize" => {
                header.cell_width = number(value)?;
                header.cell_height = header.cell_width;
            }
            "nbands" => header.bands = integer("nbands", value)?,
            "layout" => {
                header.layout = match value.to_ascii_lowercase().as_str() {
                    "bip" => Layout::Bip,
                    "bsq" => Layout::Bsq,
                    _ => Layout::Bil,
                }
            }
            "nodata_value" | "nodata" => header.nodata = Some(number(value)?),
            "nbits" => header.bits = Some(integer("nbits", value)?),
            "pixeltype" => header.pixel_type = first_letter(),
            "byteorder" => header.little_endian = matches!(first_letter(), Some('I' | 'L')),
            "projection" => header.names_projection = true,
            _ => {}
        }
    }
    Ok(header)
}

fn sample_format(
    header: &Header,
    file_bytes: u64,
    (columns, rows, bands): (usize, usize, usize),
    extension_is_flt: bool,
) -> Result<SampleFormat, String> {
    let mut bits = header.bits;
    let mut pixel_type = header.pixel_type;
    // gdal's EHdr driver guesses the sample size from the file size when the header gives no type
    if bits.is_none() && pixel_type.is_none() {
        let bytes = file_bytes / columns as u64 / rows as u64 / bands as u64;
        if bytes > 8 {
            return Err(format!(
                "the file holds {bytes} bytes a cell, so the sample size cannot be inferred"
            ));
        }
        if bytes > 0 && bytes != 3 {
            bits = Some(bytes as i64 * 8);
        }
        if bytes == 4 {
            pixel_type = Some('F');
        }
    }
    if pixel_type.is_none() && extension_is_flt {
        pixel_type = Some('F');
    }
    // gdal's EHdr driver takes a negative nodata as the sign of an untyped file, for worldclim's files
    if pixel_type.is_none() && header.nodata.is_some_and(|nodata| nodata < 0.0) {
        pixel_type = Some('S');
    }
    let signed = pixel_type == Some('S');
    match bits {
        Some(16) if signed => Ok(SampleFormat::I16),
        Some(16) => Ok(SampleFormat::U16),
        Some(32) if signed => Ok(SampleFormat::I32),
        Some(32) if pixel_type == Some('F') => Ok(SampleFormat::F32),
        Some(32) => Ok(SampleFormat::U32),
        Some(1..=8) if signed => Ok(SampleFormat::I8),
        Some(1..=8) => Ok(SampleFormat::U8),
        None if pixel_type == Some('F') => Ok(SampleFormat::F32),
        None => Ok(SampleFormat::U8),
        Some(other) => Err(format!("NBITS {other} is not read, gdal refuses it too")),
    }
}

fn positive(key: &str, value: Option<i64>) -> Result<usize, String> {
    let value = value.ok_or_else(|| format!("the header names no {key}"))?;
    usize::try_from(value)
        .ok()
        .filter(|&value| value > 0)
        .ok_or_else(|| format!("{key} {value} is not a positive count"))
}

struct Grid {
    origin_x: f64,
    origin_y: f64,
    cell_size: f64,
}

fn grid(header: &Header, rows: usize) -> Result<Grid, String> {
    let upper_left_y = match (header.lower_left_y, header.centered) {
        (None, _) => header.upper_left_y,
        (Some(lower_left_y), true) => lower_left_y + (rows - 1) as f64 * header.cell_height,
        (Some(lower_left_y), false) => lower_left_y + rows as f64 * header.cell_height,
    };
    // gdal's EHdr driver reads a grid only when one of these differs from its starting value
    let given = header.upper_left_x != 0.5
        || upper_left_y != 0.5
        || header.cell_width != 1.0
        || header.cell_height != 1.0;
    if !given {
        return Err("the header gives no grid, and world files are not read".into());
    }
    let cell_size = square_cell_size(header.cell_width, header.cell_height)?;
    let half_cell = match header.centered {
        true => 0.5,
        false => 0.0,
    };
    Ok(Grid {
        origin_x: header.upper_left_x - header.cell_width * half_cell,
        origin_y: upper_left_y + header.cell_height * half_cell,
        cell_size,
    })
}

pub(super) fn read(path: &Path, configured_crs: Option<Crs>) -> Result<RasterFile, String> {
    let extension = path.extension().and_then(|extension| extension.to_str());
    if extension.is_some_and(|extension| extension.eq_ignore_ascii_case("hdr")) {
        return Err("this is an ESRI header, open the data file beside it".into());
    }
    let header_file =
        header_path(path).ok_or("no ESRI .hdr with ncols and nrows beside the file")?;
    let text = std::fs::read_to_string(&header_file)
        .map_err(|e| format!("{}: {e}", header_file.display()))?;
    let header = header(&text)?;
    let columns = positive("ncols", header.columns)?;
    let rows = positive("nrows", header.rows)?;
    let band_count = positive("nbands", Some(header.bands))?;
    let skip_bytes = usize::try_from(header.skip_bytes)
        .map_err(|_| format!("skipbytes {} is negative", header.skip_bytes))?;
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let extension_is_flt = extension.is_some_and(|extension| extension.eq_ignore_ascii_case("flt"));
    let format = sample_format(
        &header,
        data.len() as u64,
        (columns, rows, band_count),
        extension_is_flt,
    )?;
    let grid = grid(&header, rows)?;
    let crs = match (configured_crs, prj_crs(path)?) {
        (Some(crs), _) => Some(crs),
        (None, Some(crs)) => Some(crs),
        // worldclim's .hdr files carry the arc/info projection keywords themselves
        (None, None) if header.names_projection => {
            Some(arc_info_crs(&text).map_err(|e| format!("{}: {e}", header_file.display()))?)
        }
        (None, None) => None,
    };

    let size = format.bytes() as usize;
    let needed = cell_count(columns, rows)?
        .checked_mul(band_count)
        .and_then(|values| values.checked_mul(size))
        .and_then(|bytes| bytes.checked_add(skip_bytes));
    if needed.is_none_or(|needed| data.len() < needed) {
        return Err(format!(
            "the file holds {} bytes, fewer than {columns} by {rows} cells in {band_count} bands of {size} bytes past {skip_bytes} skipped bytes",
            data.len()
        ));
    }
    let (pixel_step, line_step, band_step) = match header.layout {
        Layout::Bsq => (size, size * columns, size * columns * rows),
        Layout::Bil => (size, size * columns * band_count, size * columns),
        Layout::Bip => (size * band_count, size * columns * band_count, size),
    };
    let bands = (0..band_count)
        .map(|band| {
            let values = (0..rows)
                .flat_map(|row| (0..columns).map(move |column| (row, column)))
                .map(|(row, column)| {
                    let at = skip_bytes + band * band_step + row * line_step + column * pixel_step;
                    decoded_sample(&data[at..at + size], format, !header.little_endian)
                })
                .collect();
            typed_band(
                format,
                header.nodata,
                (columns, rows),
                grid.cell_size,
                values,
            )
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(RasterFile {
        nodata: vec![header.nodata; bands.len()],
        bands,
        origin_x: grid.origin_x,
        origin_y: grid.origin_y,
        cell_size: grid.cell_size,
        crs,
    })
}
