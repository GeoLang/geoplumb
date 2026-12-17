use std::collections::BTreeMap;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use pmtiles::{Compression, HashMapCache, PmTilesReader, TileCoord, TileType};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, Visitor};
use serde_json::Value;

use super::file_stamp;
use super::mvt_tile::{
    DecodedFeature, MVT_ID, OgrGeometryType, TileLayer, TilePlacement, decode_tile, leading_integer,
};
use super::vector::{OgrFieldType, geometry_envelope, simplify_geometry, window_fragments};
use crate::caps::{CapsPattern, CapsSet, Constraint, Crs, ResRange, SetField, VectorPattern};
use crate::chunk::{Chunk, VectorChunk, VectorFeature};
use crate::element::Source;
use crate::error::{Error, Result};
use crate::tile::{TILE_PX, WEB_MERCATOR_EXTENT, XyzTile};
use crate::window::{Bbox, GridSpec, WindowReq};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorTileFormat {
    Mvt,
    Mbtiles,
    Pmtiles,
}

enum TileStore {
    Directory(BTreeMap<(u32, u32), PathBuf>),
    // a rusqlite connection is Send but not Sync
    Mbtiles(Mutex<Connection>),
    Pmtiles(PmTilesReader<File, HashMapCache>),
}

struct TileRange {
    columns: (u32, u32),
    rows: (u32, u32),
}

struct LayerSchema {
    name: String,
    fields: Vec<(String, OgrFieldType)>,
    // the type tilestats gives, else each tile's layer scans its own
    tile_geometry_type: OgrGeometryType,
    // None for a pmtiles layer, whose type gdal guesses from the tiles
    ogr_geometry_type: Option<OgrGeometryType>,
    fields_listed_empty: bool,
}

struct Tileset {
    path: PathBuf,
    format: VectorTileFormat,
    store: TileStore,
    zoom: u8,
    layers: Vec<LayerSchema>,
    // the layer extent gdal reports, None when it comes from the features
    extent: Option<Bbox>,
    coverage: Bbox,
}

fn tile_size(zoom: u8) -> f64 {
    2.0 * WEB_MERCATOR_EXTENT / f64::from(1u32 << zoom)
}

fn lon_lat_to_web_mercator(lon: f64, lat: f64) -> (f64, f64) {
    // gdal's MVT, MBTiles and PMTiles drivers project bounds on the sphere this way
    let radius = 6378137.0;
    let x = radius * lon / 180.0 * std::f64::consts::PI;
    let y = radius
        * (std::f64::consts::PI / 4.0 + 0.5 * lat / 180.0 * std::f64::consts::PI)
            .tan()
            .ln();
    (x, y)
}

fn lon_lat_bbox(bounds: [f64; 4]) -> Bbox {
    let (min_x, min_y) = lon_lat_to_web_mercator(bounds[0], bounds[1]);
    let (max_x, max_y) = lon_lat_to_web_mercator(bounds[2], bounds[3]);
    Bbox::new(min_x, min_y, max_x, max_y)
}

fn tile_range(zoom: u8, bbox: &Bbox) -> Option<TileRange> {
    let size = tile_size(zoom);
    let last = (1i64 << zoom) - 1;
    let eps = size * 1e-9;
    let index = |offset: f64| (offset / size).floor() as i64;
    let x0 = index(bbox.min_x + WEB_MERCATOR_EXTENT + eps).max(0);
    let x1 = index(bbox.max_x + WEB_MERCATOR_EXTENT - eps).min(last);
    let y0 = index(WEB_MERCATOR_EXTENT - bbox.max_y + eps).max(0);
    let y1 = index(WEB_MERCATOR_EXTENT - bbox.min_y - eps).min(last);
    (x0 <= x1 && y0 <= y1).then_some(TileRange {
        columns: (x0 as u32, x1 as u32),
        rows: (y0 as u32, y1 as u32),
    })
}

fn range_bbox(zoom: u8, range: &TileRange) -> Bbox {
    let first = XyzTile {
        z: zoom,
        x: range.columns.0,
        y: range.rows.0,
    }
    .bbox();
    let last = XyzTile {
        z: zoom,
        x: range.columns.1,
        y: range.rows.1,
    }
    .bbox();
    Bbox::new(first.min_x, last.min_y, last.max_x, first.max_y)
}

fn gunzip_if_gzip(data: Vec<u8>) -> std::result::Result<Vec<u8>, String> {
    // gdal's MVT driver reads a tile through /vsigzip/ when it starts with the gzip magic bytes
    if !data.starts_with(&[0x1f, 0x8b]) {
        return Ok(data);
    }
    let mut inflated = Vec::new();
    flate2::read::GzDecoder::new(data.as_slice())
        .read_to_end(&mut inflated)
        .map_err(|e| format!("gzip: {e}"))?;
    Ok(inflated)
}

fn json_bounds(value: &Value) -> Option<[f64; 4]> {
    let numbers: Vec<f64> = match value {
        // gdal reads text bounds with CPLAtof, which gives 0 for text that is not a number
        Value::String(text) => text
            .split(',')
            .map(|part| part.trim().parse().unwrap_or(0.0))
            .collect(),
        Value::Array(values) => values.iter().map(|v| v.as_f64().unwrap_or(0.0)).collect(),
        _ => return None,
    };
    numbers.try_into().ok()
}

#[derive(PartialEq)]
enum JsonNumber {
    Integer,
    Long,
    Double,
}

fn json_number(value: Option<&Value>) -> Option<JsonNumber> {
    let number = value?.as_number()?;
    Some(match number.as_i64() {
        Some(integer) if i32::try_from(integer).is_ok() => JsonNumber::Integer,
        Some(_) => JsonNumber::Long,
        None if number.is_u64() => JsonNumber::Long,
        None => JsonNumber::Double,
    })
}

fn number_field_type(name: &str, tilestats_attributes: &[Value]) -> OgrFieldType {
    // gdal's OGRMVTInitFields narrows a Number field to an integer one when tilestats saw only integers
    let Some(attribute) = tilestats_attributes.iter().find(|attribute| {
        attribute["attribute"].as_str() == Some(name)
            && attribute["type"].as_str() == Some("number")
    }) else {
        return OgrFieldType::Real;
    };
    let minimum = json_number(attribute.get("min"));
    let maximum = json_number(attribute.get("max"));
    let narrowed = match (minimum, maximum) {
        (Some(JsonNumber::Integer), Some(JsonNumber::Integer)) => OgrFieldType::Integer,
        (Some(JsonNumber::Integer | JsonNumber::Long), Some(JsonNumber::Long)) => {
            OgrFieldType::Integer64
        }
        _ => return OgrFieldType::Real,
    };
    let any_double = attribute["values"].as_array().is_some_and(|values| {
        values
            .iter()
            .any(|value| json_number(Some(value)) == Some(JsonNumber::Double))
    });
    match any_double {
        true => OgrFieldType::Real,
        false => narrowed,
    }
}

struct FieldList(Vec<(String, Value)>);

impl<'de> Deserialize<'de> for FieldList {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        struct DocumentOrder;
        impl<'de> Visitor<'de> for DocumentOrder {
            type Value = FieldList;

            fn expecting(&self, formatter: &mut std::fmt::Formatter) -> std::fmt::Result {
                formatter.write_str("an object of field names and types")
            }

            fn visit_map<A: MapAccess<'de>>(
                self,
                mut entries: A,
            ) -> std::result::Result<FieldList, A::Error> {
                let mut fields = Vec::new();
                while let Some(entry) = entries.next_entry()? {
                    fields.push(entry);
                }
                Ok(FieldList(fields))
            }
        }
        deserializer.deserialize_map(DocumentOrder)
    }
}

#[derive(Deserialize)]
struct VectorLayer {
    id: Option<Value>,
    fields: Option<FieldList>,
}

#[derive(Deserialize)]
struct TilesetMetadata {
    #[serde(default)]
    vector_layers: Vec<VectorLayer>,
    #[serde(default)]
    tilestats: Value,
}

fn metadata_layers(text: &str) -> std::result::Result<Vec<LayerSchema>, String> {
    // gdal's LoadMetadata reads the layers from the json text tippecanoe and gdal write into a "json" item
    let root: Value = serde_json::from_str(text).map_err(|e| format!("metadata: {e}"))?;
    let text = root.get("json").and_then(Value::as_str).unwrap_or(text);
    let metadata: TilesetMetadata =
        serde_json::from_str(text).map_err(|e| format!("metadata layers: {e}"))?;
    let tilestats = metadata.tilestats["layers"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    Ok(metadata
        .vector_layers
        .into_iter()
        .filter_map(|layer| {
            let name = layer.id?.as_str()?.to_string();
            let stats = tilestats
                .iter()
                .find(|stats| stats["layer"].as_str() == Some(name.as_str()));
            let tile_geometry_type = stats
                .and_then(|stats| stats["geometry"].as_str())
                .map_or(OgrGeometryType::Unknown, OgrGeometryType::tilestats);
            let attributes = stats
                .and_then(|stats| stats["attributes"].as_array())
                .map_or(&[][..], Vec::as_slice);
            let fields_listed_empty = layer.fields.as_ref().is_some_and(|f| f.0.is_empty());
            let mut fields = vec![(MVT_ID.to_string(), OgrFieldType::Integer64)];
            fields.extend(layer.fields.into_iter().flat_map(|f| f.0).filter_map(
                |(field, kind)| {
                    let kind = match kind.as_str()? {
                        "Number" => number_field_type(&field, attributes),
                        "Integer" => OgrFieldType::Integer,
                        "Boolean" => OgrFieldType::Boolean,
                        _ => OgrFieldType::String,
                    };
                    Some((field, kind))
                },
            ));
            Some(LayerSchema {
                name,
                fields,
                tile_geometry_type,
                ogr_geometry_type: Some(tile_geometry_type),
                fields_listed_empty,
            })
        })
        .collect())
}

impl TileStore {
    fn tile(&self, zoom: u8, x: u32, y: u32) -> std::result::Result<Option<Vec<u8>>, String> {
        let data = match self {
            TileStore::Directory(tiles) => match tiles.get(&(x, y)) {
                Some(path) => {
                    Some(std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?)
                }
                None => None,
            },
            TileStore::Mbtiles(connection) => {
                let row = (1u32 << zoom) - 1 - y;
                connection
                    .lock()
                    .unwrap()
                    .query_row(
                        "SELECT tile_data FROM tiles WHERE zoom_level = ?1 AND tile_column = ?2 AND tile_row = ?3",
                        (zoom, x, row),
                        |row| row.get(0),
                    )
                    .optional()
                    .map_err(|e| e.to_string())?
            }
            TileStore::Pmtiles(reader) => {
                let coord = TileCoord::new(zoom, x, y).map_err(|e| e.to_string())?;
                // gdal's PMTiles driver leaves tiles of unknown compression to the MVT driver's gzip sniffing
                let data = match reader.get_header().tile_compression {
                    Compression::Unknown => reader.get_tile(coord),
                    _ => reader.get_tile_decompressed(coord),
                };
                data.map_err(|e| e.to_string())?.map(|bytes| bytes.to_vec())
            }
        };
        data.map(gunzip_if_gzip).transpose()
    }

    fn for_each_tile(
        &self,
        zoom: u8,
        visit: &mut dyn FnMut(u32, u32, Vec<u8>) -> Result<()>,
        error: &dyn Fn(String) -> Error,
    ) -> Result<()> {
        let mut found = Vec::new();
        match self {
            TileStore::Directory(tiles) => found.extend(tiles.keys().copied()),
            TileStore::Mbtiles(connection) => {
                let connection = connection.lock().unwrap();
                let mut statement = connection
                    .prepare("SELECT tile_column, tile_row FROM tiles WHERE zoom_level = ?1")
                    .map_err(|e| error(e.to_string()))?;
                let rows = statement
                    .query_map([zoom], |row| {
                        Ok((row.get::<_, u32>(0)?, row.get::<_, u32>(1)?))
                    })
                    .map_err(|e| error(e.to_string()))?;
                for row in rows {
                    let (x, row) = row.map_err(|e| error(e.to_string()))?;
                    found.push((x, (1u32 << zoom) - 1 - row));
                }
            }
            TileStore::Pmtiles(reader) => {
                for entry in reader.entries() {
                    let entry = entry.map_err(|e| error(e.to_string()))?;
                    for id in entry.iter_coords() {
                        let coord = TileCoord::from(id);
                        if coord.z() == zoom {
                            found.push((coord.x(), coord.y()));
                        }
                    }
                }
            }
        }
        for (x, y) in found {
            let tile = self
                .tile(zoom, x, y)
                .map_err(|e| error(format!("tile {zoom}/{x}/{y}: {e}")))?;
            if let Some(data) = tile {
                visit(x, y, data)?;
            }
        }
        Ok(())
    }
}

fn integer_name(path: &Path, stem_only: bool) -> Option<u32> {
    let name = match stem_only {
        true => path.file_stem(),
        false => path.file_name(),
    };
    name?.to_str()?.parse().ok()
}

fn directory_tiles(zoom_directory: &Path) -> std::io::Result<BTreeMap<(u32, u32), PathBuf>> {
    let mut tiles = BTreeMap::new();
    for column in std::fs::read_dir(zoom_directory)? {
        let column = column?.path();
        let Some(x) = integer_name(&column, false).filter(|_| column.is_dir()) else {
            continue;
        };
        for tile in std::fs::read_dir(&column)? {
            let tile = tile?.path();
            if let Some(y) = integer_name(&tile, true) {
                tiles.insert((x, y), tile);
            }
        }
    }
    Ok(tiles)
}

// gdal's MVT driver reads TILE_COUNT_TO_ESTABLISH_FEATURE_DEFN tiles, 1000 by default, for the layers of a directory without metadata
const SCHEMA_SCAN_TILES: usize = 1000;

fn scanned_layers(
    tiles: &BTreeMap<(u32, u32), PathBuf>,
) -> std::result::Result<Vec<LayerSchema>, String> {
    let mut layers: Vec<LayerSchema> = Vec::new();
    for path in tiles.values().take(SCHEMA_SCAN_TILES) {
        let data = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let decoded =
            decode_tile(&gunzip_if_gzip(data)?).map_err(|e| format!("{}: {e}", path.display()))?;
        for tile_layer in decoded {
            let tile_type = tile_layer.scanned_geometry_type().collection();
            let tile_fields = tile_layer.scanned_fields();
            let schema = match layers
                .iter_mut()
                .find(|layer| layer.name == tile_layer.name)
            {
                Some(schema) => {
                    if schema.ogr_geometry_type != Some(tile_type) {
                        schema.ogr_geometry_type = Some(OgrGeometryType::Unknown);
                    }
                    schema
                }
                None => {
                    layers.push(LayerSchema {
                        name: tile_layer.name.clone(),
                        fields: vec![(MVT_ID.to_string(), OgrFieldType::Integer64)],
                        tile_geometry_type: OgrGeometryType::Unknown,
                        ogr_geometry_type: Some(tile_type),
                        fields_listed_empty: false,
                    });
                    layers.last_mut().expect("just pushed")
                }
            };
            for (field, kind) in tile_fields {
                match schema.fields.iter_mut().find(|(name, _)| *name == field) {
                    Some((_, seen)) => *seen = (*seen).max(kind),
                    None => schema.fields.push((field, kind)),
                }
            }
        }
    }
    Ok(layers)
}

impl Tileset {
    fn open(path: &Path, format: VectorTileFormat) -> Result<Tileset> {
        let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let (store, zoom, layers, extent) = match format {
            VectorTileFormat::Mvt => open_directory(path).map_err(named)?,
            VectorTileFormat::Mbtiles => open_mbtiles(path).map_err(named)?,
            VectorTileFormat::Pmtiles => open_pmtiles(path).map_err(named)?,
        };
        if layers.is_empty() {
            return Err(named("lists no vector layers".into()));
        }
        let full = TileRange {
            columns: (0, (1u32 << zoom) - 1),
            rows: (0, (1u32 << zoom) - 1),
        };
        let covered = match &store {
            TileStore::Directory(tiles) => {
                let (columns, rows): (Vec<u32>, Vec<u32>) = tiles.keys().copied().unzip();
                Some(TileRange {
                    columns: (
                        *columns.iter().min().expect("a directory holds tiles"),
                        *columns.iter().max().expect("a directory holds tiles"),
                    ),
                    rows: (
                        *rows.iter().min().expect("a directory holds tiles"),
                        *rows.iter().max().expect("a directory holds tiles"),
                    ),
                })
            }
            TileStore::Mbtiles(connection) => {
                let range: [Option<u32>; 4] = connection
                    .lock()
                    .unwrap()
                    .query_row(
                        "SELECT min(tile_column), max(tile_column), min(tile_row), max(tile_row) FROM tiles WHERE zoom_level = ?1",
                        [zoom],
                        |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]),
                    )
                    .map_err(|e| named(e.to_string()))?;
                match range {
                    [Some(x0), Some(x1), Some(row0), Some(row1)] => Some(TileRange {
                        columns: (x0, x1),
                        rows: ((1u32 << zoom) - 1 - row1, (1u32 << zoom) - 1 - row0),
                    }),
                    _ => None,
                }
            }
            TileStore::Pmtiles(_) => extent.as_ref().and_then(|bounds| tile_range(zoom, bounds)),
        };
        Ok(Tileset {
            path: path.to_path_buf(),
            format,
            store,
            zoom,
            layers,
            extent,
            coverage: range_bbox(zoom, covered.as_ref().unwrap_or(&full)),
        })
    }

    fn layer_names(&self) -> Vec<&str> {
        self.layers
            .iter()
            .map(|layer| layer.name.as_str())
            .collect()
    }

    fn feature_id(&self, x: u32, y: u32, index_in_tile: u64) -> u64 {
        let zoom = u32::from(self.zoom);
        let shifted = index_in_tile << (2 * zoom);
        match self.format {
            // gdal's MVT directory layer numbers features x-major, its MBTiles and PMTiles layers y-major
            VectorTileFormat::Mvt => shifted + ((u64::from(x) << zoom) | u64::from(y)),
            VectorTileFormat::Mbtiles | VectorTileFormat::Pmtiles => {
                shifted | (u64::from(y) << zoom) | u64::from(x)
            }
        }
    }

    fn tile_features(
        &self,
        schema: &LayerSchema,
        x: u32,
        y: u32,
        tile_layer: &TileLayer,
    ) -> Result<Vec<(u64, DecodedFeature)>> {
        if schema.fields_listed_empty && tile_layer.features.iter().any(|f| tile_layer.has_tags(f))
        {
            return Err(Error::Source(format!(
                "{}: the metadata lists no fields for layer {} while its tiles carry attributes, \
                 which gdal reads into one json field and geoplumb does not read",
                self.path.display(),
                schema.name
            )));
        }
        let layer_type = match schema.tile_geometry_type {
            OgrGeometryType::Unknown => tile_layer.scanned_geometry_type(),
            known => known,
        };
        let bbox = XyzTile { z: self.zoom, x, y }.bbox();
        let placement = TilePlacement {
            top_x: bbox.min_x,
            top_y: bbox.max_y,
            tile_size: tile_size(self.zoom),
        };
        let mut features = Vec::new();
        for feature in &tile_layer.features {
            if let Some(decoded) =
                tile_layer.feature(feature, layer_type, &schema.fields, &placement)
            {
                features.push((self.feature_id(x, y, features.len() as u64), decoded));
            }
        }
        Ok(features)
    }

    fn decoded_layer(&self, name: &str, x: u32, y: u32, data: &[u8]) -> Result<Option<TileLayer>> {
        let layers = decode_tile(data).map_err(|e| {
            Error::Source(format!(
                "{} tile {}/{x}/{y}: {e}",
                self.path.display(),
                self.zoom
            ))
        })?;
        Ok(layers.into_iter().find(|layer| layer.name == name))
    }
}

type OpenedStore = (TileStore, u8, Vec<LayerSchema>, Option<Bbox>);

fn open_directory(path: &Path) -> std::result::Result<OpenedStore, String> {
    let zoom = integer_name(path, false)
        .filter(|zoom| *zoom <= 30)
        .ok_or("an mvt source names a zoom level directory, whose name is a number from 0 to 30")?;
    let tileset = path
        .parent()
        .ok_or("the zoom level directory has no parent")?;
    let tileserver_json = tileset.with_extension("json");
    let metadata_path = [tileset.join("metadata.json"), tileserver_json]
        .into_iter()
        .find(|candidate| candidate.is_file());
    let tiles = directory_tiles(path).map_err(|e| e.to_string())?;
    if tiles.is_empty() {
        return Err("holds no tiles named <x>/<y>.<extension>".into());
    }
    let (layers, extent) = match &metadata_path {
        Some(metadata_path) => {
            let text = std::fs::read_to_string(metadata_path)
                .map_err(|e| format!("{}: {e}", metadata_path.display()))?;
            let root: Value = serde_json::from_str(&text)
                .map_err(|e| format!("{}: {e}", metadata_path.display()))?;
            if root.get("crs").is_some() {
                return Err(format!(
                    "{} names a tiling scheme other than web mercator, which geoplumb does not read",
                    metadata_path.display()
                ));
            }
            let extent = root.get("bounds").and_then(json_bounds).map(lon_lat_bbox);
            (metadata_layers(&text)?, extent)
        }
        None => (scanned_layers(&tiles)?, None),
    };
    Ok((TileStore::Directory(tiles), zoom as u8, layers, extent))
}

fn open_mbtiles(path: &Path) -> std::result::Result<OpenedStore, String> {
    let connection = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| e.to_string())?;
    let metadata: BTreeMap<String, String> = connection
        .prepare("SELECT name, value FROM metadata")
        .and_then(|mut statement| {
            statement
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect()
        })
        .map_err(|e| e.to_string())?;
    let format = metadata.get("format").map(String::as_str);
    if format != Some("pbf") {
        return Err(format!(
            "holds tiles of format {}, the mbtiles source reads vector tiles, format pbf",
            format.unwrap_or("none")
        ));
    }
    // gdal's MBTiles driver reads the zoom from minzoom and maxzoom with atoi, else from the tiles
    let zoom = match (metadata.get("minzoom"), metadata.get("maxzoom")) {
        (Some(_), Some(maxzoom)) => leading_integer(maxzoom),
        _ => connection
            .query_row("SELECT max(zoom_level) FROM tiles", [], |row| {
                row.get::<_, Option<i64>>(0)
            })
            .map_err(|e| e.to_string())?
            .ok_or("holds no tiles")?,
    };
    if !(0..=22).contains(&zoom) {
        return Err(format!(
            "zoom level {zoom} is outside the 0 to 22 gdal's MBTiles driver reads"
        ));
    }
    let zoom = zoom as u8;
    let layers = match metadata.get("json") {
        Some(text) => metadata_layers(text)?,
        None => Vec::new(),
    };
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
    let extent = match bounds {
        Some(bounds) => {
            let bbox = lon_lat_bbox(bounds);
            Some(Bbox::new(
                bbox.min_x,
                bbox.min_y.max(-WEB_MERCATOR_EXTENT),
                bbox.max_x,
                bbox.max_y.min(WEB_MERCATOR_EXTENT),
            ))
        }
        None => {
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
            match range {
                [Some(x0), Some(x1), Some(row0), Some(row1)] => Some(Bbox::new(
                    world(x0),
                    world(row0),
                    world(x1 + 1.0),
                    world(row1 + 1.0),
                )),
                _ => None,
            }
        }
    };
    Ok((
        TileStore::Mbtiles(Mutex::new(connection)),
        zoom,
        layers,
        extent,
    ))
}

fn open_pmtiles(path: &Path) -> std::result::Result<OpenedStore, String> {
    let file = File::open(path).map_err(|e| e.to_string())?;
    let reader = PmTilesReader::try_from_source_and_cache(file, HashMapCache::default())
        .map_err(|e| e.to_string())?;
    let header = reader.get_header();
    if header.tile_type != TileType::Mvt {
        return Err(format!(
            "holds {:?} tiles, the pmtiles source reads vector tiles",
            header.tile_type
        ));
    }
    let zoom = header.max_zoom.min(30);
    let extent = lon_lat_bbox([
        header.min_longitude,
        header.min_latitude,
        header.max_longitude,
        header.max_latitude,
    ]);
    let layers = metadata_layers(&reader.get_metadata().map_err(|e| e.to_string())?)?
        .into_iter()
        .map(|layer| LayerSchema {
            ogr_geometry_type: match layer.tile_geometry_type {
                OgrGeometryType::Unknown => None,
                known => Some(known),
            },
            ..layer
        })
        .collect();
    Ok((TileStore::Pmtiles(reader), zoom, layers, Some(extent)))
}

pub struct VectorTileSrc {
    tileset: Arc<Tileset>,
    layer: usize,
}

impl VectorTileSrc {
    pub fn open(path: &Path, format: VectorTileFormat, layer: Option<&str>) -> Result<Self> {
        let tileset = Tileset::open(path, format)?;
        let layer = match layer {
            Some(name) => tileset
                .layers
                .iter()
                .position(|candidate| candidate.name == name)
                .ok_or_else(|| {
                    Error::Source(format!(
                        "{}: has no layer {name}, the layers are {}",
                        path.display(),
                        tileset.layer_names().join(", ")
                    ))
                })?,
            None if tileset.layers.len() == 1 => 0,
            None => {
                return Err(Error::Source(format!(
                    "{}: the tileset holds the layers {}, name one with layer",
                    path.display(),
                    tileset.layer_names().join(", ")
                )));
            }
        };
        Ok(VectorTileSrc {
            tileset: Arc::new(tileset),
            layer,
        })
    }

    fn base_resolution(&self) -> f64 {
        tile_size(self.tileset.zoom) / TILE_PX as f64
    }
}

fn read_window(
    tileset: &Tileset,
    layer: usize,
    req: &WindowReq,
    base_resolution: f64,
) -> Result<VectorChunk> {
    let schema = &tileset.layers[layer];
    let mut whole = Vec::new();
    let mut straddling = Vec::new();
    if let Some(range) = tile_range(tileset.zoom, &req.bbox) {
        for x in range.columns.0..=range.columns.1 {
            for y in range.rows.0..=range.rows.1 {
                let data = tileset.store.tile(tileset.zoom, x, y).map_err(|e| {
                    Error::Source(format!(
                        "{} tile {}/{x}/{y}: {e}",
                        tileset.path.display(),
                        tileset.zoom
                    ))
                })?;
                let Some(data) = data else { continue };
                let Some(tile_layer) = tileset.decoded_layer(&schema.name, x, y, &data)? else {
                    continue;
                };
                let bbox = XyzTile {
                    z: tileset.zoom,
                    x,
                    y,
                }
                .bbox();
                let slack = tile_size(tileset.zoom) * 1e-9;
                // window_fragments drops points and lines on the window's right and bottom edges, which this tile holds
                let inside = bbox.min_x >= req.bbox.min_x - slack
                    && bbox.max_x <= req.bbox.max_x + slack
                    && bbox.min_y >= req.bbox.min_y - slack
                    && bbox.max_y <= req.bbox.max_y + slack;
                for (id, feature) in tileset.tile_features(schema, x, y, &tile_layer)? {
                    let Some(geometry) = feature.geometry else {
                        continue;
                    };
                    let feature = VectorFeature {
                        id,
                        geometry,
                        properties: feature.properties,
                    };
                    match inside {
                        true => whole.push(feature),
                        false => straddling.push(feature),
                    }
                }
            }
        }
    }
    let coarse = req.resolution > base_resolution;
    let mut fragments: Vec<VectorFeature> = whole
        .into_iter()
        .filter_map(|feature| match coarse {
            false => Some(feature),
            true => Some(VectorFeature {
                geometry: simplify_geometry(&feature.geometry, req.resolution)?,
                ..feature
            }),
        })
        .collect();
    fragments.extend(window_fragments(straddling, req, base_resolution));
    fragments.sort_by_key(|fragment| fragment.id);
    Ok(VectorChunk::new(
        fragments,
        req.bbox,
        req.resolution,
        Crs::web_mercator(),
    ))
}

impl Source for VectorTileSrc {
    fn identity(&self) -> String {
        let tileset = &self.tileset;
        format!(
            "VectorTileSrc format={:?} path={:?} layer={:?} zoom={} {}",
            tileset.format,
            tileset.path,
            tileset.layers[self.layer].name,
            tileset.zoom,
            file_stamp(&tileset.path)
        )
    }

    fn identity_names_data_version(&self) -> bool {
        // writing a tile leaves the modification time of the tileset's directory alone
        !matches!(self.tileset.format, VectorTileFormat::Mvt)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Vector(VectorPattern {
            crs: SetField::one(Crs::web_mercator()),
            resolution: ResRange::at_least(self.base_resolution()),
            chunk_px: SetField::Any,
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: -WEB_MERCATOR_EXTENT,
            origin_y: WEB_MERCATOR_EXTENT,
            base_resolution: self.base_resolution(),
            chunk_px: TILE_PX as u32,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.tileset.coverage)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let tileset = self.tileset.clone();
        let (layer, req, base_resolution) = (self.layer, *req, self.base_resolution());
        Box::pin(async move {
            crate::engine::offload(move || {
                read_window(&tileset, layer, &req, base_resolution).map(Chunk::Vector)
            })
            .await
        })
    }
}

pub struct VectorTileLayer {
    pub name: String,
    pub ogr_geometry_type: &'static str,
    pub features: u64,
    pub extent: Option<Bbox>,
    pub ogr_field_types: Vec<(String, &'static str)>,
}

struct LayerTally {
    features: u64,
    first_tile_type: Option<OgrGeometryType>,
    tile_types_differ: bool,
    envelope: Option<Bbox>,
}

pub fn vector_tile_layers(path: &Path, format: VectorTileFormat) -> Result<Vec<VectorTileLayer>> {
    let tileset = Tileset::open(path, format)?;
    let mut tallies: Vec<LayerTally> = tileset
        .layers
        .iter()
        .map(|_| LayerTally {
            features: 0,
            first_tile_type: None,
            tile_types_differ: false,
            envelope: None,
        })
        .collect();
    let error = |message: String| Error::Source(format!("{}: {message}", path.display()));
    tileset.store.for_each_tile(
        tileset.zoom,
        &mut |x, y, data| {
            let decoded = decode_tile(&data)
                .map_err(|e| error(format!("tile {}/{x}/{y}: {e}", tileset.zoom)))?;
            for (schema, tally) in tileset.layers.iter().zip(&mut tallies) {
                let Some(tile_layer) = decoded.iter().find(|layer| layer.name == schema.name)
                else {
                    continue;
                };
                // gdal's ogrinfo counts every feature a tile lists, also the ones clipping drops
                tally.features += tile_layer.features.len() as u64;
                let tile_type = tile_layer.scanned_geometry_type();
                // gdal's PMTiles GuessGeometryType skips tiles of unknown type until one is known
                match tally.first_tile_type {
                    None if tile_type != OgrGeometryType::Unknown => {
                        tally.first_tile_type = Some(tile_type)
                    }
                    Some(first) if first != tile_type => tally.tile_types_differ = true,
                    _ => {}
                }
                if tileset.extent.is_some() {
                    continue;
                }
                for (_, feature) in tileset.tile_features(schema, x, y, tile_layer)? {
                    let Some(geometry) = &feature.geometry else {
                        continue;
                    };
                    let envelope = geometry_envelope(geometry);
                    let bbox = Bbox::new(
                        envelope.min_x,
                        envelope.min_y,
                        envelope.max_x,
                        envelope.max_y,
                    );
                    tally.envelope = Some(match tally.envelope {
                        Some(seen) => seen.union(&bbox),
                        None => bbox,
                    });
                }
            }
            Ok(())
        },
        &error,
    )?;
    Ok(tileset
        .layers
        .iter()
        .zip(tallies)
        .map(|(schema, tally)| {
            let geometry_type = schema
                .ogr_geometry_type
                .unwrap_or(match tally.tile_types_differ {
                    true => OgrGeometryType::Unknown,
                    false => tally.first_tile_type.unwrap_or(OgrGeometryType::Unknown),
                });
            VectorTileLayer {
                name: schema.name.clone(),
                ogr_geometry_type: geometry_type.ogr_name(),
                features: tally.features,
                extent: tileset.extent.or(tally.envelope),
                ogr_field_types: schema
                    .fields
                    .iter()
                    .map(|(name, kind)| (name.clone(), kind.ogr_name()))
                    .collect(),
            }
        })
        .collect())
}
