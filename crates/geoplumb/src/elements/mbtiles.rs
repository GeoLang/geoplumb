use std::collections::BTreeMap;
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, OptionalExtension, Row};
use serde_json::Value;

use super::file_stamp;
use super::mvt_tile::leading_integer;
use super::tile_service::{
    TileMatrix, TileOrigin, TileServiceSrc, image_size, web_mercator_matrix,
};
use super::vector_tile::{json_bounds, lon_lat_bbox};
use crate::caps::Crs;
use crate::error::{Error, Result};
use crate::tile::WEB_MERCATOR_EXTENT;
use crate::window::Bbox;

type Metadata = BTreeMap<String, String>;

pub(super) fn open_mbtiles_connection(path: &Path) -> std::result::Result<Connection, String> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())
}

pub(super) fn mbtiles_zooms(
    connection: &Connection,
    metadata: &Metadata,
) -> std::result::Result<RangeInclusive<u8>, String> {
    // gdal's MBTiles driver reads the zooms from minzoom and maxzoom with atoi, else from the tiles
    let (first, last) = match (metadata.get("minzoom"), metadata.get("maxzoom")) {
        (Some(minzoom), Some(maxzoom)) => (leading_integer(minzoom), leading_integer(maxzoom)),
        _ => {
            let stored: [Option<i64>; 2] = connection
                .query_row(
                    "SELECT min(zoom_level), max(zoom_level) FROM tiles",
                    [],
                    |row| Ok([row.get(0)?, row.get(1)?]),
                )
                .map_err(|e| e.to_string())?;
            let [Some(first), Some(last)] = stored else {
                return Err("holds no tiles".to_string());
            };
            (first, last)
        }
    };
    if !(0..=22).contains(&last) {
        return Err(format!(
            "zoom level {last} is outside the 0 to 22 gdal's MBTiles driver reads"
        ));
    }
    if !(0..=last).contains(&first) {
        return Err(format!(
            "the first zoom level is {first} and the last {last}"
        ));
    }
    Ok(first as u8..=last as u8)
}

pub(super) fn mbtiles_extent(
    connection: &Connection,
    metadata: &Metadata,
    zoom: u8,
) -> std::result::Result<Option<Bbox>, String> {
    let bounds = metadata
        .get("bounds")
        .and_then(|text| json_bounds(&Value::String(text.clone())))
        .filter(|[west, south, east, north]| {
            // gdal's MBTiles driver ignores bounds outside these limits
            west.abs() <= 180.0
                && south.abs() < 89.99
                && east.abs() <= 180.0
                && north.abs() < 89.99
                && west <= east
                && south <= north
        });
    if let Some(bounds) = bounds {
        let bbox = lon_lat_bbox(bounds);
        return Ok(Some(Bbox::new(
            bbox.min_x,
            bbox.min_y.max(-WEB_MERCATOR_EXTENT),
            bbox.max_x,
            bbox.max_y.min(WEB_MERCATOR_EXTENT),
        )));
    }
    let range: [Option<f64>; 4] = connection
        .query_row(
            "SELECT min(tile_column), max(tile_column), min(tile_row), max(tile_row) FROM tiles WHERE zoom_level = ?1",
            [zoom],
            |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]),
        )
        .map_err(|e| e.to_string())?;
    let world = |tile: f64| {
        -WEB_MERCATOR_EXTENT + 2.0 * WEB_MERCATOR_EXTENT * (tile / f64::from(1u32 << zoom))
    };
    Ok(match range {
        [Some(x0), Some(x1), Some(row0), Some(row1)] => Some(Bbox::new(
            world(x0),
            world(row0),
            world(x1 + 1.0),
            world(row1 + 1.0),
        )),
        _ => None,
    })
}

const MOST_TILE_BYTES: i64 = 64 << 20;
const TILE_PX_READ: RangeInclusive<usize> = 64..=4096;

// sqlite's length() reads a blob's size from its record header, so an oversized blob is never loaded
const TILE_DATA: &str =
    "CASE WHEN length(tile_data) > ?1 THEN length(tile_data) ELSE tile_data END";

fn tile_bytes(row: &Row) -> rusqlite::Result<std::result::Result<Option<Vec<u8>>, String>> {
    Ok(match row.get_ref(0)? {
        ValueRef::Null => Ok(None),
        ValueRef::Blob(bytes) => Ok(Some(bytes.to_vec())),
        ValueRef::Integer(length) => Err(format!(
            "the tile is {length} bytes, and {MOST_TILE_BYTES} is the most read"
        )),
        other => Err(format!("tile_data is {}, not a blob", other.data_type())),
    })
}

pub(crate) struct MbtilesTiles {
    pub(crate) path: PathBuf,
    pub(crate) file_version: String,
    // a rusqlite connection is Send but not Sync
    connection: Mutex<Connection>,
}

impl MbtilesTiles {
    pub(crate) fn tile(
        &self,
        matrix: &TileMatrix,
        column: i64,
        row: i64,
    ) -> std::result::Result<Option<Vec<u8>>, String> {
        let row_from_south = matrix.tile_rows.end - 1 - row;
        self.connection
            .lock()
            .unwrap()
            .prepare_cached(&format!(
                "SELECT {TILE_DATA} FROM tiles WHERE zoom_level = ?2 AND tile_column = ?3 AND tile_row = ?4"
            ))
            .and_then(|mut statement| {
                let zoom = matrix.tile_rows.end.ilog2();
                let key = (MOST_TILE_BYTES, zoom, column, row_from_south);
                statement.query_row(key, tile_bytes).optional()
            })
            .map_err(|e| e.to_string())?
            .unwrap_or(Ok(None))
    }
}

fn raster_metadata(connection: &Connection) -> rusqlite::Result<Metadata> {
    connection
        .prepare(
            "SELECT name, CAST(value AS TEXT) FROM metadata
             WHERE name IN ('format', 'minzoom', 'maxzoom', 'bounds') AND length(value) < 1000",
        )?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect()
}

pub struct MbtilesImages {
    tiles: MbtilesTiles,
    finest_first: Vec<TileMatrix>,
    bounds: Bbox,
}

fn open_images(path: &Path) -> std::result::Result<MbtilesImages, String> {
    let file_version = format!("{path:?} {}", file_stamp(path));
    let connection = open_mbtiles_connection(path)?;
    let metadata = raster_metadata(&connection).map_err(|e| e.to_string())?;
    if metadata.get("format").map(String::as_str) == Some("pbf") {
        return Err("holds vector tiles, which the mbtiles source reads".to_string());
    }
    let zooms = mbtiles_zooms(&connection, &metadata)?;
    let finest_zoom = *zooms.end();
    let any_tile = connection
        .query_row(
            &format!(
                "SELECT {TILE_DATA} FROM tiles WHERE zoom_level = ?2 AND length(tile_data) > 0 LIMIT 1"
            ),
            (MOST_TILE_BYTES, finest_zoom),
            tile_bytes,
        )
        .optional()
        .map_err(|e| e.to_string())?
        .unwrap_or(Ok(None))?
        .ok_or_else(|| format!("holds no tile at zoom {finest_zoom}"))?;
    let (tile_px, tile_rows) = image_size(&any_tile).map_err(|e| e.to_string())?;
    if tile_px != tile_rows || !TILE_PX_READ.contains(&tile_px) {
        return Err(format!(
            "tiles are {tile_px} x {tile_rows} pixels, and square ones of {} to {} are read",
            TILE_PX_READ.start(),
            TILE_PX_READ.end()
        ));
    }
    let bounds = mbtiles_extent(&connection, &metadata, finest_zoom)?
        .ok_or_else(|| format!("holds no tile at zoom {finest_zoom}"))?;
    let finest_first: Vec<TileMatrix> = zooms
        .rev()
        .map(|zoom| web_mercator_matrix(zoom, tile_px))
        .collect();
    let images = MbtilesImages {
        tiles: MbtilesTiles {
            path: path.to_path_buf(),
            file_version,
            connection: Mutex::new(connection),
        },
        finest_first,
        bounds,
    };
    let (width, height) = images.size(&images.finest_first[0]);
    let readable = 1.0..=f64::from(i32::MAX);
    match readable.contains(&width) && readable.contains(&height) {
        true => Ok(images),
        false => Err(format!("the bounds are {width} x {height} pixels")),
    }
}

impl MbtilesImages {
    pub fn open(path: &Path) -> Result<MbtilesImages> {
        open_images(path).map_err(|message| Error::Source(format!("{}: {message}", path.display())))
    }

    fn size(&self, matrix: &TileMatrix) -> (f64, f64) {
        // gdal's MBTiles driver rounds the bounds to whole pixels from their north-west corner
        let pixels = |length: f64| (length / matrix.pixel_size).round();
        (pixels(self.bounds.width()), pixels(self.bounds.height()))
    }

    pub fn finest_first_sizes(&self) -> Vec<(f64, f64)> {
        self.finest_first
            .iter()
            .map(|matrix| self.size(matrix))
            .collect()
    }

    pub fn tile_px(&self) -> i64 {
        self.finest_first[0].tile_width
    }

    pub fn geotransform(&self) -> [f64; 6] {
        let pixel_size = self.finest_first[0].pixel_size;
        [
            self.bounds.min_x,
            pixel_size,
            0.0,
            self.bounds.max_y,
            0.0,
            -pixel_size,
        ]
    }
}

pub fn mbtiles_format(path: &Path) -> Result<Option<String>> {
    open_mbtiles_connection(path)
        .and_then(|connection| raster_metadata(&connection).map_err(|e| e.to_string()))
        .map(|mut metadata| metadata.remove("format"))
        .map_err(|message| Error::Source(format!("{}: {message}", path.display())))
}

impl TileServiceSrc {
    pub fn mbtiles(path: &Path, bands: u16) -> Result<Self> {
        let images = MbtilesImages::open(path)?;
        let (width, height) = images.size(&images.finest_first[0]);
        let pixel_size = images.finest_first[0].pixel_size;
        let (left, top) = (images.bounds.min_x, images.bounds.max_y);
        let extent = Bbox::new(
            left,
            top - height * pixel_size,
            left + width * pixel_size,
            top,
        );
        TileServiceSrc::new(
            TileOrigin::Mbtiles(images.tiles),
            images.finest_first,
            extent,
            Crs::web_mercator(),
            bands,
        )
    }
}
