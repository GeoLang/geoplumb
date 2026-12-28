use std::io::{Seek, Write};
use std::num::NonZeroUsize;
use std::sync::Arc;

use futures::{FutureExt, StreamExt};
use terrano_core::{
    CogParams, CogTile, Compression, EncodedTile, Nodata, Predictor, SampleFormat, TypedBand,
    cog_tile_order, encoded_mask_tile, encoded_tile, typed_tile_bytes, write_cog_encoded_tiles,
};

use crate::caps::{Caps, Crs, Dtype, RasterCaps, gdal_type_name};
use crate::chunk::RasterChunk;
use crate::elements::rpc::apply_geotransform;
use crate::encode::{jpeg_image, png_image, webp_image};
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::resample::resample_to_grid;
use crate::window::{Bbox, TimeInterval, WindowReq};
use serde::{Deserialize, Serialize};

pub const COG_TILE_PX: usize = 512;
// gdal's GTiff driver writes 256 px tiles under TILED=YES
const GEOTIFF_TILE_PX: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TiffLayout {
    Cog,
    Tiled,
    Striped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TiffOptions {
    pub layout: TiffLayout,
    pub compression: Compression,
    pub predictor: Predictor,
}

impl TiffOptions {
    pub const DEFLATE_COG: TiffOptions = TiffOptions {
        layout: TiffLayout::Cog,
        compression: Compression::Deflate,
        predictor: Predictor::None,
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct ExportGrid {
    pub origin_x: f64,
    pub origin_y: f64,
    pub pixel_size: f64,
    pub cols: usize,
    pub rows: usize,
}

impl ExportGrid {
    pub fn bbox(&self) -> Bbox {
        Bbox::new(
            self.origin_x,
            self.origin_y - self.rows as f64 * self.pixel_size,
            self.origin_x + self.cols as f64 * self.pixel_size,
            self.origin_y,
        )
    }

    pub fn level(&self, level: usize) -> ExportGrid {
        let factor = 1usize << level;
        ExportGrid {
            pixel_size: self.pixel_size * factor as f64,
            cols: self.cols.div_ceil(factor),
            rows: self.rows.div_ceil(factor),
            ..*self
        }
    }

    fn block(&self, params: &CogParams, tile: CogTile) -> ExportGrid {
        let (block_width, block_height) = (params.tile_width as usize, params.tile_height as usize);
        let first_col = tile.col * block_width;
        let first_row = tile.row * block_height;
        ExportGrid {
            origin_x: self.origin_x + first_col as f64 * self.pixel_size,
            origin_y: self.origin_y - first_row as f64 * self.pixel_size,
            pixel_size: self.pixel_size,
            cols: (self.cols - first_col).min(block_width),
            rows: (self.rows - first_row).min(block_height),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GeoreferencedGrid {
    pub grid: ExportGrid,
    pub geotransform: [f64; 6],
}

impl From<ExportGrid> for GeoreferencedGrid {
    fn from(grid: ExportGrid) -> GeoreferencedGrid {
        GeoreferencedGrid {
            grid,
            geotransform: [
                grid.origin_x,
                grid.pixel_size,
                0.0,
                grid.origin_y,
                0.0,
                -grid.pixel_size,
            ],
        }
    }
}

impl GeoreferencedGrid {
    pub fn of_stored_cells(grid: ExportGrid, cell_geotransform: &[f64; 6]) -> GeoreferencedGrid {
        let [_, x_per_column, x_per_row, _, y_per_column, y_per_row] = *cell_geotransform;
        let (origin_x, origin_y) =
            apply_geotransform(cell_geotransform, grid.origin_x, -grid.origin_y);
        GeoreferencedGrid {
            grid,
            geotransform: [
                origin_x,
                x_per_column * grid.pixel_size,
                x_per_row * grid.pixel_size,
                origin_y,
                y_per_column * grid.pixel_size,
                y_per_row * grid.pixel_size,
            ],
        }
    }
}

const MAX_OVERVIEW_LEVELS: f64 = 5.0;

pub fn overview_levels(cols: usize, rows: usize) -> u32 {
    let max_side = cols.max(rows) as f64;
    (max_side / COG_TILE_PX as f64)
        .log2()
        .ceil()
        .clamp(0.0, MAX_OVERVIEW_LEVELS) as u32
}

fn tile_from_chunk(
    chunk: &RasterChunk,
    data_bounds: Option<Bbox>,
    tile: &ExportGrid,
    caps: &RasterCaps,
) -> Result<RasterChunk> {
    let bbox = tile.bbox();
    let resolution = chunk.resolution;
    let col0 = (bbox.min_x - chunk.bbox.min_x) / resolution;
    let row0 = (chunk.bbox.max_y - bbox.max_y) / resolution;
    let same_resolution = (tile.pixel_size / resolution - 1.0).abs() < 1e-9;
    let whole_pixel_offset =
        (col0 - col0.round()).abs() < 1e-6 && (row0 - row0.round()).abs() < 1e-6;
    let covers_tile = col0.round() >= 0.0
        && row0.round() >= 0.0
        && col0.round() as usize + tile.cols <= chunk.width()
        && row0.round() as usize + tile.rows <= chunk.height();
    if same_resolution && whole_pixel_offset && covers_tile {
        return Ok(chunk.crop_to(&bbox));
    }
    if caps.masked {
        return Err(Error::Write(
            "a masked layer exports only on its own pixel grid, since resampling drops the mask"
                .into(),
        ));
    }
    chunk.bands.refuse_resampling_copy_only_cells()?;
    resample_to_grid(
        &chunk.cropped_to_extent(data_bounds),
        &bbox,
        tile.cols,
        tile.rows,
        &caps.value_kinds,
    )
}

async fn pull_onto_grid(
    engine: &Engine,
    node: NodeId,
    grid: &ExportGrid,
    time: Option<TimeInterval>,
    caps: &RasterCaps,
) -> Result<RasterChunk> {
    let request = WindowReq {
        bbox: grid.bbox(),
        resolution: grid.pixel_size,
        time,
    };
    let chunk = engine.pull_as_stored(node, request).await?.into_raster()?;
    let on_grid = chunk.width() == grid.cols
        && chunk.height() == grid.rows
        && (chunk.bbox.min_x - grid.origin_x).abs() < chunk.resolution / 2.0
        && (chunk.bbox.max_y - grid.origin_y).abs() < chunk.resolution / 2.0
        && (chunk.resolution / grid.pixel_size - 1.0).abs() < 1e-9;
    match on_grid {
        true => Ok(chunk),
        false => tile_from_chunk(&chunk, engine.data_bounds(node), grid, caps),
    }
}

pub(crate) struct OutputCells<'a> {
    engine: &'a Engine,
    node: NodeId,
    pub(crate) caps: &'a RasterCaps,
    pub(crate) grid: ExportGrid,
    time: Option<TimeInterval>,
}

impl<'a> OutputCells<'a> {
    pub(crate) fn new(
        engine: &'a Engine,
        node: NodeId,
        grid: ExportGrid,
        time: Option<TimeInterval>,
    ) -> Result<OutputCells<'a>> {
        let Caps::Raster(caps) = engine.caps(node) else {
            return Err(Error::Kind("raster"));
        };
        if caps.masked {
            return Err(Error::MaskedPull { node });
        }
        Ok(OutputCells {
            engine,
            node,
            caps,
            grid,
            time,
        })
    }

    pub(crate) fn refuse_palette(&self, format: &str) -> Result<()> {
        match self.engine.palette(self.node) {
            Some(_) => Err(Error::Write(format!(
                "the layer has a colour table, which {format} has no place for, and --dtype {} \
                 writes the cells without it",
                self.caps.dtypes.band(0).format().name()
            ))),
            None => Ok(()),
        }
    }

    pub(crate) async fn for_each_strip(
        &self,
        mut write: impl FnMut(usize, RasterChunk) -> Result<()>,
    ) -> Result<()> {
        let ExportGrid {
            origin_y,
            pixel_size,
            rows,
            ..
        } = self.grid;
        for first_row in (0..rows).step_by(COG_TILE_PX) {
            let strip_grid = ExportGrid {
                origin_y: origin_y - first_row as f64 * pixel_size,
                rows: COG_TILE_PX.min(rows - first_row),
                ..self.grid
            };
            let strip =
                pull_onto_grid(self.engine, self.node, &strip_grid, self.time, self.caps).await?;
            write(first_row, strip)?;
        }
        Ok(())
    }
}

fn rows_per_strip(grid: &ExportGrid) -> usize {
    // a strip of about as many pixels as a cog tile keeps each pull the size of a tile pull
    (COG_TILE_PX * COG_TILE_PX / grid.cols).clamp(1, grid.rows)
}

pub(crate) struct PixelScale {
    pub(crate) width: f64,
    pub(crate) height: f64,
}

pub(crate) fn pixel_scale(geotransform: &[f64; 6]) -> Result<PixelScale> {
    let [_, width, row_rotation, _, column_rotation, row_step] = *geotransform;
    if row_rotation != 0.0 || column_rotation != 0.0 || width <= 0.0 || row_step >= 0.0 {
        return Err(Error::Write(format!(
            "the cells have the geotransform {geotransform:?}, and a geotiff is written with a \
             ModelPixelScale, which holds no rotated, flipped or south-up cells"
        )));
    }
    Ok(PixelScale {
        width,
        height: -row_step,
    })
}

pub struct WrittenGeotiff<W> {
    pub tiff: W,
    pub aux_xml: Option<String>,
}

pub async fn write_geotiff<W: Write + Seek + Send + 'static>(
    engine: Arc<Engine>,
    node: NodeId,
    georeferenced: impl Into<GeoreferencedGrid>,
    time: Option<TimeInterval>,
    options: TiffOptions,
    mut writer: W,
) -> Result<WrittenGeotiff<W>> {
    let GeoreferencedGrid { grid, geotransform } = georeferenced.into();
    let pixel_scale = pixel_scale(&geotransform)?;
    let Caps::Raster(caps) = engine.caps(node) else {
        return Err(Error::Kind("raster"));
    };
    let geo_keys = caps.crs.geo_keys()?;
    // gdal writes a crs with no geokeys to the .aux.xml with the geotransform, and no geokeys to the tiff
    let aux_xml = geo_keys
        .is_none()
        .then(|| pam_dataset_xml(&geotransform, &caps.crs, []));
    let bands = usize::from(caps.bands);
    let first = caps.dtypes.band(0);
    let one_dtype = (1..bands).all(|band| caps.dtypes.band(band) == first);
    if let (false, Some(copy_only)) = (one_dtype, caps.dtypes.copy_only()) {
        return Err(Error::Write(format!(
            "the bands have different sample types or nodata values, a geotiff has one of each, and \
             {} cells are not converted to f64 to share one, so pick bands of one type",
            gdal_type_name(copy_only.format())
        )));
    }
    // a cog level has one sample format and one nodata value for every band
    let dtype = if one_dtype { first } else { Dtype::F64 };
    let (block_width, block_height, levels) = match options.layout {
        TiffLayout::Cog => (
            COG_TILE_PX,
            COG_TILE_PX,
            overview_levels(grid.cols, grid.rows),
        ),
        TiffLayout::Tiled => (GEOTIFF_TILE_PX, GEOTIFF_TILE_PX, 0),
        TiffLayout::Striped => (grid.cols, rows_per_strip(&grid), 0),
    };
    let palette = engine.palette(node).map(|colours| {
        let mut colours = colours.to_vec();
        // tiff ColorMap holds an entry for each sample value, and gdal pads a shorter colour table with black
        if let SampleFormat::U8 | SampleFormat::U16 = dtype.format() {
            let entries = 1usize << dtype.format().bits();
            if colours.len() < entries {
                colours.resize(entries, [0, 0, 0]);
            }
        }
        colours
    });
    let params = CogParams {
        tile_width: block_width as u32,
        tile_height: block_height as u32,
        overview_levels: levels,
        geo_keys: geo_keys.unwrap_or_default(),
        origin_x: geotransform[0],
        origin_y: geotransform[3],
        pixel_width: pixel_scale.width,
        pixel_height: pixel_scale.height,
        compression: options.compression,
        predictor: options.predictor,
        striped: options.layout == TiffLayout::Striped,
        format: dtype.format(),
        nodata: dtype.declared_nodata(),
        palette,
        mask: caps.masked,
    };
    let order = cog_tile_order(grid.cols, grid.rows, &params);
    let params = Arc::new(params);
    let in_flight = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let (sender, mut receiver) = tokio::sync::mpsc::channel(in_flight);
    let writing = {
        let params = Arc::clone(&params);
        tokio::task::spawn_blocking(move || -> Result<W> {
            let tiles = std::iter::from_fn(|| receiver.blocking_recv().map(Ok));
            write_cog_encoded_tiles(grid.cols, grid.rows, bands, &params, tiles, &mut writer)?;
            Ok(writer)
        })
    };
    // gdal_translate reads a source in full width strips, in order, after advising it of the whole image
    engine.advise_read(node, true);
    let pull_strip = |strip: Vec<CogTile>| {
        let (engine, params) = (&engine, &params);
        async move {
            let level_grid = grid.level(strip[0].level);
            let first_row = strip[0].row;
            let first_tile = level_grid.block(params, strip[0]);
            let last_tile = strip[strip.len() - 1];
            let strip_grid = ExportGrid {
                origin_y: first_tile.origin_y,
                rows: (last_tile.row - first_row) * block_height
                    + level_grid.block(params, last_tile).rows,
                ..level_grid
            };
            let exact = pull_onto_grid(engine, node, &strip_grid, time, caps).await?;
            let mask = exact.bands.mask().filter(|_| caps.masked);
            let mask = mask.map(TypedBand::to_raster).transpose()?;
            let valid = mask.map(|mask| mask.data().iter().map(|&value| value != 0.0).collect());
            let strip_bands = StripBands {
                first_row,
                bands: typed_bands(exact, dtype)?,
                valid,
            };
            Ok::<_, Error>((strip, Arc::new(strip_bands)))
        }
    };
    let encode_tile = |strip: Arc<StripBands>, tile: CogTile| {
        let params = Arc::clone(&params);
        let (task, handle) = async move {
            let row = tile.row - strip.first_row;
            // typed_tile_bytes fills cells past the band edge with nodata, or nan for floats
            let raw = typed_tile_bytes(&strip.bands, tile.col, row, &params)?;
            let width = strip.bands[0].width();
            let mask = strip
                .valid
                .as_ref()
                .map(|valid| encoded_mask_tile(valid, width, tile.col, row, &params))
                .transpose()?;
            Ok::<_, Error>(EncodedTile {
                image: encoded_tile(raw, bands, &params)?,
                mask,
            })
        }
        .remote_handle();
        tokio::spawn(task);
        handle.boxed()
    };
    // wavelet and deflate blocks of a source are decoded again for every pull that takes some of their rows
    let block_rows_per_pull = (COG_TILE_PX / block_height).max(1);
    let pull_of = |tile: &CogTile| (tile.level, tile.row / block_rows_per_pull);
    let strips: Vec<Vec<CogTile>> = order
        .chunk_by(|a, b| pull_of(a) == pull_of(b))
        .map(<[CogTile]>::to_vec)
        .collect();
    // futures cancels a remote_handle task when its handle is dropped, so a dropped export stops pulling
    let mut tiles = futures::stream::iter(strips)
        .then(pull_strip)
        .flat_map(|pulled| {
            futures::stream::iter(match pulled {
                Ok((strip, strip_bands)) => strip
                    .into_iter()
                    .map(|tile| encode_tile(Arc::clone(&strip_bands), tile))
                    .collect(),
                Err(error) => vec![futures::future::ready(Err(error)).boxed()],
            })
        })
        .buffered(in_flight)
        .boxed();
    let mut failed_tile = None;
    while let Some(tile) = tiles.next().await {
        let sent = match tile {
            Ok(bytes) => sender.send(bytes).await.is_ok(),
            Err(error) => {
                failed_tile = Some(error);
                false
            }
        };
        if !sent {
            break;
        }
    }
    drop(tiles);
    engine.advise_read(node, false);
    drop(sender);
    let written = writing.await.expect("geotiff export task panicked");
    if let Some(error) = failed_tile {
        return Err(error);
    }
    written.map(|tiff| WrittenGeotiff { tiff, aux_xml })
}

struct StripBands {
    first_row: usize,
    bands: Vec<TypedBand>,
    valid: Option<Vec<bool>>,
}

fn typed_bands(exact: RasterChunk, dtype: Dtype) -> Result<Vec<TypedBand>> {
    Ok(match dtype {
        Dtype::F64 => exact
            .bands
            .into_rasters()?
            .into_iter()
            .map(TypedBand::F64)
            .collect(),
        _ => exact.bands.into_bands(),
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpeg,
    Webp,
}

pub struct EncodedImage {
    pub image: Vec<u8>,
    pub aux_xml: String,
}

pub async fn encoded_image(
    engine: &Engine,
    node: NodeId,
    georeferenced: impl Into<GeoreferencedGrid>,
    time: Option<TimeInterval>,
    format: ImageFormat,
) -> Result<EncodedImage> {
    let GeoreferencedGrid { grid, geotransform } = georeferenced.into();
    let Caps::Raster(caps) = engine.caps(node) else {
        return Err(Error::Kind("raster"));
    };
    let request = WindowReq {
        bbox: grid.bbox(),
        resolution: grid.pixel_size,
        time,
    };
    let pulled = engine.pull(node, request).await?;
    let chunk = tile_from_chunk(pulled.raster()?, engine.data_bounds(node), &grid, caps)?;
    let image = match format {
        ImageFormat::Png => png_image(&chunk, engine.palette(node))?,
        ImageFormat::Jpeg => jpeg_image(&chunk)?,
        ImageFormat::Webp => webp_image(&chunk)?,
    };
    Ok(EncodedImage {
        image,
        aux_xml: pam_dataset_xml(
            &geotransform,
            &caps.crs,
            chunk.bands.bands().iter().map(TypedBand::declared_nodata),
        ),
    })
}

pub(crate) fn pam_dataset_xml(
    geotransform: &[f64; 6],
    crs: &Crs,
    band_nodata: impl IntoIterator<Item = Option<Nodata>>,
) -> String {
    let srs = crs
        .transform_input()
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    let mut xml = format!(
        "<PAMDataset>\n  <SRS>{srs}</SRS>\n  <GeoTransform>{}</GeoTransform>\n",
        geotransform.map(|number| number.to_string()).join(", ")
    );
    for (index, nodata) in band_nodata.into_iter().enumerate() {
        if let Some(nodata) = nodata {
            xml += &format!(
                "  <PAMRasterBand band=\"{}\">\n    <NoDataValue>{nodata}</NoDataValue>\n  </PAMRasterBand>\n",
                index + 1
            );
        }
    }
    xml + "</PAMDataset>\n"
}
