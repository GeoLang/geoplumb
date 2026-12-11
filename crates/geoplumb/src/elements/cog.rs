use std::collections::HashMap;
use std::fs::File;
use std::io::Write;
use std::iter::repeat_n;
use std::path::Path;
use std::sync::{Arc, Condvar, LazyLock, Mutex};

use crate::bands::{RasterBands, narrowed, narrowed_like, picked};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::pam::{PamDataset, read_pam, sidecar_path};
use crate::elements::vrt::square_pixel_grid;
use crate::error::{Error, Result};
use crate::resample::reduce_block;
use crate::spill::Fnv1a;
use crate::window::{Bbox, GridSpec, WindowReq};
use futures::future::BoxFuture;
use terrano_core::{
    CogReader, GeoTiffMetadata, MaskedBands, RangeRead, Raster, SampleGrid, TypedBand,
};

pub struct CogSrc<R: RangeRead + Send + Sync + 'static> {
    reader: Arc<CogReader<R>>,
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
    bands: u16,
    crs: Crs,
    value_kinds: BandKinds,
    dtype: Dtype,
    nodata: Option<f64>,
    masked: bool,
}

impl CogSrc<File> {
    pub fn open_file(
        path: &Path,
        value_kinds: impl Into<BandKinds>,
        nodata: Option<f64>,
    ) -> Result<Self> {
        let (reader, pam) = open_local_tiff(path)?;
        CogSrc::with_reader(reader, value_kinds.into(), nodata, pam)
    }
}

fn open_sidecar(path: &Path, extension: &str) -> Result<Option<File>> {
    let sidecar = sidecar_path(path, extension);
    match File::open(&sidecar) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Source(format!("{}: {e}", sidecar.display()))),
    }
}

pub fn open_local_tiff(path: &Path) -> Result<(CogReader<File>, PamDataset)> {
    let file = File::open(path).map_err(|e| Error::Source(e.to_string()))?;
    let mut reader = CogReader::open(file)?;
    // gdal reads overviews from an .ovr beside a tiff without internal ones
    if reader.levels().len() == 1
        && let Some(overviews) = open_sidecar(path, ".ovr")?
    {
        reader = reader.with_overview_file(overviews)?;
    }
    // gdal reads the mask from a .msk beside a tiff without an internal one
    if !reader.levels()[0].masked()
        && let Some(masks) = open_sidecar(path, ".msk")?
    {
        reader = reader.with_mask_file(masks)?;
    }
    let pam = read_pam(path, usize::from(band_count(&reader)?)).map_err(Error::Source)?;
    Ok((reader, pam))
}

pub(crate) fn pixel_grid<R: RangeRead>(reader: &CogReader<R>) -> Result<GeoTiffMetadata> {
    let meta = reader.meta()?;
    square_pixel_grid([
        meta.origin_x,
        meta.pixel_width,
        0.0,
        meta.origin_y,
        0.0,
        -meta.pixel_height,
    ])
    .map_err(Error::Source)?;
    Ok(meta.clone())
}

fn pam_nodata(pam: &PamDataset) -> Result<Option<f64>> {
    let [first, rest @ ..] = pam.nodata.as_slice() else {
        return Ok(None);
    };
    if rest
        .iter()
        .any(|band| band.map(f64::to_bits) != first.map(f64::to_bits))
    {
        return Err(Error::Source(format!(
            "the .aux.xml gives the bands the nodata values {:?}, and a cog layer takes one",
            pam.nodata
        )));
    }
    Ok(*first)
}

impl<R: RangeRead + Send + Sync + 'static> CogSrc<R> {
    pub fn open(source: R, value_kinds: impl Into<BandKinds>, nodata: Option<f64>) -> Result<Self> {
        let reader = CogReader::open(source)?;
        let pam = PamDataset {
            crs: None,
            grid: None,
            nodata: Vec::new(),
        };
        CogSrc::with_reader(reader, value_kinds.into(), nodata, pam)
    }

    fn with_reader(
        reader: CogReader<R>,
        value_kinds: BandKinds,
        nodata: Option<f64>,
        pam: PamDataset,
    ) -> Result<Self> {
        let reader = pam.georeference(reader);
        let meta = pixel_grid(&reader)?;
        let bands = band_count(&reader)?;
        if !value_kinds.fits(usize::from(bands)) {
            return Err(Error::Source(format!(
                "{value_kinds:?} does not fit a cog of {bands} bands"
            )));
        }
        // gdal takes the tiff's GDAL_NODATA before the one in the .aux.xml, and the .aux.xml SRS before the geokeys
        let nodata = match reader.levels()[0].nodata() {
            Some(_) => nodata,
            None => nodata.or(pam_nodata(&pam)?),
        };
        let crs = match pam.crs {
            Some(crs) => crs,
            None => Crs::from_geo_keys(&meta.geo_keys)?,
        };
        let dtype = cog_dtype(&reader, nodata)?;
        let base = &reader.levels()[0];
        let masked = base.masked() && !dtype.marks_absent_cells();
        Ok(CogSrc {
            origin_x: meta.origin_x,
            origin_y: meta.origin_y,
            base_resolution: meta.pixel_width,
            bands,
            crs,
            value_kinds,
            dtype,
            nodata,
            masked,
            reader: Arc::new(reader),
        })
    }

    pub fn bands(&self) -> u16 {
        self.bands
    }

    pub fn extent(&self) -> Bbox {
        let base = &self.reader.levels()[0];
        Bbox {
            min_x: self.origin_x,
            max_x: self.origin_x + base.width as f64 * base.pixel_width,
            max_y: self.origin_y,
            min_y: self.origin_y - base.height as f64 * base.pixel_height,
        }
    }
}

pub(crate) fn band_count<R: RangeRead>(reader: &CogReader<R>) -> Result<u16> {
    let samples = reader
        .levels()
        .first()
        .ok_or_else(|| Error::Source("cog has no levels".into()))?
        .samples;
    u16::try_from(samples).map_err(|_| Error::Source(format!("cog has {samples} bands")))
}

pub(crate) fn cog_dtype<R: RangeRead>(reader: &CogReader<R>, nodata: Option<f64>) -> Result<Dtype> {
    let levels = reader.levels();
    let base = levels
        .first()
        .ok_or_else(|| Error::Source("cog has no levels".into()))?;
    let (format, file_nodata) = (base.sample_format(), base.nodata());
    for (index, level) in levels.iter().enumerate() {
        let same_nodata = level.nodata().map(f64::to_bits) == file_nodata.map(f64::to_bits);
        if level.sample_format() != format || !same_nodata {
            return Err(Error::Source(format!(
                "cog level {index} is {} with nodata {:?}, level 0 is {} with nodata {file_nodata:?}",
                level.sample_format().name(),
                level.nodata(),
                format.name()
            )));
        }
    }
    Dtype::from_format(format, nodata.or(file_nodata))
}

impl<R: RangeRead + Send + Sync + 'static> Source for CogSrc<R> {
    fn identity(&self) -> String {
        // the tile offsets and byte counts of every level stand in for the content
        let mut layout = Fnv1a::new();
        write!(layout, "{:?}", self.reader.levels()).expect("hashing never fails");
        format!(
            "CogSrc meta={:?} layout={:016x} value_kinds={:?} nodata={:?}",
            self.reader.georeferencing(),
            layout.finish(),
            self.value_kinds,
            self.nodata
        )
    }

    fn constraint(&self) -> Constraint {
        let pattern = |chunk_px| {
            CapsPattern::Raster(RasterPattern {
                dtypes: SetField::one(BandDtypes::from(self.dtype)),
                bands: SetField::one(self.bands),
                crs: SetField::one(self.crs.clone()),
                resolution: ResRange::at_least(self.base_resolution),
                chunk_px,
                value_kinds: SetField::one(self.value_kinds.clone()),
                masked: SetField::one(self.masked),
            })
        };
        let base = &self.reader.levels()[0];
        let square_tiles = base.tiled() && base.tile_width == base.tile_height;
        if !square_tiles {
            return Constraint::Produces(CapsSet::one(pattern(SetField::Any)));
        }
        // chunks smaller than the file's tiles decode the same tile again for every chunk inside it
        Constraint::Produces(CapsSet {
            alternatives: vec![
                pattern(SetField::one(base.tile_width as u32)),
                pattern(SetField::Any),
            ],
        })
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            base_resolution: self.base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(CogSrc::extent(self))
    }

    fn palette(&self) -> Option<Vec<[u16; 3]>> {
        self.reader.levels()[0].palette().map(<[[u16; 3]]>::to_vec)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let reader = self.reader.clone();
        let req = *req;
        let (origin_x, origin_y, crs) = (self.origin_x, self.origin_y, self.crs.clone());
        let value_kinds = self.value_kinds.clone();
        let read = match self.masked {
            true => CogRead::Masked(self.dtype),
            false => CogRead::Typed(self.nodata),
        };
        Box::pin(async move {
            crate::engine::offload(move || {
                read_chunk(&reader, &req, (origin_x, origin_y), crs, &value_kinds, read)
                    .map(Chunk::Raster)
            })
            .await
        })
    }
}

fn read_window<R: RangeRead>(
    reader: &CogReader<R>,
    level: usize,
    (col0, row0): (usize, usize),
    (cols, rows): (usize, usize),
    nodata: Option<f64>,
) -> Result<Vec<TypedBand>> {
    let Some(nodata) = nodata else {
        return Ok(reader.read_window_typed(level, col0, row0, cols, rows)?);
    };
    let dtype = Dtype::from_format(reader.levels()[level].sample_format(), Some(nodata))?;
    let window = reader.read_window_bands(level, col0, row0, cols, rows)?;
    Ok(window
        .into_bands()
        .into_iter()
        .map(|band| {
            let cell_size = band.cell_size;
            let values = band
                .into_data()
                .into_iter()
                .map(|value| if value == nodata { f64::NAN } else { value })
                .collect();
            narrowed(dtype, cols, rows, cell_size, values)
        })
        .collect())
}

pub(crate) struct LevelAxis {
    pub(crate) read_start: usize,
    pub(crate) read_len: usize,
    pub(crate) level_pixels: Vec<Vec<(usize, usize)>>,
}

impl LevelAxis {
    fn new(
        outputs: usize,
        factor: usize,
        level_len: usize,
        level_index: impl Fn(usize) -> i64,
    ) -> Self {
        let level_len = level_len as i64;
        let pixels_under = |output: usize| {
            let fine = output * factor..(output + 1) * factor;
            let mut pixels: Vec<(usize, usize)> = Vec::new();
            if level_index(fine.end - 1) < 0 || level_index(fine.start) >= level_len {
                return pixels;
            }
            let inside = fine
                .map(&level_index)
                .skip_while(|&index| index < 0)
                .take_while(|&index| index < level_len);
            for index in inside {
                let index = index as usize;
                match pixels.last_mut() {
                    Some((last, centres)) if *last == index => *centres += 1,
                    _ => pixels.push((index, 1)),
                }
            }
            pixels
        };
        let mut level_pixels: Vec<Vec<(usize, usize)>> = (0..outputs).map(pixels_under).collect();
        let read_start = level_pixels
            .iter()
            .find_map(|pixels| pixels.first())
            .map_or(0, |&(index, _)| index);
        let read_end = level_pixels
            .iter()
            .rev()
            .find_map(|pixels| pixels.last())
            .map_or(0, |&(index, _)| index + 1);
        for (index, _) in level_pixels.iter_mut().flatten() {
            *index -= read_start;
        }
        LevelAxis {
            read_start,
            read_len: read_end - read_start,
            level_pixels,
        }
    }
}

pub(crate) struct LevelSampling {
    factor: usize,
    cell_size: f64,
    pub(crate) columns: LevelAxis,
    pub(crate) rows: LevelAxis,
}

impl LevelSampling {
    pub(crate) fn new(
        req: &WindowReq,
        (origin_x, origin_y): (f64, f64),
        (pixel_width, pixel_height): (f64, f64),
        (level_columns, level_rows): (usize, usize),
    ) -> Self {
        let factor = (req.resolution / pixel_width).round().max(1.0) as usize;
        let fine_cell = req.resolution / factor as f64;
        let chunk_cols = (req.bbox.width() / req.resolution).round() as usize;
        let chunk_rows = (req.bbox.height() / req.resolution).round() as usize;

        // gdal rounds an overview's size to whole pixels
        let columns = LevelAxis::new(chunk_cols, factor, level_columns, |col| {
            let x = req.bbox.min_x + (col as f64 + 0.5) * fine_cell;
            ((x - origin_x) / pixel_width).floor() as i64
        });
        let rows = LevelAxis::new(chunk_rows, factor, level_rows, |row| {
            let y = req.bbox.max_y - (row as f64 + 0.5) * fine_cell;
            ((origin_y - y) / pixel_height).floor() as i64
        });
        LevelSampling {
            factor,
            cell_size: req.resolution,
            columns,
            rows,
        }
    }

    pub(crate) fn output_band(&self, window_band: &TypedBand, value_kind: ValueKind) -> TypedBand {
        let cols = self.columns.level_pixels.len();
        let rows = self.rows.level_pixels.len();
        let read_cols = self.columns.read_len;
        if self.factor == 1 {
            return picked(window_band, cols, rows, self.cell_size, |index| {
                let &(column, _) = self.columns.level_pixels[index % cols].first()?;
                let &(row, _) = self.rows.level_pixels[index / cols].first()?;
                Some(row * read_cols + column)
            });
        }
        let window = window_band.to_raster();
        let mut block = Vec::new();
        let mut reduced = Vec::with_capacity(cols * rows);
        for row_pixels in &self.rows.level_pixels {
            for column_pixels in &self.columns.level_pixels {
                let fine_centres = row_pixels
                    .iter()
                    .flat_map(|&(row, centres)| repeat_n(row, centres))
                    .flat_map(|row| {
                        column_pixels.iter().flat_map(move |&(column, centres)| {
                            repeat_n(row * read_cols + column, centres)
                        })
                    });
                block.clear();
                block.extend(
                    fine_centres
                        .map(|at| window.data()[at])
                        .filter(|value| value.is_finite()),
                );
                reduced.push(reduce_block(value_kind, &mut block).unwrap_or(f64::NAN));
            }
        }
        narrowed_like(window_band, cols, rows, self.cell_size, reduced)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CogRead {
    Typed(Option<f64>),
    Masked(Dtype),
}

pub(crate) fn read_chunk<R: RangeRead>(
    reader: &CogReader<R>,
    req: &WindowReq,
    origin: (f64, f64),
    crs: Crs,
    value_kinds: &BandKinds,
    read: CogRead,
) -> Result<RasterChunk> {
    let level = reader.select_level(req.resolution);
    let cog_level = &reader.levels()[level];
    let sampling = LevelSampling::new(
        req,
        origin,
        (cog_level.pixel_width, cog_level.pixel_height),
        (cog_level.width, cog_level.height),
    );
    let start = (sampling.columns.read_start, sampling.rows.read_start);
    let size = (sampling.columns.read_len, sampling.rows.read_len);
    let bands = match read {
        CogRead::Typed(nodata) => {
            let window = read_window(reader, level, start, size, nodata)?;
            let bands = window
                .iter()
                .enumerate()
                .map(|(bi, band)| sampling.output_band(band, value_kinds.band(bi)))
                .collect();
            RasterBands::new(bands)?
        }
        CogRead::Masked(dtype) => {
            let window = reader.read_window_masked(level, start.0, start.1, size.0, size.1)?;
            masked_output(&sampling, window, dtype, value_kinds, cog_level.pixel_width)?
        }
    };
    Ok(RasterChunk {
        bands,
        bbox: req.bbox,
        resolution: req.resolution,
        crs,
    })
}

fn masked_output(
    sampling: &LevelSampling,
    window: MaskedBands,
    dtype: Dtype,
    value_kinds: &BandKinds,
    pixel_width: f64,
) -> Result<RasterBands> {
    let (cols, rows) = (sampling.columns.read_len, sampling.rows.read_len);
    if sampling.factor == 1 {
        let mask = mask_band(&window.valid, cols, rows, pixel_width);
        let bands = window
            .bands
            .iter()
            .enumerate()
            .map(|(bi, band)| sampling.output_band(band, value_kinds.band(bi)))
            .collect();
        return RasterBands::with_mask(bands, sampling.output_band(&mask, ValueKind::Categorical));
    }
    // a block reduces only its valid cells, and a block with none is masked
    let reduced: Vec<Raster> = window
        .bands
        .iter()
        .enumerate()
        .map(|(bi, band)| {
            let values = band
                .to_raster()
                .data()
                .iter()
                .zip(&window.valid)
                .map(|(&value, &valid)| if valid { value } else { f64::NAN })
                .collect();
            let widened = Raster::from_vec(cols, rows, values, pixel_width, f64::NAN)?;
            Ok(sampling
                .output_band(&TypedBand::F64(widened), value_kinds.band(bi))
                .to_raster()
                .into_owned())
        })
        .collect::<Result<_>>()?;
    let first = &reduced[0];
    let valid: Vec<bool> = first.data().iter().map(|value| value.is_finite()).collect();
    let mask = mask_band(&valid, first.width(), first.height(), first.cell_size);
    let bands = reduced
        .into_iter()
        .map(|band| {
            let (width, height, cell_size) = (band.width(), band.height(), band.cell_size);
            narrowed(dtype, width, height, cell_size, band.into_data())
        })
        .collect();
    RasterBands::with_mask(bands, mask)
}

fn mask_band(valid: &[bool], width: usize, height: usize, cell_size: f64) -> TypedBand {
    let values = valid
        .iter()
        .map(|&valid| if valid { 255 } else { 0 })
        .collect();
    let samples =
        SampleGrid::new(width, height, cell_size, values).expect("one mask cell per window cell");
    TypedBand::U8 {
        samples,
        nodata: None,
    }
}

pub(crate) fn decimate_band(
    fine: &TypedBand,
    factor: usize,
    value_kind: ValueKind,
    cell_size: f64,
) -> TypedBand {
    let (cols, rows) = (fine.width() / factor, fine.height() / factor);
    let widened = fine.to_raster();
    let decimated = decimate(widened.data(), cols, rows, factor, value_kind);
    narrowed_like(fine, cols, rows, cell_size, decimated)
}

fn decimate(
    fine: &[f64],
    cols: usize,
    rows: usize,
    factor: usize,
    value_kind: ValueKind,
) -> Vec<f64> {
    let fcols = cols * factor;
    let mut out = vec![f64::NAN; cols * rows];
    let mut block = Vec::with_capacity(factor * factor);
    for row in 0..rows {
        for col in 0..cols {
            block.clear();
            for rr in 0..factor {
                for cc in 0..factor {
                    let v = fine[(row * factor + rr) * fcols + col * factor + cc];
                    if v.is_finite() {
                        block.push(v);
                    }
                }
            }
            if let Some(v) = reduce_block(value_kind, &mut block) {
                out[row * cols + col] = v;
            }
        }
    }
    out
}

/// range-request transport for remote cogs. blocking to its caller, so
/// it must run off the async runtime, which `CogSrc::read` already does,
/// but fetches run multiplexed on a small dedicated runtime: a
/// `read_ranges` call fetches all its misses concurrently. transient
/// faults (send errors, 5xx, 429, short or failed bodies) retry with
/// backoff
pub struct HttpRange {
    url: String,
    pinned: Option<PinnedVersion>,
}

struct PinnedVersion {
    request_header: reqwest::header::HeaderName,
    response_header: reqwest::header::HeaderName,
    value: reqwest::header::HeaderValue,
    length: u64,
}

const RANGE_ATTEMPTS: u32 = 3;
const RANGE_BACKOFF: std::time::Duration = std::time::Duration::from_millis(200);

/// transfers in flight across the process, however many readers are
/// mid-read. queued transfers wait on a semaphore, not a thread
const MAX_PARALLEL_TRANSFERS: usize = 48;

static FETCH_RT: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("range-fetch")
        .enable_all()
        .build()
        .expect("fetch runtime never fails to build")
});

static FETCH_CLIENT: LazyLock<reqwest::Client> = LazyLock::new(reqwest::Client::new);

static TRANSFER_PERMITS: LazyLock<tokio::sync::Semaphore> =
    LazyLock::new(|| tokio::sync::Semaphore::new(MAX_PARALLEL_TRANSFERS));

fn check_pinned_version(
    pinned: &PinnedVersion,
    headers: &reqwest::header::HeaderMap,
) -> core::result::Result<(), String> {
    let value = headers.get(&pinned.response_header);
    if value != Some(&pinned.value) {
        return Err(format!(
            "{} is {value:?}, the file opened had {:?}",
            pinned.response_header, pinned.value
        ));
    }
    // http Content-Range has the form "bytes first-last/total"
    let length = headers
        .get(reqwest::header::CONTENT_RANGE)
        .and_then(|range| range.to_str().ok())
        .and_then(|range| range.rsplit_once('/'))
        .and_then(|(_, total)| total.parse::<u64>().ok());
    if length != Some(pinned.length) {
        return Err(format!(
            "the file is {length:?} bytes, the file opened was {}",
            pinned.length
        ));
    }
    Ok(())
}

/// one fetch attempt, the bool says whether the failure is transient
async fn fetch_once(
    range: &HttpRange,
    offset: u64,
    len: u64,
) -> core::result::Result<Vec<u8>, (bool, String)> {
    let end = offset + len - 1;
    let mut request = FETCH_CLIENT
        .get(&range.url)
        .header(reqwest::header::RANGE, format!("bytes={offset}-{end}"));
    if let Some(pinned) = &range.pinned {
        request = request.header(&pinned.request_header, &pinned.value);
    }
    let resp = request
        .send()
        .await
        .map_err(|e| (true, format!("range request failed: {e}")))?;
    let status = resp.status();
    if status == reqwest::StatusCode::PRECONDITION_FAILED {
        return Err((
            false,
            format!(
                "{} changed since it was opened (status {status})",
                range.url
            ),
        ));
    }
    if status.is_client_error() || status.is_server_error() {
        let transient =
            status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
        return Err((transient, format!("range request failed: status {status}")));
    }
    if status != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err((
            false,
            format!("server ignored the range header (status {status})"),
        ));
    }
    if let Some(pinned) = &range.pinned {
        check_pinned_version(pinned, resp.headers()).map_err(|detail| {
            (
                false,
                format!("{} changed since it was opened, {detail}", range.url),
            )
        })?;
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| (true, format!("range body read failed: {e}")))?;
    if bytes.len() as u64 != len {
        return Err((
            true,
            format!("range returned {} bytes, wanted {len}", bytes.len()),
        ));
    }
    Ok(bytes.to_vec())
}

async fn fetch_object_once(url: &str) -> core::result::Result<Option<Vec<u8>>, (bool, String)> {
    let resp = FETCH_CLIENT
        .get(url)
        .send()
        .await
        .map_err(|e| (true, format!("request failed: {e}")))?;
    let status = resp.status();
    if status == reqwest::StatusCode::NOT_FOUND {
        return Ok(None);
    }
    if status.is_client_error() || status.is_server_error() {
        let transient =
            status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS;
        return Err((transient, format!("request failed: status {status}")));
    }
    let bytes = resp
        .bytes()
        .await
        .map_err(|e| (true, format!("body read failed: {e}")))?;
    Ok(Some(bytes.to_vec()))
}

async fn retried<T, F, Attempt>(attempt: F) -> core::result::Result<T, terrano_core::Error>
where
    F: Fn() -> Attempt,
    Attempt: std::future::Future<Output = core::result::Result<T, (bool, String)>>,
{
    let _permit = TRANSFER_PERMITS
        .acquire()
        .await
        .expect("semaphore is never closed");
    let mut attempts = 0;
    let mut delay = RANGE_BACKOFF;
    loop {
        match attempt().await {
            Ok(fetched) => return Ok(fetched),
            Err((transient, detail)) => {
                attempts += 1;
                if !transient || attempts == RANGE_ATTEMPTS {
                    return Err(terrano_core::Error::Format(detail));
                }
                tokio::time::sleep(delay).await;
                delay *= 4;
            }
        }
    }
}

async fn fetch_range(
    range: &HttpRange,
    offset: u64,
    len: u64,
) -> core::result::Result<Vec<u8>, terrano_core::Error> {
    retried(|| fetch_once(range, offset, len)).await
}

/// process-wide budget for cached range bytes, compressed as fetched
const RANGE_CACHE_BUDGET: usize = 256 << 20;

type RangeKey = (String, u64, u64);

enum RangeSlot {
    /// a fetch is in flight, waiters sleep on the condvar
    Pending,
    Ready {
        bytes: Arc<Vec<u8>>,
        used: u64,
    },
}

/// what `probe` found without waiting
enum Probe {
    Ready(Arc<Vec<u8>>),
    /// the key is now claimed pending, the caller must fetch and publish
    Claimed,
    /// another caller's fetch is in flight
    InFlight,
}

struct RangeState {
    slots: HashMap<RangeKey, RangeSlot>,
    bytes: usize,
    /// bumps per touch, so eviction can drop the least recently used
    tick: u64,
}

/// cog readers fetch an interior tile as the same exact byte range every
/// time, so the concurrent chunks of a pull that touch the same tile
/// dedup here instead of re-fetching it. misses are single-flight: the
/// first caller fetches while the rest wait, and an abandoned claim (the
/// fetch failed) wakes a waiter to become the fetcher
struct RangeCache {
    state: Mutex<RangeState>,
    done: Condvar,
}

static RANGE_CACHE: LazyLock<RangeCache> = LazyLock::new(|| RangeCache {
    state: Mutex::new(RangeState {
        slots: HashMap::new(),
        bytes: 0,
        tick: 0,
    }),
    done: Condvar::new(),
});

impl RangeCache {
    /// like `get_or_claim` but never waits on someone else's fetch, so a
    /// caller can collect its own claims without holding them while
    /// blocked, which is what would deadlock two callers over one url
    fn probe(&self, key: &RangeKey) -> Probe {
        let mut st = self.state.lock().unwrap();
        st.tick += 1;
        let tick = st.tick;
        match st.slots.get_mut(key) {
            Some(RangeSlot::Ready { bytes, used }) => {
                *used = tick;
                Probe::Ready(bytes.clone())
            }
            Some(RangeSlot::Pending) => Probe::InFlight,
            None => {
                st.slots.insert(key.clone(), RangeSlot::Pending);
                Probe::Claimed
            }
        }
    }

    /// cached bytes, or `None` with the key claimed pending: the caller
    /// must fetch and `publish` the result
    fn get_or_claim(&self, key: &RangeKey) -> Option<Arc<Vec<u8>>> {
        let mut st = self.state.lock().unwrap();
        loop {
            st.tick += 1;
            let tick = st.tick;
            match st.slots.get_mut(key) {
                Some(RangeSlot::Ready { bytes, used }) => {
                    *used = tick;
                    return Some(bytes.clone());
                }
                Some(RangeSlot::Pending) => st = self.done.wait(st).unwrap(),
                None => {
                    st.slots.insert(key.clone(), RangeSlot::Pending);
                    return None;
                }
            }
        }
    }

    fn publish(&self, key: &RangeKey, fetched: Option<Arc<Vec<u8>>>) {
        let mut st = self.state.lock().unwrap();
        match fetched {
            Some(bytes) => {
                st.bytes += bytes.len();
                st.tick += 1;
                let used = st.tick;
                st.slots
                    .insert(key.clone(), RangeSlot::Ready { bytes, used });
                while st.bytes > RANGE_CACHE_BUDGET {
                    let oldest = st
                        .slots
                        .iter()
                        .filter_map(|(k, s)| match s {
                            RangeSlot::Ready { bytes, used } => {
                                Some((*used, k.clone(), bytes.len()))
                            }
                            RangeSlot::Pending => None,
                        })
                        .min_by_key(|(used, _, _)| *used);
                    let Some((_, k, n)) = oldest else { break };
                    st.slots.remove(&k);
                    st.bytes -= n;
                }
            }
            None => {
                st.slots.remove(key);
            }
        }
        drop(st);
        self.done.notify_all();
    }
}

fn head_headers(url: &str) -> Result<reqwest::header::HeaderMap> {
    let named = |detail: String| Error::Source(format!("{url}: {detail}"));
    FETCH_RT.block_on(async {
        let resp = FETCH_CLIENT
            .head(url)
            .send()
            .await
            .map_err(|e| named(format!("head request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(named(format!(
                "head request failed: status {}",
                resp.status()
            )));
        }
        Ok(resp.headers().clone())
    })
}

impl HttpRange {
    pub fn new(url: impl Into<String>) -> Self {
        HttpRange {
            url: url.into(),
            pinned: None,
        }
    }

    pub fn pinned(url: impl Into<String>) -> Result<Self> {
        let url = url.into();
        let headers = head_headers(&url)?;
        // http If-Match never matches weak etags
        let strong_etag = headers
            .get(reqwest::header::ETAG)
            .filter(|tag| !tag.as_bytes().starts_with(b"W/"));
        let length = headers
            .get(reqwest::header::CONTENT_LENGTH)
            .and_then(|length| length.to_str().ok())
            .and_then(|length| length.parse().ok())
            .ok_or_else(|| {
                Error::Source(format!(
                    "{url}: head response has no content length to pin reads to"
                ))
            })?;
        let pinned = match (strong_etag, headers.get(reqwest::header::LAST_MODIFIED)) {
            (Some(tag), _) => PinnedVersion {
                request_header: reqwest::header::IF_MATCH,
                response_header: reqwest::header::ETAG,
                value: tag.clone(),
                length,
            },
            (None, Some(modified)) => PinnedVersion {
                request_header: reqwest::header::IF_UNMODIFIED_SINCE,
                response_header: reqwest::header::LAST_MODIFIED,
                value: modified.clone(),
                length,
            },
            (None, None) => {
                return Err(Error::Source(format!(
                    "{url}: head response has no strong etag or last-modified to pin reads to"
                )));
            }
        };
        Ok(HttpRange {
            url,
            pinned: Some(pinned),
        })
    }

    fn range_key(&self, offset: u64, len: u64) -> RangeKey {
        let cached_as = match &self.pinned {
            None => self.url.clone(),
            Some(pinned) => format!(
                "{} {} {}",
                self.url,
                String::from_utf8_lossy(pinned.value.as_bytes()),
                pinned.length
            ),
        };
        (cached_as, offset, len)
    }

    /// fetch one claimed range on the fetch runtime and publish it
    fn fetch_claimed(&self, key: &RangeKey) -> core::result::Result<Vec<u8>, terrano_core::Error> {
        match FETCH_RT.block_on(fetch_range(self, key.1, key.2)) {
            Ok(bytes) => {
                let bytes = Arc::new(bytes);
                RANGE_CACHE.publish(key, Some(bytes.clone()));
                Ok((*bytes).clone())
            }
            Err(e) => {
                RANGE_CACHE.publish(key, None);
                Err(e)
            }
        }
    }

    // one HEAD request, blocking
    pub fn content_length(&self) -> Result<u64> {
        self.length_if_found()?.ok_or_else(|| {
            Error::Source(format!(
                "{}: head request failed: status {}",
                self.url,
                reqwest::StatusCode::NOT_FOUND
            ))
        })
    }

    pub fn version(&self) -> Result<String> {
        let headers = head_headers(&self.url)?;
        let version: Vec<String> = [
            reqwest::header::ETAG,
            reqwest::header::LAST_MODIFIED,
            reqwest::header::CONTENT_LENGTH,
        ]
        .iter()
        .filter_map(|name| headers.get(name))
        .map(|value| String::from_utf8_lossy(value.as_bytes()).into_owned())
        .collect();
        if version.is_empty() {
            return Err(Error::Source(format!(
                "{}: head response has no etag, last-modified or content length to watch",
                self.url
            )));
        }
        Ok(version.join(" "))
    }

    pub(crate) fn length_if_found(&self) -> Result<Option<u64>> {
        let named = |detail: String| Error::Source(format!("{}: {detail}", self.url));
        FETCH_RT.block_on(async {
            let resp = FETCH_CLIENT
                .head(&self.url)
                .send()
                .await
                .map_err(|e| named(format!("head request failed: {e}")))?;
            let status = resp.status();
            if status == reqwest::StatusCode::NOT_FOUND {
                return Ok(None);
            }
            if !status.is_success() {
                return Err(named(format!("head request failed: status {status}")));
            }
            // reqwest's content_length() measures the empty HEAD body, not this header
            resp.headers()
                .get(reqwest::header::CONTENT_LENGTH)
                .ok_or_else(|| named("head response has no content length".into()))?
                .to_str()
                .ok()
                .and_then(|length| length.parse().ok())
                .map(Some)
                .ok_or_else(|| named("head response content length is not a byte count".into()))
        })
    }

    pub(crate) fn read_object(
        &self,
    ) -> core::result::Result<Option<Arc<Vec<u8>>>, terrano_core::Error> {
        // whole objects share the range cache under a length no byte range has
        let key = (self.url.clone(), 0, u64::MAX);
        if let Some(bytes) = RANGE_CACHE.get_or_claim(&key) {
            return Ok(Some(bytes));
        }
        match FETCH_RT.block_on(retried(|| fetch_object_once(&self.url))) {
            Ok(Some(bytes)) => {
                let bytes = Arc::new(bytes);
                RANGE_CACHE.publish(&key, Some(bytes.clone()));
                Ok(Some(bytes))
            }
            Ok(None) => {
                RANGE_CACHE.publish(&key, None);
                Ok(None)
            }
            Err(e) => {
                RANGE_CACHE.publish(&key, None);
                Err(e)
            }
        }
    }
}

impl RangeRead for HttpRange {
    fn read_range(
        &self,
        offset: u64,
        len: u64,
    ) -> core::result::Result<Vec<u8>, terrano_core::Error> {
        Ok(self.read_ranges(&[(offset, len)])?.remove(0))
    }

    /// misses fetch concurrently on the dedicated runtime. claims are
    /// held only while their fetches run, and waiting on another
    /// caller's in-flight fetch happens after every own claim has been
    /// published, so callers cannot deadlock on each other's claims
    fn read_ranges(
        &self,
        ranges: &[(u64, u64)],
    ) -> core::result::Result<Vec<Vec<u8>>, terrano_core::Error> {
        let mut out: Vec<Option<Vec<u8>>> = vec![None; ranges.len()];
        let mut mine = Vec::new();
        let mut theirs = Vec::new();
        for (i, &(offset, len)) in ranges.iter().enumerate() {
            let key = self.range_key(offset, len);
            match RANGE_CACHE.probe(&key) {
                Probe::Ready(bytes) => out[i] = Some((*bytes).clone()),
                Probe::Claimed => mine.push(i),
                Probe::InFlight => theirs.push(i),
            }
        }

        let mut first_err = None;
        if !mine.is_empty() {
            let fetched = FETCH_RT.block_on(futures::future::join_all(mine.iter().map(|&i| {
                let (offset, len) = ranges[i];
                async move { (i, fetch_range(self, offset, len).await) }
            })));
            for (i, result) in fetched {
                let (offset, len) = ranges[i];
                let key = self.range_key(offset, len);
                match result {
                    Ok(bytes) => {
                        let bytes = Arc::new(bytes);
                        RANGE_CACHE.publish(&key, Some(bytes.clone()));
                        out[i] = Some((*bytes).clone());
                    }
                    Err(e) => {
                        RANGE_CACHE.publish(&key, None);
                        first_err.get_or_insert(e);
                    }
                }
            }
        }
        if let Some(e) = first_err {
            return Err(e);
        }

        for i in theirs {
            let (offset, len) = ranges[i];
            let key = self.range_key(offset, len);
            out[i] = Some(match RANGE_CACHE.get_or_claim(&key) {
                Some(bytes) => (*bytes).clone(),
                // the fetch that was in flight failed, this caller takes over
                None => self.fetch_claimed(&key)?,
            });
        }

        Ok(out
            .into_iter()
            .map(|o| o.expect("every range resolved"))
            .collect())
    }
}
