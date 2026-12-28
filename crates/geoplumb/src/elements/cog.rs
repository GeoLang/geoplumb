use std::fs::File;
use std::io::Write;
use std::iter::repeat_n;
use std::path::Path;
use std::sync::Arc;

use crate::bands::{RasterBands, gathered, narrowed, narrowed_like, picked, with_nodata};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField, ValueKind, gdal_type_name,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{CellsHeldByRead, Source};
use crate::elements::file_stamp;
use crate::elements::pam::{PamDataset, read_pam, sidecar_path};
use crate::elements::remote::RemoteRange;
use crate::elements::square_grid::{StoredRaster, square_pixel_grid};
use crate::elements::stored_grid::MOST_CELLS_PER_READ;
use crate::error::{Error, Result};
use crate::resample::reduce_block;
use crate::spill::Fnv1a;
use crate::window::{Bbox, GridSpec, WindowReq};
use futures::future::BoxFuture;
use terrano_core::{
    CogLevel, CogReader, GeoTiffMetadata, Georeferencing, MaskedBands, Nodata, RangeRead, Raster,
    SampleGrid, TypedBand,
};

#[derive(Clone, Copy)]
pub(crate) struct CogGrid {
    pub(crate) origin_x: f64,
    pub(crate) origin_y: f64,
    pub(crate) unit_width: f64,
    pub(crate) unit_height: f64,
}

impl CogGrid {
    pub(crate) fn in_crs_units(origin_x: f64, origin_y: f64) -> CogGrid {
        CogGrid {
            origin_x,
            origin_y,
            unit_width: 1.0,
            unit_height: 1.0,
        }
    }
}

pub struct CogSrc<R: RangeRead + Send + Sync + 'static> {
    reader: Arc<CogReader<R>>,
    grid: CogGrid,
    base_resolution: f64,
    bands: u16,
    crs: Crs,
    value_kinds: BandKinds,
    dtype: Dtype,
    nodata: Option<Nodata>,
    masked: bool,
    reads_overviews: bool,
    file_version: Option<String>,
}

impl CogSrc<File> {
    pub fn open_file(
        path: &Path,
        value_kinds: impl Into<BandKinds>,
        nodata: Option<f64>,
    ) -> Result<Self> {
        CogSrc::open_file_cells(path, value_kinds, nodata)?.square_cells()
    }

    pub fn open_file_cells(
        path: &Path,
        value_kinds: impl Into<BandKinds>,
        nodata: Option<f64>,
    ) -> Result<StoredRaster<Self>> {
        let file_version = image_file_version(path);
        let (reader, pam) = open_local_tiff(path)?;
        CogSrc::with_reader(reader, value_kinds.into(), nodata, pam, Some(file_version))
    }
}

impl CogSrc<RemoteRange> {
    pub fn open_url_cells(
        url: &str,
        value_kinds: impl Into<BandKinds>,
        nodata: Option<f64>,
    ) -> Result<StoredRaster<Self>> {
        let range = RemoteRange::pinned(url)?;
        let file_version = range.url_and_pinned_version();
        CogSrc::open_bytes(range, value_kinds.into(), nodata, Some(file_version))
    }
}

pub(crate) fn image_file_version(path: &Path) -> String {
    let sidecar_stamps =
        [".ovr", ".msk", ".aux.xml"].map(|extension| file_stamp(&sidecar_path(path, extension)));
    format!("{path:?} {} {sidecar_stamps:?}", file_stamp(path))
}

fn open_sidecar(path: &Path, extension: &str) -> Result<Option<File>> {
    let sidecar = sidecar_path(path, extension);
    match File::open(&sidecar) {
        Ok(file) => Ok(Some(file)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::Source(format!("{}: {e}", sidecar.display()))),
    }
}

fn with_sidecar_overviews(reader: CogReader<File>, path: &Path) -> Result<CogReader<File>> {
    // gdal reads overviews from an .ovr beside a tiff without internal ones
    if reader.levels().len() == 1
        && let Some(overviews) = open_sidecar(path, ".ovr")?
    {
        return Ok(reader.with_overview_file(overviews)?);
    }
    Ok(reader)
}

pub fn open_local_tiff(path: &Path) -> Result<(CogReader<File>, PamDataset)> {
    let file = File::open(path).map_err(|e| Error::Source(e.to_string()))?;
    let mut reader = with_sidecar_overviews(CogReader::open(file)?, path)?;
    // gdal reads the mask from a .msk beside a tiff without an internal one
    if !reader.levels()[0].masked()
        && let Some(masks) = open_sidecar(path, ".msk")?
    {
        reader = reader.with_mask_file(masks)?;
    }
    let format = reader.levels()[0].sample_format();
    let bands = usize::from(band_count(&reader)?);
    let pam = read_pam(path, bands, format).map_err(Error::Source)?;
    Ok((reader, pam))
}

pub fn in_stored_row_order<R: RangeRead>(reader: CogReader<R>) -> CogReader<R> {
    // CogReader reverses the rows of a south-up file
    reader.with_geotransform([0.0, 1.0, 0.0, 0.0, 0.0, -1.0])
}

pub(crate) fn pixel_grid<R: RangeRead>(reader: &CogReader<R>) -> Result<GeoTiffMetadata> {
    let meta = reader.meta()?;
    square_pixel_grid(file_geotransform(reader)?).map_err(Error::Source)?;
    Ok(meta.clone())
}

fn file_geotransform<R: RangeRead>(reader: &CogReader<R>) -> Result<[f64; 6]> {
    if let Georeferencing::Rotated(geotransform) = reader.georeferencing() {
        return Ok(*geotransform);
    }
    let meta = reader.meta()?;
    Ok([
        meta.origin_x,
        meta.pixel_width,
        0.0,
        meta.origin_y,
        0.0,
        -meta.pixel_height,
    ])
}

fn pam_nodata(pam: &PamDataset) -> Result<Option<Nodata>> {
    let [first, rest @ ..] = pam.nodata.as_slice() else {
        return Ok(None);
    };
    if rest.iter().any(|band| band != first) {
        return Err(Error::Source(format!(
            "the .aux.xml gives the bands the nodata values {:?}, and a cog layer takes one",
            pam.nodata
        )));
    }
    Ok(*first)
}

impl<R: RangeRead + Send + Sync + 'static> CogSrc<R> {
    pub fn open(source: R, value_kinds: impl Into<BandKinds>, nodata: Option<f64>) -> Result<Self> {
        CogSrc::open_cells(source, value_kinds, nodata)?.square_cells()
    }

    pub fn open_cells(
        source: R,
        value_kinds: impl Into<BandKinds>,
        nodata: Option<f64>,
    ) -> Result<StoredRaster<Self>> {
        CogSrc::open_bytes(source, value_kinds.into(), nodata, None)
    }

    fn open_bytes(
        source: R,
        value_kinds: BandKinds,
        nodata: Option<f64>,
        file_version: Option<String>,
    ) -> Result<StoredRaster<Self>> {
        let reader = CogReader::open(source)?;
        let pam = PamDataset {
            crs: None,
            geotransform: None,
            nodata: Vec::new(),
        };
        CogSrc::with_reader(reader, value_kinds, nodata, pam, file_version)
    }

    fn with_reader(
        reader: CogReader<R>,
        value_kinds: BandKinds,
        nodata: Option<f64>,
        pam: PamDataset,
        file_version: Option<String>,
    ) -> Result<StoredRaster<Self>> {
        let reader = pam.georeference(reader);
        let geotransform = file_geotransform(&reader)?;
        let bands = band_count(&reader)?;
        if !value_kinds.fits(usize::from(bands)) {
            return Err(Error::Source(format!(
                "{value_kinds:?} does not fit a cog of {bands} bands"
            )));
        }
        let format = reader.levels()[0].sample_format();
        if let (Some(nodata), false) = (nodata, format.fits_f64()) {
            return Err(Error::Source(format!(
                "the layer's nodata {nodata} is read as an f64, and a cog of {} cells takes its \
                 nodata from its GDAL_NODATA tag",
                gdal_type_name(format)
            )));
        }
        let nodata = nodata.map(Nodata::F64);
        let file_nodata = match reader.levels()[0].nodata() {
            Some(nodata) => Some(nodata),
            None => pam_nodata(&pam)?,
        };
        let averages =
            (0..usize::from(bands)).any(|band| value_kinds.band(band) != ValueKind::Categorical);
        // overviews average in the cells whose nodata value only the layer declares
        let reads_overviews = !averages || nodata.is_none_or(|nodata| file_nodata == Some(nodata));
        // gdal takes the tiff's GDAL_NODATA before the one in the .aux.xml, and the .aux.xml SRS before the geokeys
        let nodata = match reader.levels()[0].nodata() {
            Some(_) => nodata,
            None => nodata.or(pam_nodata(&pam)?),
        };
        let crs = match pam.crs {
            Some(crs) => crs,
            None if reader.geo_keys().keys.is_empty() => Crs::unreferenced(),
            None => Crs::from_geo_keys(reader.geo_keys())?,
        };
        let dtype = stored_dtype(&reader, nodata)?;
        let nodata = match dtype.fits_f64() {
            true => nodata,
            false => dtype.declared_nodata(),
        };
        let base = &reader.levels()[0];
        let masked = base.masked() && !dtype.marks_absent_cells();
        let (grid, base_resolution) = match square_pixel_grid(geotransform) {
            Ok(square) => (
                CogGrid::in_crs_units(square.origin_x, square.origin_y),
                square.pixel_size,
            ),
            Err(_) => (
                CogGrid {
                    origin_x: 0.0,
                    origin_y: 0.0,
                    unit_width: base.pixel_width,
                    unit_height: base.pixel_height,
                },
                1.0,
            ),
        };
        let cells = CogSrc {
            grid,
            base_resolution,
            bands,
            crs,
            value_kinds,
            dtype,
            nodata,
            masked,
            reads_overviews,
            file_version,
            reader: Arc::new(reader),
        };
        Ok(StoredRaster {
            cells,
            geotransform,
        })
    }

    pub fn bands(&self) -> u16 {
        self.bands
    }

    fn level_read_at(&self, resolution: f64) -> &CogLevel {
        let level = match self.reads_overviews {
            true => self.reader.select_level(resolution * self.grid.unit_width),
            false => 0,
        };
        &self.reader.levels()[level]
    }

    pub fn extent(&self) -> Bbox {
        let base = &self.reader.levels()[0];
        let grid = &self.grid;
        Bbox {
            min_x: grid.origin_x,
            max_x: grid.origin_x + base.width as f64 * (base.pixel_width / grid.unit_width),
            max_y: grid.origin_y,
            min_y: grid.origin_y - base.height as f64 * (base.pixel_height / grid.unit_height),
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
    let dtype = stored_dtype(reader, nodata.map(Nodata::F64))?;
    match dtype.fits_f64() {
        true => Ok(dtype),
        false => Err(Error::Source(format!(
            "{} samples are read by the cog and vrt sources, and not by this one",
            gdal_type_name(dtype.format())
        ))),
    }
}

fn stored_dtype<R: RangeRead>(reader: &CogReader<R>, nodata: Option<Nodata>) -> Result<Dtype> {
    let levels = reader.levels();
    let base = levels
        .first()
        .ok_or_else(|| Error::Source("cog has no levels".into()))?;
    let (format, file_nodata) = (base.sample_format(), base.nodata());
    for (index, level) in levels.iter().enumerate() {
        // gdal 3.13 writes no GDAL_NODATA on the overviews of a 64 bit integer cog
        let same_nodata =
            level.nodata() == file_nodata || (level.nodata().is_none() && !format.fits_f64());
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
        let mut layout = Fnv1a::new();
        write!(layout, "{:?}", self.reader.levels()).expect("hashing never fails");
        format!(
            "CogSrc file_version={:?} meta={:?} layout={:016x} value_kinds={:?} nodata={:?}",
            self.file_version,
            self.reader.georeferencing(),
            layout.finish(),
            self.value_kinds,
            self.nodata
        )
    }

    fn identity_names_data_version(&self) -> bool {
        self.file_version.is_some()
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
            origin_x: self.grid.origin_x,
            origin_y: self.grid.origin_y,
            base_resolution: self.base_resolution,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(CogSrc::extent(self))
    }

    fn cells_held_by_read(&self, resolution: f64, side_px: f64) -> CellsHeldByRead {
        let level = self.level_read_at(resolution);
        let level_px = resolution * self.grid.unit_width / level.pixel_width;
        let columns = (side_px * level_px).min(level.width as f64);
        let cells_per_row = columns * level.samples as f64;
        let rows = (side_px * level_px)
            .min(level.height as f64)
            .min((MOST_CELLS_PER_READ as f64 / cells_per_row).max(level.tile_height as f64));
        CellsHeldByRead {
            window: columns * rows,
            decoded_block: (level.tile_width * level.tile_height) as f64,
        }
    }

    fn cells_decoded_by_read(&self, resolution: f64, columns_px: f64, rows_px: f64) -> f64 {
        let level = self.level_read_at(resolution);
        let level_px = resolution * self.grid.unit_width / level.pixel_width;
        let decoded = |cells: f64, level_cells: usize, block_cells: usize| {
            let block_cells = block_cells as f64;
            (cells.min(level_cells as f64) / block_cells).ceil() * block_cells
        };
        decoded(columns_px * level_px, level.width, level.tile_width)
            * decoded(rows_px * level_px, level.height, level.tile_height)
    }

    fn palette(&self) -> Option<Vec<[u16; 3]>> {
        self.reader.levels()[0].palette().map(<[[u16; 3]]>::to_vec)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let reader = self.reader.clone();
        let req = *req;
        let (grid, crs) = (self.grid, self.crs.clone());
        let value_kinds = self.value_kinds.clone();
        let read = match (self.masked, self.reads_overviews) {
            (true, _) => CogRead::Masked(self.dtype),
            (false, true) => CogRead::Typed(self.nodata),
            (false, false) => CogRead::TypedAtFullResolution(self.nodata),
        };
        Box::pin(async move {
            crate::engine::offload(move || {
                read_chunk(&reader, &req, grid, crs, &value_kinds, read).map(Chunk::Raster)
            })
            .await
        })
    }
}

pub(crate) fn read_window<R: RangeRead>(
    reader: &CogReader<R>,
    level: usize,
    (col0, row0): (usize, usize),
    (cols, rows): (usize, usize),
    nodata: Option<Nodata>,
) -> Result<Vec<TypedBand>> {
    let format = reader.levels()[level].sample_format();
    let (Some(declared), true) = (nodata, format.fits_f64()) else {
        let stored = reader.read_window_typed(level, col0, row0, cols, rows)?;
        return Ok(match nodata {
            None => stored,
            Some(_) => stored
                .iter()
                .map(|band| with_nodata(band, nodata))
                .collect(),
        });
    };
    let dtype = Dtype::from_format(format, nodata)?;
    let sentinel = declared.f64();
    let window = reader.read_window_bands(level, col0, row0, cols, rows)?;
    window
        .into_bands()
        .into_iter()
        .map(|band| {
            let cell_size = band.cell_size;
            let values = band
                .into_data()
                .into_iter()
                .map(|value| match Some(value) == sentinel {
                    true => f64::NAN,
                    false => value,
                })
                .collect();
            narrowed(dtype, cols, rows, cell_size, values)
        })
        .collect()
}

#[derive(Clone)]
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
        LevelAxis::reading((0..outputs).map(pixels_under).collect())
    }

    fn reading(mut level_pixels: Vec<Vec<(usize, usize)>>) -> Self {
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

    fn strips(&self, most_read: usize) -> Vec<LevelAxis> {
        let mut bounds = vec![0];
        let mut strip_start = None;
        for (output, pixels) in self.level_pixels.iter().enumerate() {
            let (Some(&(first, _)), Some(&(last, _))) = (pixels.first(), pixels.last()) else {
                continue;
            };
            let start = *strip_start.get_or_insert(first);
            if first > start && last + 1 - start > most_read {
                bounds.push(output);
                strip_start = Some(first);
            }
        }
        bounds.push(self.level_pixels.len());
        bounds
            .windows(2)
            .map(|outputs| {
                let mut strip =
                    LevelAxis::reading(self.level_pixels[outputs[0]..outputs[1]].to_vec());
                strip.read_start += self.read_start;
                strip
            })
            .collect()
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

    fn row_strips(&self, most_rows_read: usize) -> Vec<LevelSampling> {
        self.rows
            .strips(most_rows_read)
            .into_iter()
            .map(|rows| LevelSampling {
                factor: self.factor,
                cell_size: self.cell_size,
                columns: self.columns.clone(),
                rows,
            })
            .collect()
    }

    pub(crate) fn in_strips(
        &self,
        most_rows_read: usize,
        read_strip: impl Fn(&LevelSampling) -> Result<RasterBands>,
    ) -> Result<RasterBands> {
        let mut strips = self
            .row_strips(most_rows_read)
            .iter()
            .map(read_strip)
            .collect::<Result<Vec<_>>>()?;
        match strips.len() {
            1 => Ok(strips.remove(0)),
            _ => stacked(&strips),
        }
    }

    pub(crate) fn output_band(
        &self,
        window_band: &TypedBand,
        value_kind: ValueKind,
    ) -> Result<TypedBand> {
        let cols = self.columns.level_pixels.len();
        let rows = self.rows.level_pixels.len();
        let read_cols = self.columns.read_len;
        // gdal's nearest overview takes the upper left cell of each block
        if self.factor == 1 || !window_band.format().fits_f64() {
            return Ok(picked(window_band, cols, rows, self.cell_size, |index| {
                let &(column, _) = self.columns.level_pixels[index % cols].first()?;
                let &(row, _) = self.rows.level_pixels[index / cols].first()?;
                Some(row * read_cols + column)
            }));
        }
        let window = window_band.to_raster()?;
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
    Typed(Option<Nodata>),
    TypedAtFullResolution(Option<Nodata>),
    Masked(Dtype),
}

pub(crate) fn read_chunk<R: RangeRead>(
    reader: &CogReader<R>,
    req: &WindowReq,
    grid: CogGrid,
    crs: Crs,
    value_kinds: &BandKinds,
    read: CogRead,
) -> Result<RasterChunk> {
    let level = match read {
        CogRead::TypedAtFullResolution(_) => 0,
        CogRead::Typed(_) | CogRead::Masked(_) => {
            reader.select_level(req.resolution * grid.unit_width)
        }
    };
    let cog_level = &reader.levels()[level];
    let sampling = LevelSampling::new(
        req,
        (grid.origin_x, grid.origin_y),
        (
            cog_level.pixel_width / grid.unit_width,
            cog_level.pixel_height / grid.unit_height,
        ),
        (cog_level.width, cog_level.height),
    );
    let cells_per_row = sampling.columns.read_len.max(1) * cog_level.samples;
    // strips shorter than the file's blocks decode the same blocks again
    let most_rows_read = (MOST_CELLS_PER_READ / cells_per_row).max(cog_level.tile_height);
    let bands = sampling.in_strips(most_rows_read, |strip| {
        read_strip(reader, level, strip, value_kinds, read)
    })?;
    Ok(RasterChunk {
        bands,
        bbox: req.bbox,
        resolution: req.resolution,
        crs,
    })
}

fn stacked(strips: &[RasterBands]) -> Result<RasterBands> {
    let width = strips[0].width();
    let strip_rows: Vec<(usize, usize)> = strips
        .iter()
        .enumerate()
        .flat_map(|(strip, bands)| (0..bands.height()).map(move |row| (strip, row)))
        .collect();
    let stack = |parts: Vec<&TypedBand>| {
        let cell_size = parts[0].cell_size();
        gathered(&parts, width, strip_rows.len(), cell_size, |index| {
            let (strip, row) = strip_rows[index / width];
            Some((strip, row * width + index % width))
        })
    };
    let bands = (0..strips[0].band_count())
        .map(|band| stack(strips.iter().map(|strip| &strip.bands()[band]).collect()))
        .collect::<Result<_>>()?;
    let masks: Option<Vec<&TypedBand>> = strips.iter().map(RasterBands::mask).collect();
    match masks {
        Some(masks) => RasterBands::with_mask(bands, stack(masks)?),
        None => RasterBands::new(bands),
    }
}

fn read_strip<R: RangeRead>(
    reader: &CogReader<R>,
    level: usize,
    sampling: &LevelSampling,
    value_kinds: &BandKinds,
    read: CogRead,
) -> Result<RasterBands> {
    let start = (sampling.columns.read_start, sampling.rows.read_start);
    let size = (sampling.columns.read_len, sampling.rows.read_len);
    match read {
        CogRead::Typed(nodata) | CogRead::TypedAtFullResolution(nodata) => {
            let window = read_window(reader, level, start, size, nodata)?;
            let bands = window
                .iter()
                .enumerate()
                .map(|(bi, band)| sampling.output_band(band, value_kinds.band(bi)))
                .collect::<Result<_>>()?;
            RasterBands::new(bands)
        }
        CogRead::Masked(dtype) => {
            let window = reader.read_window_masked(level, start.0, start.1, size.0, size.1)?;
            let pixel_width = reader.levels()[level].pixel_width;
            masked_output(sampling, window, dtype, value_kinds, pixel_width)
        }
    }
}

fn masked_output(
    sampling: &LevelSampling,
    window: MaskedBands,
    dtype: Dtype,
    value_kinds: &BandKinds,
    pixel_width: f64,
) -> Result<RasterBands> {
    let (cols, rows) = (sampling.columns.read_len, sampling.rows.read_len);
    if sampling.factor == 1 || !dtype.fits_f64() {
        let mask = mask_band(&window.valid, cols, rows, pixel_width);
        let bands = window
            .bands
            .iter()
            .enumerate()
            .map(|(bi, band)| sampling.output_band(band, value_kinds.band(bi)))
            .collect::<Result<_>>()?;
        let mask = sampling.output_band(&mask, ValueKind::Categorical)?;
        return RasterBands::with_mask(bands, mask);
    }
    // a block reduces only its valid cells, and a block with none is masked
    let reduced: Vec<Raster> = window
        .bands
        .iter()
        .enumerate()
        .map(|(bi, band)| {
            let values = band
                .to_raster()?
                .data()
                .iter()
                .zip(&window.valid)
                .map(|(&value, &valid)| if valid { value } else { f64::NAN })
                .collect();
            let widened = Raster::from_vec(cols, rows, values, pixel_width, f64::NAN)?;
            Ok(sampling
                .output_band(&TypedBand::F64(widened), value_kinds.band(bi))?
                .to_raster()?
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
        .collect::<Result<_>>()?;
    RasterBands::with_mask(bands, mask)
}

pub(crate) fn mask_band(valid: &[bool], width: usize, height: usize, cell_size: f64) -> TypedBand {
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
