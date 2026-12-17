use std::io::{Seek, Write};
use std::path::Path;

use flate2::write::GzEncoder;
use pmtiles::{PmTilesWriter, TileCoord, TileId, TileType};
use rusqlite::{Connection, params};
use serde_json::{Map, Value, json};

use crate::error::{Error, Result};
use crate::tile::XyzTile;
use crate::window::Bbox;

pub enum TilesetContent {
    Png,
    Mvt {
        vector_layers: Value,
        tilestats: Value,
    },
}

pub struct TilesetDescription {
    pub name: String,
    pub lonlat: Bbox,
    pub min_zoom: u8,
    pub max_zoom: u8,
    pub content: TilesetContent,
}

impl TilesetDescription {
    fn bounds(&self) -> Bbox {
        // web mercator's square ends at latitude 85.05112878, and pmtiles bounds are rounded to 7 decimals
        const LARGEST_LATITUDE: f64 = 85.0511287;
        Bbox::new(
            self.lonlat.min_x.max(-180.0),
            self.lonlat.min_y.max(-LARGEST_LATITUDE),
            self.lonlat.max_x.min(180.0),
            self.lonlat.max_y.min(LARGEST_LATITUDE),
        )
    }

    fn center(&self) -> (f64, f64) {
        let bounds = self.bounds();
        (
            (bounds.min_x + bounds.max_x) / 2.0,
            (bounds.min_y + bounds.max_y) / 2.0,
        )
    }

    fn format(&self) -> &'static str {
        match self.content {
            TilesetContent::Png => "png",
            TilesetContent::Mvt { .. } => "pbf",
        }
    }

    fn layer_metadata(&self) -> Map<String, Value> {
        match &self.content {
            TilesetContent::Png => Map::new(),
            TilesetContent::Mvt {
                vector_layers,
                tilestats,
            } => Map::from_iter([
                ("vector_layers".to_string(), vector_layers.clone()),
                ("tilestats".to_string(), tilestats.clone()),
            ]),
        }
    }
}

pub fn write_mbtiles(
    path: &Path,
    description: &TilesetDescription,
    tiles: &[XyzTile],
    read_tile: impl Fn(XyzTile) -> Result<Vec<u8>>,
) -> Result<()> {
    let failed = |e: rusqlite::Error| Error::Write(format!("mbtiles: {e}"));
    let bounds = description.bounds();
    let (longitude, latitude) = description.center();
    let mut metadata = vec![
        ("name", description.name.clone()),
        ("format", description.format().to_string()),
        (
            "bounds",
            format!(
                "{},{},{},{}",
                bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y
            ),
        ),
        (
            "center",
            format!("{longitude},{latitude},{}", description.min_zoom),
        ),
        ("minzoom", description.min_zoom.to_string()),
        ("maxzoom", description.max_zoom.to_string()),
        ("type", "overlay".to_string()),
    ];
    let layer_metadata = description.layer_metadata();
    if !layer_metadata.is_empty() {
        metadata.push(("json", Value::Object(layer_metadata).to_string()));
    }
    let mut connection = Connection::open(path).map_err(failed)?;
    // mbtiles 1.3 sets this application id, MPBX in ascii
    connection
        .execute_batch(
            "PRAGMA application_id = 0x4d504258;
             CREATE TABLE metadata (name text, value text);
             CREATE UNIQUE INDEX name ON metadata (name);
             CREATE TABLE tiles (zoom_level integer, tile_column integer, tile_row integer, tile_data blob);
             CREATE UNIQUE INDEX tile_index ON tiles (zoom_level, tile_column, tile_row);",
        )
        .map_err(failed)?;
    let transaction = connection.transaction().map_err(failed)?;
    {
        let mut insert_metadata = transaction
            .prepare("INSERT INTO metadata VALUES (?1, ?2)")
            .map_err(failed)?;
        for (name, value) in metadata {
            insert_metadata
                .execute(params![name, value])
                .map_err(failed)?;
        }
        let mut insert_tile = transaction
            .prepare("INSERT INTO tiles VALUES (?1, ?2, ?3, ?4)")
            .map_err(failed)?;
        for &tile in tiles {
            let bytes = read_tile(tile)?;
            let stored = match description.content {
                TilesetContent::Png => bytes,
                TilesetContent::Mvt { .. } => gzipped(&bytes)?,
            };
            // mbtiles counts rows from the south
            let row = (1u32 << tile.z) - 1 - tile.y;
            insert_tile
                .execute(params![tile.z, tile.x, row, stored])
                .map_err(failed)?;
        }
    }
    transaction.commit().map_err(failed)
}

fn gzipped(bytes: &[u8]) -> Result<Vec<u8>> {
    let mut encoder = GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder
        .write_all(bytes)
        .and_then(|()| encoder.finish())
        .map_err(|e| Error::Write(format!("gzip: {e}")))
}

pub fn write_pmtiles<W: Write + Seek>(
    writer: W,
    description: &TilesetDescription,
    tiles: &[XyzTile],
    read_tile: impl Fn(XyzTile) -> Result<Vec<u8>>,
) -> Result<()> {
    let failed = |e: pmtiles::PmtError| Error::Write(format!("pmtiles: {e}"));
    let bounds = description.bounds();
    let (longitude, latitude) = description.center();
    let mut metadata = Map::from_iter([
        ("name".to_string(), json!(description.name)),
        ("format".to_string(), json!(description.format())),
        ("type".to_string(), json!("overlay")),
    ]);
    metadata.extend(description.layer_metadata());
    let tile_type = match description.content {
        TilesetContent::Png => TileType::Png,
        TilesetContent::Mvt { .. } => TileType::Mvt,
    };
    let mut archive = PmTilesWriter::new(tile_type)
        .min_zoom(description.min_zoom)
        .max_zoom(description.max_zoom)
        .bounds(bounds.min_x, bounds.min_y, bounds.max_x, bounds.max_y)
        .center(longitude, latitude)
        .center_zoom(description.min_zoom)
        .metadata(Value::Object(metadata).to_string())
        .create(writer)
        .map_err(failed)?;
    let mut coordinates = tiles
        .iter()
        .map(|&tile| Ok((TileCoord::new(tile.z, tile.x, tile.y)?, tile)))
        .collect::<core::result::Result<Vec<_>, pmtiles::PmtError>>()
        .map_err(failed)?;
    // clustered pmtiles archives have their tiles in the order of their ids
    coordinates.sort_by_key(|(coordinate, _)| TileId::from(*coordinate));
    for (coordinate, tile) in coordinates {
        archive
            .add_tile(coordinate, &read_tile(tile)?)
            .map_err(failed)?;
    }
    archive.finalize().map_err(failed)
}
