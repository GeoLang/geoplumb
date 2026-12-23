use std::borrow::Cow;
use std::ops::Range;
use std::sync::OnceLock;

use rayon::prelude::*;
use terrano_core::{Complex, Nodata, Raster, Sample as _, SampleFormat, SampleGrid, TypedBand};

use crate::caps::{Dtype, gdal_type_name};
use crate::error::{Error, Result};
use crate::resample::mapped_in_parallel;

#[derive(Debug, Clone)]
pub struct RasterBands {
    bands: Vec<TypedBand>,
    mask: Option<TypedBand>,
}

impl RasterBands {
    pub fn new(bands: Vec<TypedBand>) -> Result<RasterBands> {
        let first = bands.first().ok_or_else(|| {
            terrano_core::Error::InvalidInput("a raster chunk needs at least one band".into())
        })?;
        let (width, height) = (first.width(), first.height());
        for (index, band) in bands.iter().enumerate().skip(1) {
            if (band.width(), band.height()) != (width, height) {
                return Err(terrano_core::Error::InvalidInput(format!(
                    "band {index} is {}x{}, first band is {width}x{height}",
                    band.width(),
                    band.height()
                ))
                .into());
            }
        }
        Ok(RasterBands { bands, mask: None })
    }

    // gdal mask bands hold 255 where every band of a cell is valid and 0 where none is
    pub fn with_mask(bands: Vec<TypedBand>, mask: TypedBand) -> Result<RasterBands> {
        let unmasked = RasterBands::new(bands)?;
        if !matches!(mask, TypedBand::U8 { nodata: None, .. }) {
            return Err(Error::InvalidGraph(format!(
                "a mask band holds bytes without nodata, not {:?}",
                Dtype::of(&mask)
            )));
        }
        if (mask.width(), mask.height()) != (unmasked.width(), unmasked.height()) {
            return Err(Error::InvalidGraph(format!(
                "the mask is {}x{}, the bands are {}x{}",
                mask.width(),
                mask.height(),
                unmasked.width(),
                unmasked.height()
            )));
        }
        Ok(RasterBands {
            mask: Some(mask),
            ..unmasked
        })
    }

    pub fn mask(&self) -> Option<&TypedBand> {
        self.mask.as_ref()
    }

    pub(crate) fn mask_or_all_valid(&self) -> Cow<'_, TypedBand> {
        match &self.mask {
            Some(mask) => Cow::Borrowed(mask),
            None => Cow::Owned(u8::build(
                self.width(),
                self.height(),
                self.bands[0].cell_size(),
                vec![u8::MAX; self.width() * self.height()],
                None,
            )),
        }
    }

    pub(crate) fn is_masked_at(&self, index: usize) -> bool {
        matches!(&self.mask, Some(TypedBand::U8 { samples, .. }) if samples.values()[index] == 0)
    }

    pub fn from_rasters(rasters: Vec<Raster>) -> Result<RasterBands> {
        RasterBands::new(rasters.into_iter().map(TypedBand::F64).collect())
    }

    pub fn band_count(&self) -> usize {
        self.bands.len()
    }

    pub fn width(&self) -> usize {
        self.bands[0].width()
    }

    pub fn height(&self) -> usize {
        self.bands[0].height()
    }

    pub fn band(&self, index: usize) -> Option<&TypedBand> {
        self.bands.get(index)
    }

    pub fn bands(&self) -> &[TypedBand] {
        &self.bands
    }

    pub fn into_bands(self) -> Vec<TypedBand> {
        self.bands
    }

    pub fn into_rasters(self) -> Result<Vec<Raster>> {
        self.bands
            .into_iter()
            .map(|band| match band {
                TypedBand::F64(raster) => Ok(raster),
                narrow => Ok(narrow.to_raster()?.into_owned()),
            })
            .collect()
    }

    pub(crate) fn refuse_resampling_copy_only_cells(&self) -> Result<()> {
        let mut formats = self.bands.iter().map(TypedBand::format);
        match formats.find(|format| !format.fits_f64()) {
            None => Ok(()),
            Some(copy_only) => Err(Error::InvalidGraph(format!(
                "{} cells are copied and not resampled, so the output needs the file's own pixel \
                 grid or a whole multiple of it",
                gdal_type_name(copy_only)
            ))),
        }
    }

    pub fn byte_size(&self) -> usize {
        self.bands
            .iter()
            .chain(&self.mask)
            .map(|band| band.width() * band.height() * band.format().bytes() as usize)
            .sum()
    }
}

pub(crate) trait Cell: terrano_core::Sample + Send + Sync + 'static {
    fn view(band: &TypedBand) -> Option<(&[Self], Option<Self::Nodata>)>;

    fn build(
        width: usize,
        height: usize,
        cell_size: f64,
        values: Vec<Self>,
        nodata: Option<Self::Nodata>,
    ) -> TypedBand;

    fn is_absent(self, nodata: Option<Self::Nodata>) -> bool {
        nodata.is_some_and(|nodata| self.is_nodata(nodata))
    }

    fn fill(nodata: Option<Self::Nodata>) -> Self {
        // gdal fills integer cells outside the image with nodata, or zero without one
        nodata.map_or(Self::ABSENT_WITHOUT_NODATA, Self::of_nodata)
    }
}

pub(crate) trait Sample: Cell<Nodata = Self> {
    fn widen(self) -> f64;

    fn narrow(value: f64, nodata: Option<Self>) -> Self;

    fn saturate(value: f64) -> Self;
}

macro_rules! sentinel_cell {
    ($($sample:ty => $variant:ident),*) => {$(
        impl Cell for $sample {
            fn view(band: &TypedBand) -> Option<(&[Self], Option<Self::Nodata>)> {
                match band {
                    TypedBand::$variant { samples, nodata } => Some((samples.values(), *nodata)),
                    _ => None,
                }
            }

            fn build(
                width: usize,
                height: usize,
                cell_size: f64,
                values: Vec<Self>,
                nodata: Option<Self::Nodata>,
            ) -> TypedBand {
                let samples = SampleGrid::new(width, height, cell_size, values)
                    .expect("callers size the values to width times height");
                TypedBand::$variant { samples, nodata }
            }
        }
    )*};
}

sentinel_cell!(
    u8 => U8, i8 => I8, u16 => U16, i16 => I16, u32 => U32, i32 => I32, i64 => I64, u64 => U64,
    Complex<i16> => CI16, Complex<i32> => CI32, Complex<f32> => CF32, Complex<f64> => CF64
);

macro_rules! integer_sample {
    ($($sample:ty),*) => {$(
        impl Sample for $sample {
            fn widen(self) -> f64 {
                f64::from(self)
            }

            fn narrow(value: f64, nodata: Option<Self>) -> Self {
                if value.is_nan() {
                    return Self::fill(nodata);
                }
                // gdal's warp kernel rounds halves up, and rust float to integer casts saturate at the type's range
                let narrowed = (value + 0.5).floor() as Self;
                // gdal's warp kernel moves a valid value off the nodata one step down, or up at the minimum
                match nodata {
                    Some(sentinel) if narrowed == sentinel && sentinel == Self::MIN => narrowed + 1,
                    Some(sentinel) if narrowed == sentinel => narrowed - 1,
                    _ => narrowed,
                }
            }

            fn saturate(value: f64) -> Self {
                // rust float to integer casts truncate, saturate at the type's range and turn nan into zero
                value as Self
            }
        }
    )*};
}

integer_sample!(u8, i8, u16, i16, u32, i32);

impl Cell for f32 {
    fn view(band: &TypedBand) -> Option<(&[Self], Option<Self>)> {
        match band {
            TypedBand::F32(samples) => Some((samples.values(), None)),
            _ => None,
        }
    }

    fn build(
        width: usize,
        height: usize,
        cell_size: f64,
        values: Vec<Self>,
        _nodata: Option<Self>,
    ) -> TypedBand {
        TypedBand::F32(
            SampleGrid::new(width, height, cell_size, values)
                .expect("callers size the values to width times height"),
        )
    }

    fn is_absent(self, _nodata: Option<Self>) -> bool {
        self.is_nan()
    }
}

impl Sample for f32 {
    fn widen(self) -> f64 {
        f64::from(self)
    }

    fn narrow(value: f64, _nodata: Option<Self>) -> Self {
        value as f32
    }

    fn saturate(value: f64) -> Self {
        value as f32
    }
}

impl Cell for f64 {
    fn view(band: &TypedBand) -> Option<(&[Self], Option<Self>)> {
        match band {
            TypedBand::F64(raster) => Some((raster.data(), Some(raster.nodata))),
            _ => None,
        }
    }

    fn build(
        width: usize,
        height: usize,
        cell_size: f64,
        values: Vec<Self>,
        nodata: Option<Self>,
    ) -> TypedBand {
        TypedBand::F64(
            Raster::from_vec(width, height, values, cell_size, nodata.unwrap_or(f64::NAN))
                .expect("callers size the values to width times height"),
        )
    }

    fn is_absent(self, nodata: Option<Self>) -> bool {
        self.is_nan() || Some(self) == nodata
    }
}

impl Sample for f64 {
    fn widen(self) -> f64 {
        self
    }

    fn narrow(value: f64, _nodata: Option<Self>) -> Self {
        value
    }

    fn saturate(value: f64) -> Self {
        value
    }
}

macro_rules! by_format {
    ($format:expr, $function:ident($($argument:expr),* $(,)?)) => {
        match $format {
            SampleFormat::U8 => $function::<u8>($($argument),*),
            SampleFormat::I8 => $function::<i8>($($argument),*),
            SampleFormat::U16 => $function::<u16>($($argument),*),
            SampleFormat::I16 => $function::<i16>($($argument),*),
            SampleFormat::U32 => $function::<u32>($($argument),*),
            SampleFormat::I32 => $function::<i32>($($argument),*),
            SampleFormat::F32 => $function::<f32>($($argument),*),
            SampleFormat::F64 => $function::<f64>($($argument),*),
            SampleFormat::I64 => $function::<i64>($($argument),*),
            SampleFormat::U64 => $function::<u64>($($argument),*),
            SampleFormat::CI16 => $function::<Complex<i16>>($($argument),*),
            SampleFormat::CI32 => $function::<Complex<i32>>($($argument),*),
            SampleFormat::CF32 => $function::<Complex<f32>>($($argument),*),
            SampleFormat::CF64 => $function::<Complex<f64>>($($argument),*),
        }
    };
}

fn no_f64_path(format: SampleFormat) -> Error {
    Error::InvalidGraph(format!(
        "{} cells do not fit an f64, which this step computes in",
        gdal_type_name(format)
    ))
}

macro_rules! by_f64_format {
    ($format:expr, $function:ident($($argument:expr),* $(,)?)) => {
        match $format {
            SampleFormat::U8 => Ok($function::<u8>($($argument),*)),
            SampleFormat::I8 => Ok($function::<i8>($($argument),*)),
            SampleFormat::U16 => Ok($function::<u16>($($argument),*)),
            SampleFormat::I16 => Ok($function::<i16>($($argument),*)),
            SampleFormat::U32 => Ok($function::<u32>($($argument),*)),
            SampleFormat::I32 => Ok($function::<i32>($($argument),*)),
            SampleFormat::F32 => Ok($function::<f32>($($argument),*)),
            SampleFormat::F64 => Ok($function::<f64>($($argument),*)),
            other @ (SampleFormat::I64
            | SampleFormat::U64
            | SampleFormat::CI16
            | SampleFormat::CI32
            | SampleFormat::CF32
            | SampleFormat::CF64) => Err(no_f64_path(other)),
        }
    };
}

fn gathered_samples<T: Cell>(
    sources: &[&TypedBand],
    width: usize,
    height: usize,
    cell_size: f64,
    pick: &impl Fn(usize) -> Option<(usize, usize)>,
) -> TypedBand {
    let views: Vec<(&[T], Option<T::Nodata>)> = sources
        .iter()
        .map(|band| T::view(band).expect("callers pass bands of one format"))
        .collect();
    let nodata = views[0].1;
    let fill = T::fill(nodata);
    let values = (0..width * height)
        .map(|index| match pick(index) {
            Some((source, at)) => views[source].0[at],
            None => fill,
        })
        .collect();
    T::build(width, height, cell_size, values, nodata)
}

pub(crate) fn picked(
    band: &TypedBand,
    width: usize,
    height: usize,
    cell_size: f64,
    pick: impl Fn(usize) -> Option<usize>,
) -> TypedBand {
    let sources = [band];
    let pick = |index| pick(index).map(|at| (0, at));
    by_format!(
        band.format(),
        gathered_samples(&sources, width, height, cell_size, &pick)
    )
}

fn shared_dtype<'a>(mut bands: impl Iterator<Item = &'a TypedBand>) -> Result<Dtype> {
    let dtype = Dtype::of(bands.next().expect("callers pass at least one band"));
    match bands.find(|band| Dtype::of(band) != dtype) {
        Some(other) => Err(Error::InvalidGraph(format!(
            "bands of {dtype:?} and {:?} cannot fill one band",
            Dtype::of(other)
        ))),
        None => Ok(dtype),
    }
}

pub(crate) fn gathered(
    sources: &[&TypedBand],
    width: usize,
    height: usize,
    cell_size: f64,
    pick: impl Fn(usize) -> Option<(usize, usize)>,
) -> Result<TypedBand> {
    let dtype = shared_dtype(sources.iter().copied())?;
    Ok(by_format!(
        dtype.format(),
        gathered_samples(sources, width, height, cell_size, &pick)
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct PixelOffset {
    pub(crate) col: isize,
    pub(crate) row: isize,
}

struct PlacedRows<'a, T> {
    samples: &'a [T],
    width: usize,
    offset: PixelOffset,
    columns: Range<usize>,
    rows: Range<usize>,
}

static ROW_COPY_POOL: OnceLock<(u32, rayon::ThreadPool)> = OnceLock::new();

fn mosaicked_samples<T: Cell>(
    sources: &[(&TypedBand, PixelOffset)],
    width: usize,
    height: usize,
    cell_size: f64,
) -> TypedBand {
    let nodata = T::view(sources[0].0)
        .expect("callers pass bands of one format")
        .1;
    let mut values = vec![T::fill(nodata); width * height];
    let placed: Vec<PlacedRows<T>> = sources
        .iter()
        .filter_map(|(band, offset)| {
            let first_col = (-offset.col).max(0) as usize;
            let end_col = (width as isize - offset.col).clamp(0, band.width() as isize) as usize;
            let first_row = (-offset.row).max(0) as usize;
            let end_row = (height as isize - offset.row).clamp(0, band.height() as isize) as usize;
            (first_col < end_col).then_some(PlacedRows {
                samples: T::view(band).expect("callers pass bands of one format").0,
                width: band.width(),
                offset: *offset,
                columns: first_col..end_col,
                rows: first_row..end_row,
            })
        })
        .collect();
    if width > 0 {
        let copy_row = |(out_row, out): (usize, &mut [T])| {
            for placed in &placed {
                let source_row = out_row as isize - placed.offset.row;
                if source_row < 0 || !placed.rows.contains(&(source_row as usize)) {
                    continue;
                }
                let source_start = source_row as usize * placed.width;
                let out_start = (placed.columns.start as isize + placed.offset.col) as usize;
                out[out_start..out_start + placed.columns.len()].copy_from_slice(
                    &placed.samples
                        [source_start + placed.columns.start..source_start + placed.columns.end],
                );
            }
        };
        let (pool_process, pool) = ROW_COPY_POOL.get_or_init(|| {
            let pool = rayon::ThreadPoolBuilder::new()
                .build()
                .expect("rayon starts the row copy threads");
            (std::process::id(), pool)
        });
        // rayon pool threads are absent in a forked python worker, so a parallel copy there never finishes
        if *pool_process == std::process::id() {
            pool.install(|| values.par_chunks_mut(width).enumerate().for_each(copy_row));
        } else {
            values.chunks_mut(width).enumerate().for_each(copy_row);
        }
    }
    T::build(width, height, cell_size, values, nodata)
}

pub(crate) fn mosaicked(
    sources: &[(&TypedBand, PixelOffset)],
    width: usize,
    height: usize,
    cell_size: f64,
) -> Result<TypedBand> {
    let dtype = shared_dtype(sources.iter().map(|(band, _)| *band))?;
    Ok(by_format!(
        dtype.format(),
        mosaicked_samples(sources, width, height, cell_size)
    ))
}

pub(crate) struct NearestSource<'a> {
    pub(crate) band: &'a TypedBand,
    pub(crate) nodata: Option<Nodata>,
    pub(crate) columns: Vec<Option<usize>>,
    pub(crate) rows: Vec<Option<usize>>,
}

fn overlaid_samples<T: Cell>(under: &TypedBand, source: &NearestSource<'_>) -> TypedBand {
    let (under_values, nodata) = T::view(under).expect("dispatched on the band's own format");
    let (cells, _) = T::view(source.band).expect("callers pass a source of the band's format");
    let source_nodata = source.nodata.and_then(T::nodata);
    let mut values = under_values.to_vec();
    for (out_row, row) in values.chunks_exact_mut(under.width()).zip(&source.rows) {
        let Some(row) = row else {
            continue;
        };
        for (out, column) in out_row.iter_mut().zip(&source.columns) {
            let Some(column) = column else {
                continue;
            };
            let cell = cells[row * source.band.width() + column];
            if !cell.is_absent(source_nodata) {
                *out = cell;
            }
        }
    }
    let (width, height) = (under.width(), under.height());
    T::build(width, height, under.cell_size(), values, nodata)
}

pub(crate) fn overlaid(under: &TypedBand, source: &NearestSource<'_>) -> TypedBand {
    by_format!(under.format(), overlaid_samples(under, source))
}

fn narrowed_to<T: Sample>(
    nodata: Option<T>,
    width: usize,
    height: usize,
    cell_size: f64,
    values: Vec<f64>,
) -> TypedBand {
    let samples = values
        .into_iter()
        .map(|value| T::narrow(value, nodata))
        .collect();
    T::build(width, height, cell_size, samples, nodata)
}

pub(crate) fn narrowed(
    dtype: Dtype,
    width: usize,
    height: usize,
    cell_size: f64,
    values: Vec<f64>,
) -> Result<TypedBand> {
    Ok(match dtype {
        Dtype::U8 { nodata } => narrowed_to(nodata, width, height, cell_size, values),
        Dtype::I8 { nodata } => narrowed_to(nodata, width, height, cell_size, values),
        Dtype::U16 { nodata } => narrowed_to(nodata, width, height, cell_size, values),
        Dtype::I16 { nodata } => narrowed_to(nodata, width, height, cell_size, values),
        Dtype::U32 { nodata } => narrowed_to(nodata, width, height, cell_size, values),
        Dtype::I32 { nodata } => narrowed_to(nodata, width, height, cell_size, values),
        Dtype::F32 => narrowed_to::<f32>(None, width, height, cell_size, values),
        Dtype::F64 => narrowed_to::<f64>(None, width, height, cell_size, values),
        Dtype::I64 { .. }
        | Dtype::U64 { .. }
        | Dtype::CI16 { .. }
        | Dtype::CI32 { .. }
        | Dtype::CF32 { .. }
        | Dtype::CF64 { .. } => return Err(no_f64_path(dtype.format())),
    })
}

fn saturated_to<T: Sample>(
    nodata: Option<T>,
    width: usize,
    height: usize,
    cell_size: f64,
    values: Vec<f64>,
) -> TypedBand {
    let samples = values.into_iter().map(T::saturate).collect();
    T::build(width, height, cell_size, samples, nodata)
}

pub(crate) fn saturated(
    dtype: Dtype,
    width: usize,
    height: usize,
    cell_size: f64,
    values: Vec<f64>,
) -> Result<TypedBand> {
    Ok(match dtype {
        Dtype::U8 { nodata } => saturated_to(nodata, width, height, cell_size, values),
        Dtype::I8 { nodata } => saturated_to(nodata, width, height, cell_size, values),
        Dtype::U16 { nodata } => saturated_to(nodata, width, height, cell_size, values),
        Dtype::I16 { nodata } => saturated_to(nodata, width, height, cell_size, values),
        Dtype::U32 { nodata } => saturated_to(nodata, width, height, cell_size, values),
        Dtype::I32 { nodata } => saturated_to(nodata, width, height, cell_size, values),
        Dtype::F32 => saturated_to::<f32>(None, width, height, cell_size, values),
        Dtype::F64 => saturated_to::<f64>(None, width, height, cell_size, values),
        Dtype::I64 { .. }
        | Dtype::U64 { .. }
        | Dtype::CI16 { .. }
        | Dtype::CI32 { .. }
        | Dtype::CF32 { .. }
        | Dtype::CF64 { .. } => return Err(no_f64_path(dtype.format())),
    })
}

pub(crate) fn narrowed_raster(dtype: Dtype, raster: &Raster) -> Result<TypedBand> {
    let values = raster
        .data()
        .iter()
        .map(|&value| {
            if raster.is_nodata(value) {
                f64::NAN
            } else {
                value
            }
        })
        .collect();
    narrowed(
        dtype,
        raster.width(),
        raster.height(),
        raster.cell_size,
        values,
    )
}

fn narrowed_like_samples<T: Sample>(
    like: &TypedBand,
    width: usize,
    height: usize,
    cell_size: f64,
    values: Vec<f64>,
) -> TypedBand {
    let (_, nodata) = T::view(like).expect("dispatched on the band's own format");
    narrowed_to(nodata, width, height, cell_size, values)
}

pub(crate) fn narrowed_like(
    like: &TypedBand,
    width: usize,
    height: usize,
    cell_size: f64,
    values: Vec<f64>,
) -> Result<TypedBand> {
    by_f64_format!(
        like.format(),
        narrowed_like_samples(like, width, height, cell_size, values)
    )
}

fn narrowed_cells_samples<T: Sample + Default>(
    like: &TypedBand,
    width: usize,
    height: usize,
    cell_size: f64,
    value: &(impl Fn(usize) -> Option<f64> + Sync),
) -> TypedBand {
    let (_, nodata) = T::view(like).expect("dispatched on the band's own format");
    let samples = mapped_in_parallel(
        width * height,
        || (),
        |_, index| value(index).map_or(T::fill(nodata), |value| T::narrow(value, nodata)),
    );
    T::build(width, height, cell_size, samples, nodata)
}

pub(crate) fn narrowed_cells(
    like: &TypedBand,
    width: usize,
    height: usize,
    cell_size: f64,
    value: impl Fn(usize) -> Option<f64> + Sync,
) -> Result<TypedBand> {
    by_f64_format!(
        like.format(),
        narrowed_cells_samples(like, width, height, cell_size, &value)
    )
}

fn masked_samples<T: Cell>(band: &TypedBand, keep: &[bool], cell_size: f64) -> Result<TypedBand> {
    let (values, nodata) = T::view(band).expect("dispatched on the band's own format");
    let float = T::FORMAT.is_float();
    let masked_nodata = if float { None } else { nodata };
    if !float && masked_nodata.is_none() && keep.contains(&false) {
        return Err(Error::InvalidGraph(format!(
            "a {} band with no nodata value has no way to mark a masked cell",
            band.format().name()
        )));
    }
    let absent = T::fill(masked_nodata);
    let masked = values
        .iter()
        .zip(keep)
        .map(|(&value, &keep)| {
            if keep && !value.is_absent(nodata) {
                value
            } else {
                absent
            }
        })
        .collect();
    Ok(T::build(
        band.width(),
        band.height(),
        cell_size,
        masked,
        masked_nodata,
    ))
}

pub(crate) fn masked(band: &TypedBand, keep: &[bool], cell_size: f64) -> Result<TypedBand> {
    by_format!(band.format(), masked_samples(band, keep, cell_size))
}

macro_rules! f64_cells {
    ($($variant:ident => $sample:ty),*) => {
        #[derive(Clone, Copy)]
        pub(crate) enum F64Cells<'a> {
            $($variant(&'a [$sample], Option<$sample>)),*
        }

        impl F64Cells<'_> {
            pub(crate) fn value(&self, index: usize) -> Option<f64> {
                match *self {
                    $(F64Cells::$variant(values, nodata) => {
                        let value = values[index];
                        (!value.is_absent(nodata)).then(|| Sample::widen(value))
                    })*
                }
            }

            pub(crate) fn finite_value(&self, index: usize) -> Option<f64> {
                self.value(index).filter(|value| value.is_finite())
            }
        }

        pub(crate) fn f64_cells(band: &TypedBand) -> Result<F64Cells<'_>> {
            $(if let Some((values, nodata)) = <$sample>::view(band) {
                return Ok(F64Cells::$variant(values, nodata));
            })*
            Err(no_f64_path(band.format()))
        }
    };
}

f64_cells!(
    U8 => u8, I8 => i8, U16 => u16, I16 => i16, U32 => u32, I32 => i32, F32 => f32, F64 => f64
);

pub(crate) fn absent_band(dtype: Dtype, width: usize, height: usize, cell_size: f64) -> TypedBand {
    fn filled<T: Cell>(
        nodata: Option<Nodata>,
        width: usize,
        height: usize,
        cell_size: f64,
    ) -> TypedBand {
        let nodata = nodata.and_then(T::nodata);
        let values = vec![T::fill(nodata); width * height];
        T::build(width, height, cell_size, values, nodata)
    }
    by_format!(
        dtype.format(),
        filled(dtype.declared_nodata(), width, height, cell_size)
    )
}

fn relabelled<T: Cell>(band: &TypedBand, nodata: Option<Nodata>) -> TypedBand {
    let (values, _) = T::view(band).expect("dispatched on the band's own format");
    T::build(
        band.width(),
        band.height(),
        band.cell_size(),
        values.to_vec(),
        nodata.and_then(T::nodata),
    )
}

pub(crate) fn with_nodata(band: &TypedBand, nodata: Option<Nodata>) -> TypedBand {
    by_format!(band.format(), relabelled(band, nodata))
}

fn pushed_samples<T: Cell>(band: &TypedBand, out: &mut Vec<u8>) {
    let (values, _) = T::view(band).expect("dispatched on the band's own format");
    out.reserve(size_of_val(values));
    for value in values {
        value.push_le(out);
    }
}

pub(crate) fn sample_bytes(band: &TypedBand) -> Vec<u8> {
    let mut bytes = Vec::new();
    by_format!(band.format(), pushed_samples(band, &mut bytes));
    bytes
}

fn encoded_samples<T: Cell>(band: &TypedBand) -> Vec<u8> {
    let (_, nodata) = T::view(band).expect("dispatched on the band's own format");
    let mut out = vec![u8::from(nodata.is_some())];
    nodata.unwrap_or(T::Nodata::ZERO).push_le(&mut out);
    pushed_samples::<T>(band, &mut out);
    out
}

pub(crate) fn nodata_bytes(format: SampleFormat, nodata: Nodata) -> Option<Vec<u8>> {
    fn sample_bytes<T: Cell>(nodata: Nodata) -> Option<Vec<u8>> {
        let mut bytes = Vec::new();
        T::of_nodata(T::nodata(nodata)?).push_le(&mut bytes);
        Some(bytes)
    }
    by_format!(format, sample_bytes(nodata))
}

pub(crate) fn encoded_band(band: &TypedBand) -> Vec<u8> {
    by_format!(band.format(), encoded_samples(band))
}

fn decoded_samples<T: Cell>(
    nodata: Option<&[u8]>,
    samples: &[u8],
    width: usize,
    height: usize,
    cell_size: f64,
) -> TypedBand {
    let values = samples
        .chunks_exact(size_of::<T>())
        .map(T::from_le_slice)
        .collect();
    let nodata = nodata.map(T::Nodata::from_le_slice);
    T::build(width, height, cell_size, values, nodata)
}

pub(crate) fn decoded_band(
    format: SampleFormat,
    nodata: Option<&[u8]>,
    samples: &[u8],
    width: usize,
    height: usize,
    cell_size: f64,
) -> TypedBand {
    by_format!(
        format,
        decoded_samples(nodata, samples, width, height, cell_size)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(dtype: Dtype, values: &[f64]) -> TypedBand {
        narrowed(dtype, values.len(), 1, 1.0, values.to_vec()).unwrap()
    }

    fn u8_values(band: &TypedBand) -> &[u8] {
        u8::view(band).expect("a u8 band").0
    }

    #[test]
    fn narrowing_rounds_saturates_and_steps_off_the_sentinel() {
        let heights = row(
            Dtype::I16 {
                nodata: Some(i16::MIN),
            },
            &[-40_000.0, 0.5, -0.5, 2.5, 40_000.0, f64::NAN],
        );
        let (values, nodata) = i16::view(&heights).expect("an i16 band");
        assert_eq!(values, &[i16::MIN + 1, 1, 0, 3, i16::MAX, i16::MIN]);
        assert_eq!(nodata, Some(i16::MIN));

        let zero_sentinel = row(Dtype::U8 { nodata: Some(0) }, &[0.2, 300.0, f64::NAN]);
        assert_eq!(u8_values(&zero_sentinel), &[1, 255, 0]);
        let top_sentinel = row(Dtype::U8 { nodata: Some(255) }, &[300.0, 254.6]);
        assert_eq!(u8_values(&top_sentinel), &[254, 254]);
        let inner_sentinel = row(Dtype::U8 { nodata: Some(7) }, &[7.4, 6.6, 8.0]);
        assert_eq!(u8_values(&inner_sentinel), &[6, 6, 8]);
        let unmarked = row(Dtype::U8 { nodata: None }, &[f64::NAN, 3.0]);
        assert_eq!(u8_values(&unmarked), &[0, 3]);

        let floats = row(Dtype::F32, &[1.5, f64::NAN]);
        let values = f32::view(&floats).expect("an f32 band").0;
        assert_eq!(values[0], 1.5);
        assert!(values[1].is_nan());
    }

    #[test]
    fn gathering_refuses_bands_of_two_dtypes() {
        let codes = row(Dtype::U8 { nodata: Some(0) }, &[1.0, 2.0]);
        let other_sentinel = row(Dtype::U8 { nodata: Some(9) }, &[1.0, 2.0]);
        let picked = gathered(&[&codes, &codes], 2, 1, 1.0, |index| Some((index, index)));
        assert_eq!(u8_values(&picked.unwrap()), &[1, 2]);
        assert!(gathered(&[&codes, &other_sentinel], 2, 1, 1.0, |_| None).is_err());
    }

    #[test]
    fn mosaicking_clips_each_source_and_lets_later_sources_overwrite() {
        let dtype = Dtype::U8 { nodata: Some(0) };
        let first = narrowed(dtype, 3, 2, 1.0, vec![1.0, 2.0, 3.0, 4.0, 5.0, 6.0]).unwrap();
        let second = narrowed(dtype, 2, 2, 1.0, vec![7.0, 8.0, 9.0, 10.0]).unwrap();
        let third = row(dtype, &[11.0, 12.0]);
        let sources = [
            (&first, PixelOffset { col: -1, row: -1 }),
            (&second, PixelOffset { col: 1, row: 0 }),
            (&third, PixelOffset { col: 3, row: 2 }),
        ];
        let mosaic = mosaicked(&sources, 4, 3, 1.0).unwrap();
        #[rustfmt::skip]
        let expected = [
            5, 7, 8, 0,
            0, 9, 10, 0,
            0, 0, 0, 11,
        ];
        assert_eq!(u8_values(&mosaic), &expected);
    }

    #[test]
    fn masking_writes_the_sentinel_and_refuses_a_band_without_one() {
        let codes = row(Dtype::U8 { nodata: Some(0) }, &[3.0, 4.0, 5.0]);
        let masked_codes = masked(&codes, &[true, false, true], 1.0).unwrap();
        assert_eq!(u8_values(&masked_codes), &[3, 0, 5]);

        let unmarked = row(Dtype::U8 { nodata: None }, &[3.0, 4.0, 5.0]);
        assert!(masked(&unmarked, &[true, true, true], 1.0).is_ok());
        assert!(masked(&unmarked, &[true, false, true], 1.0).is_err());
    }
}
