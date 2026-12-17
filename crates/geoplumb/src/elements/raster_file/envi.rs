use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use terrano_core::{Nodata, SampleFormat};

use super::{DecodedFile, cell_count, cell_sides, decoded_sample, leading_integer, typed_band};
use crate::bands::{decoded_band, with_nodata};
use crate::caps::Crs;
use crate::elements::square_grid::served_grid;
use crate::elements::vrt::nodata_number;

pub(super) fn header_path(path: &Path) -> Option<PathBuf> {
    let added = |extension: &str| {
        let mut added = OsString::from(path.as_os_str());
        added.push(".");
        added.push(extension);
        PathBuf::from(added)
    };
    // gdal's ENVI driver looks for the header as an added extension, then as the replaced one
    let candidates = [
        added("hdr"),
        added("HDR"),
        path.with_extension("hdr"),
        path.with_extension("HDR"),
    ];
    let header = candidates
        .into_iter()
        .find(|candidate| candidate.is_file())?;
    let mut first = [0u8; 4];
    let read = std::fs::File::open(&header)
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut first));
    (read.is_ok() && &first == b"ENVI").then_some(header)
}

fn header_values(text: &str) -> HashMap<String, String> {
    let mut values = HashMap::new();
    let mut lines = text.lines().skip(1);
    while let Some(line) = lines.next() {
        let line = line.trim_start_matches(' ');
        if !line.contains('=') {
            continue;
        }
        let mut entry = line.to_string();
        if entry.contains('{') && !entry.contains('}') {
            for next in lines.by_ref() {
                entry.push_str(next);
                if next.contains('}') {
                    break;
                }
            }
        }
        let (key, value) = entry
            .split_once('=')
            .expect("the line holds an equals sign");
        // gdal's GDALReadENVIHeader joins the words of a key with underscores and matches keys ignoring case
        let key = key
            .trim_end_matches([' ', '\t'])
            .replace(' ', "_")
            .to_ascii_lowercase();
        if !key.is_empty() {
            values.insert(key, value.trim_start_matches([' ', '\t']).to_string());
        }
    }
    values
}

fn list(value: &str) -> Vec<&str> {
    let Some(inner) = value.strip_prefix('{') else {
        return Vec::new();
    };
    let (inner, closed) = match inner.find('}') {
        Some(end) => (&inner[..end], true),
        None => (inner, false),
    };
    let mut items: Vec<&str> = inner
        .split(',')
        .map(|item| item.trim_matches(' '))
        .collect();
    // gdal's GDALENVISplitList drops an item the list ends without closing
    if !closed || items.last() == Some(&"") {
        items.pop();
    }
    items
}

fn number(text: &str) -> Result<f64, String> {
    text.trim()
        .parse()
        .map_err(|_| format!("{text} is not a number"))
}

#[derive(Clone, Copy)]
enum Interleave {
    Bsq,
    Bil,
    Bip,
}

fn sample_format(data_type: i64) -> Result<SampleFormat, String> {
    match data_type {
        1 => Ok(SampleFormat::U8),
        2 => Ok(SampleFormat::I16),
        3 => Ok(SampleFormat::I32),
        4 => Ok(SampleFormat::F32),
        5 => Ok(SampleFormat::F64),
        12 => Ok(SampleFormat::U16),
        13 => Ok(SampleFormat::U32),
        6 => Ok(SampleFormat::CF32),
        9 => Ok(SampleFormat::CF64),
        14 => Ok(SampleFormat::I64),
        15 => Ok(SampleFormat::U64),
        other => Err(format!("data type {other} is not an ENVI data type")),
    }
}

fn named_crs(fields: &[&str]) -> Result<Option<Crs>, String> {
    let projection = fields[0];
    let datum = |at: usize| fields.get(at).filter(|field| !field.contains('=')).copied();
    let code = if projection.to_ascii_lowercase().starts_with("utm") {
        let zone: Option<u32> = fields
            .get(7)
            .and_then(|zone| zone.parse().ok())
            .filter(|zone| (1..=60).contains(zone));
        let south = fields
            .get(8)
            .is_some_and(|hemisphere| hemisphere.eq_ignore_ascii_case("south"));
        match (zone, datum(9)) {
            (Some(zone), Some("WGS-84")) if south => Some(32700 + zone),
            (Some(zone), Some("WGS-84")) => Some(32600 + zone),
            _ => None,
        }
    } else if projection
        .to_ascii_lowercase()
        .starts_with("geographic lat")
    {
        (datum(7) == Some("WGS-84")).then_some(4326)
    } else {
        None
    };
    code.map(Crs::from_epsg)
        .transpose()
        .map_err(|e| e.to_string())
}

fn map_info_geotransform(value: &str) -> Result<[f64; 6], String> {
    let fields = list(value);
    if fields.len() < 7 {
        return Err(format!("map info {value} has fewer than seven fields"));
    }
    for field in &fields {
        if let Some(rotation) = field.strip_prefix("rotation=")
            && number(rotation)? != 0.0
        {
            return Err(format!(
                "map info is rotated {rotation} degrees, the engine takes north-up grids"
            ));
        }
        if let Some(units) = field.strip_prefix("units=")
            && !units.eq_ignore_ascii_case("meters")
            && !units.eq_ignore_ascii_case("degrees")
        {
            return Err(format!(
                "map info is in {units}, only meters and degrees are read"
            ));
        }
    }
    let reference_x = number(fields[1])?;
    let reference_y = number(fields[2])?;
    let easting = number(fields[3])?;
    let northing = number(fields[4])?;
    let (cell_width, cell_height) = cell_sides(number(fields[5])?, number(fields[6])?)?;
    // envi map info places pixel (reference_x, reference_y), counted from 1, at (easting, northing)
    Ok([
        easting - (reference_x - 1.0) * cell_width,
        cell_width,
        0.0,
        northing + (reference_y - 1.0) * cell_height,
        0.0,
        -cell_height,
    ])
}

pub(super) fn read(path: &Path, configured_crs: Option<Crs>) -> Result<DecodedFile, String> {
    let extension = path.extension().and_then(|extension| extension.to_str());
    if extension.is_some_and(|extension| extension.eq_ignore_ascii_case("hdr")) {
        return Err("this is an ENVI header, open the data file beside it".into());
    }
    let header = header_path(path).ok_or("no ENVI .hdr beside the file")?;
    let text =
        std::fs::read_to_string(&header).map_err(|e| format!("{}: {e}", header.display()))?;
    let values = header_values(&text);
    let value = |key: &str| values.get(key).map(String::as_str);
    let integer = |key: &str, absent: i64| -> Result<i64, String> {
        match value(key) {
            None => Ok(absent),
            Some(text) => {
                leading_integer(text).ok_or_else(|| format!("{key} {text} is not an integer"))
            }
        }
    };
    let count = |key: &str| -> Result<usize, String> {
        match integer(key, 0)? {
            count if count > 0 => Ok(count as usize),
            _ => Err(format!("the header has no positive {key}")),
        }
    };
    let samples = count("samples")?;
    let lines = count("lines")?;
    let bands = count("bands")?;
    for refused in [
        "envi meta file",
        "envi virtual mosaic",
        "envi spectral library",
    ] {
        if value("file_type").is_some_and(|file_type| file_type.eq_ignore_ascii_case(refused)) {
            return Err(format!(
                "file type {refused} is not a raster, gdal refuses it too"
            ));
        }
    }
    if integer("file_compression", 0)? != 0 {
        return Err("gzip-compressed ENVI data is not read".into());
    }
    if value("major_frame_offsets").is_some() {
        return Err("major frame offsets are not read".into());
    }
    let header_offset = integer("header_offset", 0)?;
    let header_offset = usize::try_from(header_offset)
        .map_err(|_| format!("header offset {header_offset} is negative"))?;
    let format = sample_format(integer("data_type", 1)?)?;
    let big_endian = match value("byte_order") {
        Some(_) => integer("byte_order", 0)? != 0,
        None => cfg!(target_endian = "big"),
    };
    // gdal's ENVI driver takes the interleave from the file extension when the header names none
    let interleave = value("interleave")
        .or(extension)
        .unwrap_or("")
        .to_ascii_lowercase();
    let interleave = match interleave.get(..3) {
        Some("bil") => Interleave::Bil,
        Some("bip") => Interleave::Bip,
        _ => Interleave::Bsq,
    };
    let nodata = value("data_ignore_value")
        .map(|text| nodata_number(text, "data ignore value", format))
        .transpose()?;
    let map_info_text = value("map_info")
        .ok_or("the header has no map info, so the image has no georeferencing")?;
    let geotransform = map_info_geotransform(map_info_text)?;
    let cell_size = served_grid(geotransform).pixel_size;
    let crs = match (configured_crs, value("coordinate_system_string")) {
        (Some(crs), _) => Some(crs),
        (None, Some(text)) => Some(
            Crs::from_esri_wkt(text.trim().trim_start_matches('{').trim_end_matches('}'))
                .map_err(|e| format!("coordinate system string: {e}"))?,
        ),
        (None, None) => named_crs(&list(map_info_text))?,
    };

    let size = format.bytes() as usize;
    let data = std::fs::read(path).map_err(|e| e.to_string())?;
    let needed = cell_count(samples, lines)?
        .checked_mul(bands)
        .and_then(|values| values.checked_mul(size))
        .and_then(|bytes| bytes.checked_add(header_offset));
    if needed.is_none_or(|needed| data.len() < needed) {
        return Err(format!(
            "the file holds {} bytes, fewer than {samples} by {lines} cells in {bands} bands of {size} bytes past a {header_offset} byte header",
            data.len()
        ));
    }
    let (pixel_step, line_step, band_step) = match interleave {
        Interleave::Bsq => (size, size * samples, size * samples * lines),
        Interleave::Bil => (size, size * samples * bands, size * samples),
        Interleave::Bip => (size * bands, size * samples * bands, size),
    };
    let bands = (0..bands)
        .map(|band| {
            let cells = (0..lines)
                .flat_map(|line| (0..samples).map(move |sample| (line, sample)))
                .map(|(line, sample)| {
                    let at =
                        header_offset + band * band_step + line * line_step + sample * pixel_step;
                    &data[at..at + size]
                });
            if format.fits_f64() {
                let values = cells
                    .map(|cell| decoded_sample(cell, format, big_endian))
                    .collect::<Result<_, _>>()?;
                let nodata = nodata.and_then(Nodata::f64);
                return typed_band(format, nodata, (samples, lines), cell_size, values);
            }
            let mut stored = Vec::with_capacity(samples * lines * size);
            cells.for_each(|cell| stored.extend_from_slice(cell));
            if big_endian {
                let part_bytes = if format.is_complex() { size / 2 } else { size };
                stored
                    .chunks_exact_mut(part_bytes)
                    .for_each(<[u8]>::reverse);
            }
            let band = decoded_band(format, None, &stored, samples, lines, cell_size);
            Ok(with_nodata(&band, nodata))
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(DecodedFile {
        nodata: vec![nodata; bands.len()],
        bands,
        geotransform,
        crs,
    })
}
