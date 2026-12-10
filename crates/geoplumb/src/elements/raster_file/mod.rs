use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::Arc;

use futures::future::BoxFuture;
use terrano_core::{SampleFormat, TypedBand};

use crate::bands::{RasterBands, narrowed, picked};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::cog::LevelSampling;
use crate::elements::file_stamp;
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

mod aaigrid;
mod envi;
mod hfa;
mod xyz;

const SQUARE_CELL_TOLERANCE: f64 = 1e-9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RasterFileFormat {
    Aaigrid,
    Xyz,
    Envi,
    Hfa,
}

impl RasterFileFormat {
    pub fn gdal_driver(self) -> &'static str {
        match self {
            RasterFileFormat::Aaigrid => "AAIGrid",
            RasterFileFormat::Xyz => "XYZ",
            RasterFileFormat::Envi => "ENVI",
            RasterFileFormat::Hfa => "HFA",
        }
    }

    pub fn detect(path: &Path) -> Result<Option<RasterFileFormat>> {
        let named = |e: std::io::Error| Error::Source(format!("{}: {e}", path.display()));
        let mut head = Vec::new();
        File::open(path)
            .and_then(|file| file.take(1024).read_to_end(&mut head))
            .map_err(named)?;
        // gdal's GDALAllRegister tries HFA, then AAIGrid, then XYZ, then ENVI
        if head.starts_with(hfa::HEADER_TAG) {
            return Ok(Some(RasterFileFormat::Hfa));
        }
        if aaigrid::starts_with_keyword(&head) {
            return Ok(Some(RasterFileFormat::Aaigrid));
        }
        let extension = path.extension().and_then(|extension| extension.to_str());
        if extension.is_some_and(|extension| extension.eq_ignore_ascii_case("xyz")) {
            return Ok(Some(RasterFileFormat::Xyz));
        }
        if envi::header_path(path).is_some() {
            return Ok(Some(RasterFileFormat::Envi));
        }
        Ok(None)
    }
}

pub struct RasterFile {
    pub bands: Vec<TypedBand>,
    pub nodata: Vec<Option<f64>>,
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
        let read = match format {
            RasterFileFormat::Aaigrid => aaigrid::read(path, configured_crs),
            RasterFileFormat::Xyz => xyz::read(path, configured_crs),
            RasterFileFormat::Envi => envi::read(path, configured_crs),
            RasterFileFormat::Hfa => hfa::read(path, configured_crs),
        };
        read.map_err(|detail| Error::Source(format!("{}: {detail}", path.display())))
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
            .collect();
        Ok(RasterChunk {
            bands: RasterBands::new(bands)?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs,
        })
    }
}

fn square_cell_size(width: f64, height: f64) -> core::result::Result<f64, String> {
    if width <= 0.0 || (width - height).abs() > SQUARE_CELL_TOLERANCE * width {
        return Err(format!(
            "cells are {width} by {height}, the engine takes square cells"
        ));
    }
    Ok(width)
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

fn reserved_values(cells: usize) -> core::result::Result<Vec<f64>, String> {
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
    Ok(narrowed(dtype, width, height, cell_size, values))
}

fn little_endian<const N: usize>(bytes: &[u8], big_endian: bool) -> [u8; N] {
    let mut sample: [u8; N] = bytes[..N].try_into().expect("callers slice whole samples");
    if big_endian {
        sample.reverse();
    }
    sample
}

fn decoded_sample(bytes: &[u8], format: SampleFormat, big_endian: bool) -> f64 {
    match format {
        SampleFormat::U8 => f64::from(bytes[0]),
        SampleFormat::I8 => f64::from(bytes[0] as i8),
        SampleFormat::U16 => f64::from(u16::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::I16 => f64::from(i16::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::U32 => f64::from(u32::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::I32 => f64::from(i32::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::F32 => f64::from(f32::from_le_bytes(little_endian(bytes, big_endian))),
        SampleFormat::F64 => f64::from_le_bytes(little_endian(bytes, big_endian)),
    }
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
        let value_kinds = value_kinds.into();
        let named = |detail: String| Error::Source(format!("{}: {detail}", path.display()));
        let stamp = file_stamp(path);
        let file = RasterFile::read(path, format, crs)?;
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
        Ok(RasterFileSrc {
            file: Arc::new(file),
            band_count,
            crs,
            value_kinds,
            identity,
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
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.file.origin_x,
            origin_y: self.file.origin_y,
            base_resolution: self.file.cell_size,
            chunk_px: 256,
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
