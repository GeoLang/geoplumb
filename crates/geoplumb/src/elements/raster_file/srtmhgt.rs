use std::fs::File;
use std::io::Read;
use std::path::Path;

use terrano_core::{Nodata, SampleFormat};

use super::{DecodedFile, cell_sides, decoded_sample, typed_band};
use crate::caps::Crs;
use crate::elements::square_grid::served_grid;

// gdal's SRTMHGT driver opens a tile only at one of these columns, rows and sample formats
const TILE_LAYOUTS: [(usize, usize, SampleFormat); 6] = [
    (1201, 1201, SampleFormat::I16),
    (1801, 3601, SampleFormat::I16),
    (3601, 3601, SampleFormat::U8),
    (3601, 3601, SampleFormat::I16),
    (3601, 3601, SampleFormat::F32),
    (7201, 7201, SampleFormat::I16),
];

const SRTM_NODATA: f64 = -32768.0;

fn tile_bytes((columns, rows, format): (usize, usize, SampleFormat)) -> u64 {
    (columns * rows * format.bytes() as usize) as u64
}

fn tile_layout(bytes: u64) -> Option<(usize, usize, SampleFormat)> {
    TILE_LAYOUTS
        .into_iter()
        .find(|&layout| tile_bytes(layout) == bytes)
}

struct TileName {
    south_west_lat: i32,
    south_west_lon: i32,
    archive_member: Option<String>,
}

fn tile_name(path: &Path) -> Option<TileName> {
    let name = path.file_name()?.to_str()?;
    let lower = name.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    if bytes.len() < 11 || bytes[7] != b'.' {
        return None;
    }
    let digits = |range: std::ops::Range<usize>| -> Option<i32> {
        let text = lower.get(range)?;
        text.bytes()
            .all(|byte| byte.is_ascii_digit())
            .then(|| text.parse().ok())?
    };
    let south_west_lat = match bytes[0] {
        b'n' => digits(1..3)?,
        b's' => -digits(1..3)?,
        _ => return None,
    };
    let south_west_lon = match bytes[3] {
        b'e' => digits(4..7)?,
        b'w' => -digits(4..7)?,
        _ => return None,
    };
    // gdal's SRTMHGT driver opens the tile named by the first seven characters inside these archives
    let archive_member = if lower.ends_with(".hgt.zip") {
        Some(format!("{}.hgt", &name[..7]))
    } else if lower.ends_with(".srtmswbd.raw.zip") {
        Some(format!("{}.raw", &name[..7]))
    } else if [".hgt", ".hgts", ".err", ".img", ".num", ".raw", ".swb"]
        .iter()
        .any(|extension| lower.ends_with(extension))
    {
        None
    } else {
        return None;
    };
    Some(TileName {
        south_west_lat,
        south_west_lon,
        archive_member,
    })
}

fn archive_member_size(path: &Path, member: &str) -> Result<Option<u64>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    match archive.by_name(member) {
        Ok(entry) => Ok(Some(entry.size())),
        Err(zip::result::ZipError::FileNotFound) => Ok(None),
        Err(e) => Err(e.to_string()),
    }
}

pub(super) fn is_tile(path: &Path) -> Result<bool, String> {
    let Some(name) = tile_name(path) else {
        return Ok(false);
    };
    let bytes = match &name.archive_member {
        None => std::fs::metadata(path).map_err(|e| e.to_string())?.len(),
        Some(member) => match archive_member_size(path, member)? {
            Some(bytes) => bytes,
            None => return Ok(false),
        },
    };
    Ok(tile_layout(bytes).is_some())
}

fn archive_member_bytes(path: &Path, member: &str) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let mut archive = zip::ZipArchive::new(file).map_err(|e| e.to_string())?;
    let entry = archive
        .by_name(member)
        .map_err(|e| format!("{member} in the archive: {e}"))?;
    let largest_tile = TILE_LAYOUTS
        .into_iter()
        .map(tile_bytes)
        .max()
        .expect("TILE_LAYOUTS lists tiles");
    let mut bytes = Vec::new();
    // zip entries declare their size in a header that can understate the inflated data
    entry
        .take(largest_tile + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("{member} in the archive: {e}"))?;
    Ok(bytes)
}

pub(super) fn read(path: &Path, configured_crs: Option<Crs>) -> Result<DecodedFile, String> {
    let name = tile_name(path).ok_or(
        "the name is not an SRTM tile name such as N46E007.hgt, which gives the tile's corner",
    )?;
    let data = match &name.archive_member {
        None => std::fs::read(path).map_err(|e| e.to_string())?,
        Some(member) => archive_member_bytes(path, member)?,
    };
    let (columns, rows, format) = tile_layout(data.len() as u64)
        .ok_or_else(|| format!("{} bytes is not the size of an SRTM tile", data.len()))?;
    let (cell_width, cell_height) =
        cell_sides(1.0 / (columns - 1) as f64, 1.0 / (rows - 1) as f64)?;
    // srtm cell centers sit on whole degrees, so the grid reaches half a cell past the tile's edges
    let geotransform = [
        f64::from(name.south_west_lon) - 0.5 / (columns - 1) as f64,
        cell_width,
        0.0,
        f64::from(name.south_west_lat) + 1.0 + 0.5 / (rows - 1) as f64,
        0.0,
        -cell_height,
    ];
    let cell_size = served_grid(geotransform).pixel_size;
    let nodata = (format != SampleFormat::U8).then_some(SRTM_NODATA);
    let values = data
        .chunks_exact(format.bytes() as usize)
        .map(|sample| decoded_sample(sample, format, true))
        .collect::<Result<_, _>>()?;
    let band = typed_band(format, nodata, (columns, rows), cell_size, values)?;
    let crs = match configured_crs {
        Some(crs) => crs,
        None => Crs::from_epsg(4326).map_err(|e| e.to_string())?,
    };
    Ok(DecodedFile {
        bands: vec![band],
        nodata: vec![nodata.map(Nodata::F64)],
        geotransform,
        crs: Some(crs),
    })
}
