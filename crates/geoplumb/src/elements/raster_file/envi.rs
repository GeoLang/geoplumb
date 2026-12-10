use std::collections::HashMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use terrano_core::SampleFormat;

use super::{RasterFile, cell_count, decoded_sample, square_cell_size, typed_band};
use crate::caps::Crs;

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

fn leading_integer(text: &str) -> Option<i64> {
    let text = text.trim_start();
    let digits = text
        .char_indices()
        .take_while(|&(at, character)| {
            character.is_ascii_digit() || (at == 0 && matches!(character, '-' | '+'))
        })
        .count();
    text[..digits].parse().ok()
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
        6 | 9 => Err(format!(
            "data type {data_type} is complex, which is not read"
        )),
        14 | 15 => Err(format!(
            "data type {data_type} is a 64-bit integer, which is not read"
        )),
        other => Err(format!("data type {other} is not an ENVI data type")),
    }
}

struct MapInfo {
    origin_x: f64,
    origin_y: f64,
    cell_size: f64,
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

fn map_info(value: &str) -> Result<MapInfo, String> {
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
    let cell_size = square_cell_size(number(fields[5])?, number(fields[6])?)?;
    Ok(MapInfo {
        // envi map info places pixel (reference_x, reference_y), counted from 1, at (easting, northing)
        origin_x: easting - (reference_x - 1.0) * cell_size,
        origin_y: northing + (reference_y - 1.0) * cell_size,
        cell_size,
    })
}

pub(super) fn read(path: &Path, configured_crs: Option<Crs>) -> Result<RasterFile, String> {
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
    let nodata = value("data_ignore_value").map(number).transpose()?;
    let map_info_text = value("map_info")
        .ok_or("the header has no map info, so the image has no georeferencing")?;
    let map_info = map_info(map_info_text)?;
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
            let values = (0..lines)
                .flat_map(|line| (0..samples).map(move |sample| (line, sample)))
                .map(|(line, sample)| {
                    let at =
                        header_offset + band * band_step + line * line_step + sample * pixel_step;
                    decoded_sample(&data[at..at + size], format, big_endian)
                })
                .collect();
            typed_band(format, nodata, (samples, lines), map_info.cell_size, values)
        })
        .collect::<Result<Vec<_>, String>>()?;
    Ok(RasterFile {
        nodata: vec![nodata; bands.len()],
        bands,
        origin_x: map_info.origin_x,
        origin_y: map_info.origin_y,
        cell_size: map_info.cell_size,
        crs,
    })
}
