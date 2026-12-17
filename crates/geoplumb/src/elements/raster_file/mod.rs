use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use terrano_core::{Nodata, SampleFormat, TypedBand};

use crate::bands::{RasterBands, narrowed, picked};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField, gdal_type_name,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::cog::LevelSampling;
use crate::elements::file_stamp;
use crate::elements::square_grid::{StoredRaster, served_grid};
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

mod aaigrid;
mod ehdr;
mod envi;
mod hfa;
mod srtmhgt;
mod xyz;

const SQUARE_CELL_TOLERANCE: f64 = 1e-9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterFileFormat {
    Aaigrid,
    Xyz,
    Envi,
    Hfa,
    Srtmhgt,
    Ehdr,
}

impl RasterFileFormat {
    pub fn gdal_driver(self) -> &'static str {
        match self {
            RasterFileFormat::Aaigrid => "AAIGrid",
            RasterFileFormat::Xyz => "XYZ",
            RasterFileFormat::Envi => "ENVI",
            RasterFileFormat::Hfa => "HFA",
            RasterFileFormat::Srtmhgt => "SRTMHGT",
            RasterFileFormat::Ehdr => "EHdr",
        }
    }

    pub fn detect(path: &Path) -> Result<Option<RasterFileFormat>> {
        let named = |e: std::io::Error| Error::Source(format!("{}: {e}", path.display()));
        let mut head = Vec::new();
        File::open(path)
            .and_then(|file| file.take(1024).read_to_end(&mut head))
            .map_err(named)?;
        // gdal's GDALAllRegister tries HFA, then AAIGrid, SRTMHGT, XYZ, ENVI and EHdr
        if head.starts_with(hfa::HEADER_TAG) {
            return Ok(Some(RasterFileFormat::Hfa));
        }
        if aaigrid::starts_with_keyword(&head) {
            return Ok(Some(RasterFileFormat::Aaigrid));
        }
        if srtmhgt::is_tile(path).map_err(|e| Error::Source(format!("{}: {e}", path.display())))? {
            return Ok(Some(RasterFileFormat::Srtmhgt));
        }
        let extension = path.extension().and_then(|extension| extension.to_str());
        if extension.is_some_and(|extension| extension.eq_ignore_ascii_case("xyz")) {
            return Ok(Some(RasterFileFormat::Xyz));
        }
        if envi::header_path(path).is_some() {
            return Ok(Some(RasterFileFormat::Envi));
        }
        if ehdr::header_path(path).is_some() {
            return Ok(Some(RasterFileFormat::Ehdr));
        }
        Ok(None)
    }
}

pub struct RasterFile {
    pub bands: Vec<TypedBand>,
    pub nodata: Vec<Option<Nodata>>,
    pub origin_x: f64,
    pub origin_y: f64,
    pub cell_size: f64,
    pub crs: Option<Crs>,
}

impl RasterFile {
    pub fn read(
        path: &Path,
        format: RasterFileFormat,
        configured_crs: Option<Crs>,
    ) -> Result<RasterFile> {
        RasterFile::read_cells(path, format, configured_crs)?
            .square_cells()
            .map_err(|e| Error::Source(format!("{}: {e}", path.display())))
    }

    pub fn read_cells(
        path: &Path,
        format: RasterFileFormat,
        configured_crs: Option<Crs>,
    ) -> Result<StoredRaster<RasterFile>> {
        let read = match format {
            RasterFileFormat::Aaigrid => aaigrid::read(path, configured_crs),
            RasterFileFormat::Xyz => xyz::read(path, configured_crs),
            RasterFileFormat::Envi => envi::read(path, configured_crs),
            RasterFileFormat::Hfa => hfa::read(path, configured_crs),
            RasterFileFormat::Srtmhgt => srtmhgt::read(path, configured_crs),
            RasterFileFormat::Ehdr => ehdr::read(path, configured_crs),
        };
        read.map(DecodedFile::into_stored_raster)
            .map_err(|detail| Error::Source(format!("{}: {detail}", path.display())))
    }

    pub fn width(&self) -> usize {
        self.bands[0].width()
    }

    pub fn height(&self) -> usize {
        self.bands[0].height()
    }

    fn read_chunk(
        &self,
        req: &WindowReq,
        crs: Crs,
        value_kinds: &BandKinds,
    ) -> Result<RasterChunk> {
        let width = self.width();
        let sampling = LevelSampling::new(
            req,
            (self.origin_x, self.origin_y),
            (self.cell_size, self.cell_size),
            (width, self.height()),
        );
        let (first_column, columns) = (sampling.columns.read_start, sampling.columns.read_len);
        let (first_row, rows) = (sampling.rows.read_start, sampling.rows.read_len);
        let bands = self
            .bands
            .iter()
            .enumerate()
            .map(|(index, band)| {
                let window = picked(band, columns, rows, self.cell_size, |at| {
                    Some((first_row + at / columns) * width + first_column + at % columns)
                });
                sampling.output_band(&window, value_kinds.band(index))
            })
            .collect::<Result<_>>()?;
        Ok(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs,
        })
    }
}

fn cell_sides(width: f64, height: f64) -> core::result::Result<(f64, f64), String> {
    if !(width > 0.0 && height > 0.0) {
        return Err(format!("cells of {width} by {height} have no area"));
    }
    match (width - height).abs() <= SQUARE_CELL_TOLERANCE * width {
        true => Ok((width, width)),
        false => Ok((width, height)),
    }
}

struct DecodedFile {
    bands: Vec<TypedBand>,
    nodata: Vec<Option<Nodata>>,
    geotransform: [f64; 6],
    crs: Option<Crs>,
}

impl DecodedFile {
    fn into_stored_raster(self) -> StoredRaster<RasterFile> {
        let grid = served_grid(self.geotransform);
        StoredRaster {
            cells: RasterFile {
                bands: self.bands,
                nodata: self.nodata,
                origin_x: grid.origin_x,
                origin_y: grid.origin_y,
                cell_size: grid.pixel_size,
                crs: self.crs,
            },
            geotransform: self.geotransform,
        }
    }
}

fn cell_count(width: usize, height: usize) -> core::result::Result<usize, String> {
    // gdal's GDALCheckDatasetDimensions refuses a side past the largest 32-bit signed integer
    let largest_side = i32::MAX as usize;
    if width > largest_side || height > largest_side {
        return Err(format!(
            "{width} by {height} cells is past gdal's limit of {largest_side} a side"
        ));
    }
    width
        .checked_mul(height)
        .ok_or_else(|| format!("{width} by {height} cells overflow the address space"))
}

fn reserved_values<T>(cells: usize) -> core::result::Result<Vec<T>, String> {
    let mut values = Vec::new();
    values
        .try_reserve_exact(cells)
        .map_err(|e| format!("{cells} values do not fit in memory: {e}"))?;
    Ok(values)
}

fn typed_band(
    format: SampleFormat,
    nodata: Option<f64>,
    (width, height): (usize, usize),
    cell_size: f64,
    mut values: Vec<f64>,
) -> core::result::Result<TypedBand, String> {
    let dtype = Dtype::from_format(format, nodata).map_err(|e| e.to_string())?;
    if let Some(nodata) = nodata {
        let absent = |value: f64| match format {
            SampleFormat::F32 => value as f32 == nodata as f32,
            _ => value == nodata,
        };
        for value in values.iter_mut().filter(|value| absent(**value)) {
            *value = f64::NAN;
        }
    }
    narrowed(dtype, width, height, cell_size, values).map_err(|e| e.to_string())
}

fn little_endian<const N: usize>(bytes: &[u8], big_endian: bool) -> [u8; N] {
    let mut sample: [u8; N] = bytes[..N].try_into().expect("callers slice whole samples");
    if big_endian {
        sample.reverse();
    }
    sample
}

fn decoded_sample(
    bytes: &[u8],
    format: SampleFormat,
    big_endian: bool,
) -> core::result::Result<f64, String> {
    Ok(match format {
        SampleFormat::U8 => f64::from(bytes[0]),
        SampleFormat::I8 => f64::from(bytes[0] as i8),
        SampleFormat::U16 => f64::from(u16::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::I16 => f64::from(i16::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::U32 => f64::from(u32::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::I32 => f64::from(i32::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::F32 => f64::from(f32::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::F64 => f64::from_le_bytes(little_endian(bytes, big_endian)),
        SampleFormat::I64
        | SampleFormat::U64
        | SampleFormat::CI16
        | SampleFormat::CI32
        | SampleFormat::CF32
        | SampleFormat::CF64 => {
            return Err(format!("{} does not fit an f64", gdal_type_name(format)));
        }
    })
}

fn number(text: &str) -> core::result::Result<f64, String> {
    // gdal's CPLAtofM takes a comma as the decimal point too
    text.replace(',', ".")
        .parse()
        .map_err(|_| format!("{text} is not a number"))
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

fn arc_info_crs(prj: &str) -> core::result::Result<Crs, String> {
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
    let keyword_number = |keyword: &str| -> core::result::Result<f64, String> {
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

fn prj_crs(path: &Path) -> core::result::Result<Option<Crs>, String> {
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

pub struct RasterFileSrc {
    file: Arc<RasterFile>,
    band_count: u16,
    crs: Crs,
    value_kinds: BandKinds,
    identity: String,
}

impl RasterFileSrc {
    pub fn open(
        path: &Path,
        format: RasterFileFormat,
        crs: Option<Crs>,
        value_kinds: impl Into<BandKinds>,
    ) -> Result<RasterFileSrc> {
        RasterFileSrc::open_cells(path, format, crs, value_kinds)?.square_cells()
    }

    pub fn open_cells(
        path: &Path,
        format: RasterFileFormat,
        crs: Option<Crs>,
        value_kinds: impl Into<BandKinds>,
    ) -> Result<StoredRaster<RasterFileSrc>> {
        let value_kinds = value_kinds.into();
        let named = |detail: String| Error::Source(format!("{}: {detail}", path.display()));
        let stamp = file_stamp(path);
        let StoredRaster {
            cells: file,
            geotransform,
        } = RasterFile::read_cells(path, format, crs)?;
        let band_count = u16::try_from(file.bands.len()).map_err(|_| {
            named(format!(
                "{} bands is more than a chunk carries",
                file.bands.len()
            ))
        })?;
        if !value_kinds.fits(file.bands.len()) {
            return Err(named(format!(
                "{value_kinds:?} does not fit the {} bands of the file",
                file.bands.len()
            )));
        }
        let Some(crs) = file.crs.clone() else {
            return Err(named(format!(
                "the {} file gives no crs geoplumb reads, name one with crs",
                format.gdal_driver()
            )));
        };
        let identity = format!(
            "RasterFileSrc path={path:?} format={format:?} crs={crs:?} value_kinds={value_kinds:?} {stamp}"
        );
        Ok(StoredRaster {
            cells: RasterFileSrc {
                file: Arc::new(file),
                band_count,
                crs,
                value_kinds,
                identity,
            },
            geotransform,
        })
    }
}

impl Source for RasterFileSrc {
    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn constraint(&self) -> Constraint {
        let bands = &self.file.bands;
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from_bands(
                bands.iter().map(Dtype::of).collect(),
            )),
            bands: SetField::one(self.band_count),
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.file.cell_size),
            chunk_px: SetField::Any,
            value_kinds: SetField::one(self.value_kinds.clone()),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.file.origin_x,
            origin_y: self.file.origin_y,
            base_resolution: self.file.cell_size,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        let file = &self.file;
        Some(Bbox::new(
            file.origin_x,
            file.origin_y - file.height() as f64 * file.cell_size,
            file.origin_x + file.width() as f64 * file.cell_size,
            file.origin_y,
        ))
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let file = self.file.clone();
        let crs = self.crs.clone();
        let value_kinds = self.value_kinds.clone();
        let req = *req;
        Box::pin(async move {
            crate::engine::offload(move || {
                file.read_chunk(&req, crs, &value_kinds).map(Chunk::Raster)
            })
            .await
        })
    }
}
