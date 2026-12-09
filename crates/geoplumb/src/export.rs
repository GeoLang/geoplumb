use std::io::{Seek, Write};
use std::num::NonZeroUsize;
use std::sync::Arc;

use futures::{FutureExt, StreamExt};
use terrano_core::{
    CogParams, CogTile, TypedBand, cog_tile_order, encoded_tile, typed_tile_bytes,
    write_cog_encoded_tiles,
};

use crate::caps::{BandKinds, Caps, Dtype};
use crate::chunk::RasterChunk;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::resample::resample_to_grid;
use crate::window::{Bbox, TimeInterval, WindowReq};

pub const COG_TILE_PX: usize = 512;

#[derive(Debug, Clone, Copy, PartialEq)]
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

    fn tile(&self, tile_col: usize, tile_row: usize) -> ExportGrid {
        let first_col = tile_col * COG_TILE_PX;
        let first_row = tile_row * COG_TILE_PX;
        ExportGrid {
            origin_x: self.origin_x + first_col as f64 * self.pixel_size,
            origin_y: self.origin_y - first_row as f64 * self.pixel_size,
            pixel_size: self.pixel_size,
            cols: (self.cols - first_col).min(COG_TILE_PX),
            rows: (self.rows - first_row).min(COG_TILE_PX),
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

fn tile_from_chunk(chunk: &RasterChunk, tile: &ExportGrid, value_kinds: &BandKinds) -> RasterChunk {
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
        return chunk.crop_to(&bbox);
    }
    resample_to_grid(chunk, &bbox, tile.cols, tile.rows, value_kinds)
}

pub async fn write_cog<W: Write + Seek + Send + 'static>(
    engine: Arc<Engine>,
    node: NodeId,
    grid: ExportGrid,
    time: Option<TimeInterval>,
    mut writer: W,
) -> Result<W> {
    let Caps::Raster(caps) = engine.caps(node) else {
        return Err(Error::Kind("raster"));
    };
    let geo_keys = caps.crs.geo_keys()?;
    let bands = usize::from(caps.bands);
    let value_kinds = caps.value_kinds.clone();
    let first = caps.dtypes.band(0);
    let one_dtype = (1..bands).all(|band| caps.dtypes.band(band) == first);
    // a cog level has one sample format and one nodata value for every band
    let dtype = if one_dtype { first } else { Dtype::F64 };
    let params = CogParams {
        tile_width: COG_TILE_PX as u32,
        tile_height: COG_TILE_PX as u32,
        overview_levels: overview_levels(grid.cols, grid.rows),
        geo_keys,
        origin_x: grid.origin_x,
        origin_y: grid.origin_y,
        pixel_width: grid.pixel_size,
        pixel_height: grid.pixel_size,
        deflate: true,
        format: dtype.format(),
        nodata: dtype.integer_nodata(),
        palette: engine.palette(node).map(<[[u16; 3]]>::to_vec),
    };
    let order = cog_tile_order(grid.cols, grid.rows, &params);
    let params = Arc::new(params);
    let value_kinds = Arc::new(value_kinds);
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
    let encode_tile = |tile: CogTile| {
        let engine = Arc::clone(&engine);
        let params = Arc::clone(&params);
        let value_kinds = Arc::clone(&value_kinds);
        let (task, handle) = async move {
            let tile_grid = grid.level(tile.level).tile(tile.col, tile.row);
            let bbox = tile_grid.bbox();
            let request = WindowReq {
                bbox,
                resolution: tile_grid.pixel_size,
                time,
            };
            let chunk = engine.pull(node, request).await?;
            let exact = tile_from_chunk(chunk.raster()?, &tile_grid, &value_kinds);
            Ok::<_, Error>(encoded_tile(tile_bytes(exact, dtype, &params)?, &params)?)
        }
        .remote_handle();
        tokio::spawn(task);
        handle
    };
    // futures cancels a remote_handle task when its handle is dropped, so a dropped export stops pulling
    let mut tiles = futures::stream::iter(order)
        .map(encode_tile)
        .buffered(in_flight);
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
    drop(sender);
    let written = writing.await.expect("cog export task panicked");
    if let Some(error) = failed_tile {
        return Err(error);
    }
    written
}

fn tile_bytes(
    exact: RasterChunk,
    dtype: Dtype,
    params: &CogParams,
) -> core::result::Result<Vec<u8>, terrano_core::Error> {
    let bands: Vec<TypedBand> = match dtype {
        Dtype::F64 => exact
            .bands
            .into_rasters()
            .into_iter()
            .map(TypedBand::F64)
            .collect(),
        _ => exact.bands.into_bands(),
    };
    // typed_tile_bytes fills cells past the band edge with nodata, or nan for floats
    typed_tile_bytes(&bands, 0, 0, params)
}
