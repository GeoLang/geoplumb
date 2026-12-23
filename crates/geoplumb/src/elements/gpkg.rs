use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::iso19111::{self, WktDialect, WktLayout};
use projicio_core::registry::CrsCode;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry, FeatureId};

use super::file_stamp;
use super::filegdb::{CoordinateResolution, Geometry, Shape, ogc_camel_name};
use super::ogr_text::printf_g;
use super::vector::{geometry_envelope, window_fragments};
use crate::caps::{
    CapsPattern, CapsSet, Constraint, Crs, ResRange, SetField, VectorPattern, epsg_identifier,
};
use crate::chunk::{Chunk, VectorChunk, VectorFeature};
use crate::element::Source;
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

pub struct GpkgSrc {
    table: Arc<FeatureTable>,
    extent: Bbox,
    origin_x: f64,
    origin_y: f64,
    base_resolution: f64,
    crs: Crs,
}

struct FeatureTable {
    path: PathBuf,
    name: String,
    window_query: String,
    property_columns: Vec<String>,
    // a rusqlite connection is Send but not Sync
    connections: Mutex<Vec<Connection>>,
    rows_read: AtomicU64,
}

const MAX_POOLED_CONNECTIONS: usize = 4;

impl GpkgSrc {
    pub fn open(path: impl AsRef<Path>, table: Option<&str>, crs: Option<Crs>) -> Result<Self> {
        let path = path.as_ref();
        let sql_error = |e: rusqlite::Error| Error::Source(format!("{}: {e}", path.display()));
        let source_error =
            |message: String| Error::Source(format!("{}: {message}", path.display()));
        let connection = connect(path)?;

        let table = match table {
            Some(name) => {
                let registered: bool = connection
                    .query_row(
                        "SELECT EXISTS(SELECT 1 FROM gpkg_contents \
                         WHERE data_type = 'features' AND table_name = ?1)",
                        [name],
                        |row| row.get(0),
                    )
                    .map_err(sql_error)?;
                if !registered {
                    return Err(source_error(format!(
                        "table {name} is not a feature table in gpkg_contents"
                    )));
                }
                name.to_string()
            }
            None => connection
                .query_row(
                    "SELECT table_name FROM gpkg_contents WHERE data_type = 'features' \
                     ORDER BY table_name LIMIT 1",
                    [],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql_error)?
                .ok_or_else(|| source_error("no feature table in gpkg_contents".into()))?,
        };

        let (geometry_column, srs_id): (String, i64) = connection
            .query_row(
                "SELECT column_name, srs_id FROM gpkg_geometry_columns WHERE table_name = ?1",
                [&table],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
            .map_err(sql_error)?
            .ok_or_else(|| {
                source_error(format!("table {table} has no row in gpkg_geometry_columns"))
            })?;

        let columns = table_columns(&connection, &table).map_err(sql_error)?;
        let key_columns: Vec<&String> = columns
            .iter()
            .filter(|column| column.in_primary_key)
            .map(|column| &column.name)
            .collect();
        let [primary_key] = key_columns[..] else {
            return Err(source_error(format!(
                "table {table} needs one primary key column, it has {}",
                key_columns.len()
            )));
        };
        let property_columns: Vec<String> = columns
            .iter()
            .map(|column| &column.name)
            .filter(|name| *name != primary_key && **name != geometry_column)
            .cloned()
            .collect();

        let rtree = format!("rtree_{table}_{geometry_column}");
        let has_rtree: bool = connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                [&rtree],
                |row| row.get(0),
            )
            .map_err(sql_error)?;
        if !has_rtree {
            return Err(source_error(format!(
                "table {table} has no rtree index {rtree}, read it through VecSrc"
            )));
        }

        let extent: [Option<f64>; 4] = connection
            .query_row(
                "SELECT min_x, min_y, max_x, max_y FROM gpkg_contents WHERE table_name = ?1",
                [&table],
                |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]),
            )
            .map_err(sql_error)?;
        let [Some(min_x), Some(min_y), Some(max_x), Some(max_y)] = extent else {
            return Err(source_error(format!(
                "table {table} has no extent in gpkg_contents"
            )));
        };
        // the geopackage spec makes the gpkg_contents extent informative, and editors add features without updating it
        let indexed: [Option<f64>; 4] = connection
            .query_row(
                &format!(
                    "SELECT min(minx), min(miny), max(maxx), max(maxy) FROM {}",
                    quote_identifier(&rtree).map_err(source_error)?
                ),
                [],
                |row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]),
            )
            .map_err(sql_error)?;
        let min_x = min_x.min(rtree_side(indexed[0], min_x));
        let min_y = min_y.min(rtree_side(indexed[1], min_y));
        let max_x = max_x.max(rtree_side(indexed[2], max_x));
        let max_y = max_y.max(rtree_side(indexed[3], max_y));
        let longer_side = (max_x - min_x).max(max_y - min_y);
        if longer_side <= 0.0 {
            return Err(source_error(format!(
                "table {table} has a zero-size extent in gpkg_contents"
            )));
        }

        let crs = match crs {
            Some(crs) => crs,
            None => srs_crs(&connection, srs_id).map_err(|e| {
                source_error(format!("table {table} srs_id {srs_id}: {e}, pass a crs"))
            })?,
        };

        let selected: Vec<String> = [primary_key, &geometry_column]
            .into_iter()
            .chain(&property_columns)
            .map(|c| quote_identifier(c).map_err(source_error))
            .collect::<Result<_>>()?;
        let primary_key = quote_identifier(primary_key).map_err(source_error)?;
        let window_query = format!(
            "SELECT {} FROM {} WHERE {primary_key} IN (SELECT id FROM {} \
             WHERE maxx >= ?1 AND minx <= ?2 AND maxy >= ?3 AND miny <= ?4) \
             ORDER BY {primary_key}",
            selected.join(", "),
            quote_identifier(&table).map_err(source_error)?,
            quote_identifier(&rtree).map_err(source_error)?,
        );

        Ok(GpkgSrc {
            table: Arc::new(FeatureTable {
                path: path.to_path_buf(),
                name: table,
                window_query,
                property_columns,
                connections: Mutex::new(vec![connection]),
                rows_read: AtomicU64::new(0),
            }),
            extent: Bbox::new(min_x, min_y, max_x, max_y),
            origin_x: min_x,
            origin_y: max_y,
            // no segment lengths without reading every row, this is VecSrc's
            // own base when it has no segments
            base_resolution: longer_side / 1024.0,
            crs,
        })
    }

    pub fn read_features(&self) -> Result<FeatureCollection> {
        let everywhere = WindowReq {
            bbox: Bbox::new(
                f64::NEG_INFINITY,
                f64::NEG_INFINITY,
                f64::INFINITY,
                f64::INFINITY,
            ),
            resolution: self.base_resolution,
            time: None,
        };
        let features = self
            .table
            .query_window(&connect(&self.table.path)?, &everywhere)?;
        Ok(FeatureCollection {
            features: features
                .into_iter()
                .map(|feature| Feature {
                    id: Some(feature.id.into()),
                    geometry: Some(feature.geometry),
                    properties: feature.properties,
                })
                .collect(),
        })
    }

    pub fn crs(&self) -> &Crs {
        &self.crs
    }

    pub fn rows_read(&self) -> u64 {
        self.table.rows_read.load(Ordering::Relaxed)
    }
}

struct TableColumn {
    name: String,
    in_primary_key: bool,
}

fn table_columns(connection: &Connection, table: &str) -> rusqlite::Result<Vec<TableColumn>> {
    connection
        .prepare("SELECT name, pk > 0 FROM pragma_table_info(?1) ORDER BY cid")?
        .query_map([table], |row| {
            Ok(TableColumn {
                name: row.get(0)?,
                in_primary_key: row.get(1)?,
            })
        })?
        .collect()
}

pub fn read_geopackage(
    path: &Path,
    table: Option<&str>,
    crs: Option<Crs>,
) -> Result<(FeatureCollection, Option<Crs>)> {
    let source_error = |message: String| Error::Source(format!("{}: {message}", path.display()));
    let sql_error = |e: rusqlite::Error| source_error(e.to_string());
    let connection = connect(path)?;

    // sqlite matches table names ignoring ascii case, and compares text values exactly
    let registered: Option<String> = connection
        .query_row(
            "SELECT table_name FROM gpkg_contents \
             WHERE (?1 IS NULL AND data_type = 'features') OR table_name = ?1 COLLATE NOCASE \
             ORDER BY rowid LIMIT 1",
            [table],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    let table = registered
        .or_else(|| table.map(str::to_string))
        .ok_or_else(|| source_error("no feature table in gpkg_contents".into()))?;
    let in_table = |message: String| source_error(format!("table {table}: {message}"));

    let geometry_registration: Option<(String, i64)> = connection
        .query_row(
            "SELECT column_name, srs_id FROM gpkg_geometry_columns \
             WHERE table_name = ?1 COLLATE NOCASE",
            [&table],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let (geometry_column, srs_id) = match geometry_registration {
        Some((column, srs_id)) => (column, Some(srs_id)),
        None => (GEOMETRY_COLUMN.to_string(), None),
    };
    let crs = match (crs, srs_id) {
        (Some(crs), _) => Some(crs),
        // the geopackage spec's undefined geographic and cartesian crs
        (None, None | Some(0 | -1)) => None,
        (None, Some(srs_id)) => Some(
            srs_crs(&connection, srs_id)
                .map_err(|e| in_table(format!("srs_id {srs_id}: {e}, pass a crs")))?,
        ),
    };

    let columns = table_columns(&connection, &table).map_err(sql_error)?;
    let geometry_index = columns
        .iter()
        .position(|column| column.name.eq_ignore_ascii_case(&geometry_column))
        .ok_or_else(|| in_table(format!("has no geometry column {geometry_column}")))?;
    let key_columns: Vec<usize> = (0..columns.len())
        .filter(|&index| columns[index].in_primary_key)
        .collect();
    let id_index = match key_columns[..] {
        [index] => Some(index),
        _ => None,
    };
    let selected: Vec<String> = columns
        .iter()
        .map(|column| quote_identifier(&column.name).map_err(in_table))
        .collect::<Result<_>>()?;
    let query = format!(
        "SELECT {} FROM {}",
        selected.join(", "),
        quote_identifier(&table).map_err(source_error)?
    );

    let mut statement = connection.prepare(&query).map_err(sql_error)?;
    let mut rows = statement.query([]).map_err(sql_error)?;
    let mut features = Vec::new();
    while let Some(row) = rows.next().map_err(sql_error)? {
        let in_row = |message: String| in_table(format!("row {}: {message}", features.len() + 1));
        let id = match id_index.map(|index| row.get_ref(index)).transpose() {
            Ok(Some(ValueRef::Integer(key))) => Some(FeatureId::Number(key.into())),
            Ok(_) => None,
            Err(e) => return Err(sql_error(e)),
        };
        let geometry =
            stored_geometry(row.get_ref(geometry_index).map_err(sql_error)?).map_err(in_row)?;
        let mut properties = HashMap::new();
        for (index, column) in columns.iter().enumerate() {
            let is_feature_id = id.is_some()
                && id_index == Some(index)
                && column.name.eq_ignore_ascii_case(PRIMARY_KEY);
            if index == geometry_index || is_feature_id {
                continue;
            }
            let cell = row.get_ref(index).map_err(sql_error)?;
            if let ValueRef::Real(number) = cell
                && number.is_infinite()
            {
                return Err(in_row(format!(
                    "column {}: json has no number for {number}",
                    column.name
                )));
            }
            let value =
                property_value(cell).map_err(|e| in_row(format!("column {}: {e}", column.name)))?;
            if let Some(value) = value {
                properties.insert(column.name.clone(), value);
            }
        }
        features.push(Feature {
            id,
            geometry,
            properties,
        });
    }
    Ok((FeatureCollection { features }, crs))
}

fn stored_geometry(cell: ValueRef) -> std::result::Result<Option<FeatureGeometry>, String> {
    let blob = cell
        .as_blob_or_null()
        .map_err(|e| format!("geometry: {e}"))?;
    blob.map(|blob| match blob.starts_with(b"GP") {
        true => topoi_core::read_geopackage_geometry(blob),
        false => topoi_core::read_wkb(blob),
    })
    .transpose()
    .map_err(|e| format!("geometry: {e}"))
}

fn property_value(
    cell: ValueRef,
) -> std::result::Result<Option<serde_json::Value>, std::str::Utf8Error> {
    Ok(match cell {
        ValueRef::Null => Some(serde_json::Value::Null),
        ValueRef::Integer(i) => Some(i.into()),
        ValueRef::Real(r) => Some(r.into()),
        ValueRef::Text(bytes) => Some(std::str::from_utf8(bytes)?.into()),
        // a blob has no json form
        ValueRef::Blob(_) => None,
    })
}

pub fn feature_tables(path: &Path) -> Result<Vec<String>> {
    connect(path)?
        .prepare(
            "SELECT table_name FROM gpkg_contents WHERE data_type = 'features' \
             ORDER BY table_name",
        )
        .and_then(|mut statement| statement.query_map([], |row| row.get(0))?.collect())
        .map_err(|e| Error::Source(format!("{}: {e}", path.display())))
}

fn rtree_side(indexed: Option<f64>, recorded: f64) -> f64 {
    // sqlite rtrees store sides as 32 bit floats rounded outward, up to 2 parts in 2^23 from the value
    const ROUNDING: f64 = 2.0 / 8_388_608.0;
    indexed
        .filter(|indexed| (indexed - recorded).abs() > ROUNDING * recorded.abs())
        .unwrap_or(recorded)
}

fn connect(path: &Path) -> Result<Connection> {
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| Error::Source(format!("{}: {e}", path.display())))
}

fn quote_identifier(identifier: &str) -> std::result::Result<String, String> {
    if identifier.is_empty() {
        return Err("geopackage identifiers cannot be empty".into());
    }
    if identifier.contains('\0') {
        return Err(format!(
            "geopackage identifier {identifier:?} contains a NUL character"
        ));
    }
    if identifier.contains('"') {
        return Err(format!(
            "geopackage identifier {identifier} contains a double quote"
        ));
    }
    Ok(format!("\"{identifier}\""))
}

fn srs_crs(connection: &Connection, srs_id: i64) -> std::result::Result<Crs, String> {
    // gdal's GetSpatialRef reads definition_12_063 where the table has it and it is not undefined
    let wkt2 = if has_wkt2_column(connection)? {
        "definition_12_063"
    } else {
        "NULL"
    };
    let row: Option<(String, i64, String, Option<String>)> = connection
        .query_row(
            &format!(
                "SELECT organization, organization_coordsys_id, definition, {wkt2} \
                 FROM gpkg_spatial_ref_sys WHERE srs_id = ?1"
            ),
            [srs_id],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    let Some((organization, code, definition, wkt2_definition)) = row else {
        return Err("gpkg_spatial_ref_sys has no row for it".into());
    };
    let definition = wkt2_definition
        .filter(|wkt2| !wkt2.eq_ignore_ascii_case("undefined"))
        .unwrap_or(definition);
    authority_or_definition_crs(Some(&organization), Some(code), srs_id, &definition)
}

pub(crate) fn authority_or_definition_crs(
    authority: Option<&str>,
    code: Option<i64>,
    srs_id: i64,
    definition: &str,
) -> std::result::Result<Crs, String> {
    // gdal's GeoPackage GetSpatialRef and PostgreSQL FetchSRS take the epsg code only where it equals the srs id, else the definition
    if authority.is_some_and(|authority| authority.eq_ignore_ascii_case("EPSG"))
        && code == Some(srs_id)
        && let Ok(code) = u32::try_from(srs_id)
    {
        return Crs::from_code_or_replacement(CrsCode::Epsg(code)).map_err(|e| e.to_string());
    }
    let parsed = projicio_core::iso19111::Crs::from_wkt(definition)
        .map_err(|e| format!("projicio cannot read its definition {definition:?}: {e}"))?;
    Crs::from_projicio(&parsed).map_err(|e| e.to_string())
}

impl FeatureTable {
    fn read_window(&self, req: &WindowReq, base_resolution: f64, crs: Crs) -> Result<VectorChunk> {
        let pooled = self.connections.lock().unwrap().pop();
        let connection = match pooled {
            Some(connection) => connection,
            None => connect(&self.path)?,
        };
        let features = self.query_window(&connection, req);
        let mut pool = self.connections.lock().unwrap();
        if pool.len() < MAX_POOLED_CONNECTIONS {
            pool.push(connection);
        }
        drop(pool);
        let fragments = window_fragments(features?, req, base_resolution);
        Ok(VectorChunk::new(fragments, req.bbox, req.resolution, crs))
    }

    fn query_window(&self, connection: &Connection, req: &WindowReq) -> Result<Vec<VectorFeature>> {
        let sql_error = |e: rusqlite::Error| {
            Error::Source(format!("{} table {}: {e}", self.path.display(), self.name))
        };
        let mut statement = connection
            .prepare_cached(&self.window_query)
            .map_err(sql_error)?;
        let mut rows = statement
            .query([
                req.bbox.min_x,
                req.bbox.max_x,
                req.bbox.min_y,
                req.bbox.max_y,
            ])
            .map_err(sql_error)?;
        let mut features = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            self.rows_read.fetch_add(1, Ordering::Relaxed);
            let pk: i64 = row.get(0).map_err(sql_error)?;
            let row_error = |message: String| {
                Error::Source(format!(
                    "{} table {} row {pk}: {message}",
                    self.path.display(),
                    self.name
                ))
            };
            let id = u64::try_from(pk).map_err(|_| row_error("negative primary key".into()))?;
            // VecSrc drops a feature with no geometry the same way
            let Some(geometry) =
                stored_geometry(row.get_ref(1).map_err(sql_error)?).map_err(row_error)?
            else {
                continue;
            };
            let mut properties = HashMap::new();
            for (column, name) in self.property_columns.iter().enumerate() {
                let value = property_value(row.get_ref(column + 2).map_err(sql_error)?)
                    .map_err(|e| row_error(format!("column {name}: {e}")))?;
                if let Some(value) = value {
                    properties.insert(name.clone(), value);
                }
            }
            features.push(VectorFeature {
                id,
                geometry,
                properties,
            });
        }
        Ok(features)
    }
}

impl Source for GpkgSrc {
    fn identity(&self) -> String {
        let table = &self.table;
        format!(
            "GpkgSrc path={:?} table={:?} property_columns={:?} origin_x={:?} origin_y={:?} base_resolution={:?} crs={:?} {}",
            table.path,
            table.name,
            table.property_columns,
            self.origin_x,
            self.origin_y,
            self.base_resolution,
            self.crs,
            file_stamp(&table.path)
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Vector(VectorPattern {
            crs: SetField::one(self.crs.clone()),
            resolution: ResRange::at_least(self.base_resolution),
            chunk_px: SetField::Any,
        })))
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
        Some(self.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let table = self.table.clone();
        let req = *req;
        let (base_resolution, crs) = (self.base_resolution, self.crs.clone());
        Box::pin(async move {
            crate::engine::offload(move || {
                table
                    .read_window(&req, base_resolution, crs)
                    .map(Chunk::Vector)
            })
            .await
        })
    }
}

// "GPKG" in the sqlite header's application id field
const GPKG_APPLICATION_ID: i32 = 0x4750_4B47;
// geopackage 1.4, the spec version times ten thousand
const GPKG_USER_VERSION: i32 = 10400;
const GEOMETRY_COLUMN: &str = "geom";
const PRIMARY_KEY: &str = "fid";

// the tables the geopackage spec requires, with the columns and constraints gdal creates
const METADATA_TABLES: &str = "
    CREATE TABLE gpkg_spatial_ref_sys (
        srs_name TEXT NOT NULL,
        srs_id INTEGER NOT NULL PRIMARY KEY,
        organization TEXT NOT NULL,
        organization_coordsys_id INTEGER NOT NULL,
        definition TEXT NOT NULL,
        description TEXT);
    CREATE TABLE gpkg_contents (
        table_name TEXT NOT NULL PRIMARY KEY,
        data_type TEXT NOT NULL,
        identifier TEXT UNIQUE,
        description TEXT DEFAULT '',
        last_change DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
        min_x DOUBLE, min_y DOUBLE, max_x DOUBLE, max_y DOUBLE,
        srs_id INTEGER,
        CONSTRAINT fk_gc_r_srs_id FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys(srs_id));
    CREATE TABLE gpkg_geometry_columns (
        table_name TEXT NOT NULL,
        column_name TEXT NOT NULL,
        geometry_type_name TEXT NOT NULL,
        srs_id INTEGER NOT NULL,
        z TINYINT NOT NULL,
        m TINYINT NOT NULL,
        CONSTRAINT pk_geom_cols PRIMARY KEY (table_name, column_name),
        CONSTRAINT uk_gc_table_name UNIQUE (table_name),
        CONSTRAINT fk_gc_tn FOREIGN KEY (table_name) REFERENCES gpkg_contents(table_name),
        CONSTRAINT fk_gc_srs FOREIGN KEY (srs_id) REFERENCES gpkg_spatial_ref_sys (srs_id));
    INSERT INTO gpkg_spatial_ref_sys VALUES
        ('Undefined Cartesian SRS', -1, 'NONE', -1, 'undefined',
            'undefined Cartesian coordinate reference system'),
        ('Undefined geographic SRS', 0, 'NONE', 0, 'undefined',
            'undefined geographic coordinate reference system');";

// gpkg_extensions is optional in the geopackage spec
const EXTENSIONS_TABLE: &str = "
    CREATE TABLE IF NOT EXISTS gpkg_extensions (
        table_name TEXT,
        column_name TEXT,
        extension_name TEXT NOT NULL,
        definition TEXT NOT NULL,
        scope TEXT NOT NULL,
        CONSTRAINT ge_tce UNIQUE (table_name, column_name, extension_name));";

#[derive(Debug, Clone, Copy, PartialEq)]
enum ColumnType {
    Integer,
    Real,
    Text,
    Boolean,
}

impl ColumnType {
    fn of(value: &Value) -> Option<ColumnType> {
        match value {
            Value::Null => None,
            Value::Bool(_) => Some(ColumnType::Boolean),
            Value::Number(number) if number.is_i64() => Some(ColumnType::Integer),
            Value::Number(_) => Some(ColumnType::Real),
            Value::String(_) | Value::Array(_) | Value::Object(_) => Some(ColumnType::Text),
        }
    }

    fn merge(self, other: ColumnType) -> ColumnType {
        match (self, other) {
            (a, b) if a == b => a,
            (ColumnType::Integer, ColumnType::Real) | (ColumnType::Real, ColumnType::Integer) => {
                ColumnType::Real
            }
            _ => ColumnType::Text,
        }
    }

    fn sql_name(self) -> &'static str {
        match self {
            ColumnType::Integer => "INTEGER",
            ColumnType::Real => "REAL",
            ColumnType::Text => "TEXT",
            ColumnType::Boolean => "BOOLEAN",
        }
    }

    fn sql_value(self, value: Option<&Value>) -> rusqlite::types::Value {
        use rusqlite::types::Value as Sql;
        let Some(value) = value.filter(|v| !v.is_null()) else {
            return Sql::Null;
        };
        match (self, value) {
            (ColumnType::Text, Value::String(text)) => Sql::Text(text.clone()),
            (ColumnType::Text, other) => Sql::Text(other.to_string()),
            (ColumnType::Boolean, value) => Sql::Integer(i64::from(
                value
                    .as_bool()
                    .expect("a boolean column holds only booleans"),
            )),
            (ColumnType::Integer, value) => Sql::Integer(
                value
                    .as_i64()
                    .expect("an integer column holds only i64 numbers"),
            ),
            (ColumnType::Real, value) => {
                Sql::Real(value.as_f64().expect("a real column holds only numbers"))
            }
        }
    }
}

fn property_columns(
    features: &[VectorFeature],
) -> std::result::Result<Vec<(String, ColumnType)>, String> {
    let mut columns: BTreeMap<&str, Option<ColumnType>> = BTreeMap::new();
    for feature in features {
        for (name, value) in &feature.properties {
            let seen = columns.entry(name.as_str()).or_default();
            *seen = match (*seen, ColumnType::of(value)) {
                (Some(a), Some(b)) => Some(a.merge(b)),
                (a, b) => a.or(b),
            };
        }
    }
    // sqlite matches column names case-insensitively
    let mut folded: HashMap<String, &str> = HashMap::from([
        (PRIMARY_KEY.to_string(), PRIMARY_KEY),
        (GEOMETRY_COLUMN.to_string(), GEOMETRY_COLUMN),
    ]);
    for name in columns.keys().copied() {
        if let Some(other) = folded.insert(name.to_ascii_lowercase(), name) {
            return Err(format!(
                "property {name} has the name of column {other} once case is ignored, \
                 as geopackage column names are, rename the property"
            ));
        }
    }
    Ok(columns
        .into_iter()
        .map(|(name, kind)| (name.to_string(), kind.unwrap_or(ColumnType::Text)))
        .collect())
}

fn geometry_type_name(geometry: &FeatureGeometry) -> &'static str {
    match geometry {
        FeatureGeometry::Point(_) => "POINT",
        FeatureGeometry::LineString(_) => "LINESTRING",
        FeatureGeometry::Polygon(_) => "POLYGON",
        FeatureGeometry::MultiPoint(_) => "MULTIPOINT",
        FeatureGeometry::MultiLineString(_) => "MULTILINESTRING",
        FeatureGeometry::MultiPolygon(_) => "MULTIPOLYGON",
        FeatureGeometry::GeometryCollection(_) => "GEOMETRYCOLLECTION",
    }
}

pub(crate) fn shared_geometry_type_name(features: &[VectorFeature]) -> &'static str {
    let mut kinds = features
        .iter()
        .map(|feature| geometry_type_name(&feature.geometry));
    match kinds.next() {
        Some(first) if kinds.all(|kind| kind == first) => first,
        _ => "GEOMETRY",
    }
}

fn rtree_triggers(
    table: &str,
    rtree: &str,
    key_column: &str,
    geometry_column: &str,
) -> std::result::Result<String, String> {
    let trigger = |suffix: &str| quote_identifier(&format!("{rtree}_{suffix}"));
    let (insert, update6, update7, update2, update5, update4, delete) = (
        trigger("insert")?,
        trigger("update6")?,
        trigger("update7")?,
        trigger("update2")?,
        trigger("update5")?,
        trigger("update4")?,
        trigger("delete")?,
    );
    let quoted_table = quote_identifier(table)?;
    let quoted_rtree = quote_identifier(rtree)?;
    let geometry = quote_identifier(geometry_column)?;
    let key = quote_identifier(key_column)?;
    let bounds = format!(
        "ST_MinX(NEW.{geometry}), ST_MaxX(NEW.{geometry}), ST_MinY(NEW.{geometry}), ST_MaxY(NEW.{geometry})"
    );
    // gdal's geopackage 1.4 rtree triggers, calling ST_ functions plain sqlite lacks
    Ok(format!(
        "CREATE TRIGGER {insert} AFTER INSERT ON {quoted_table} \
         WHEN (new.{geometry} NOT NULL AND NOT ST_IsEmpty(NEW.{geometry})) \
         BEGIN INSERT OR REPLACE INTO {quoted_rtree} VALUES (NEW.{key}, {bounds}); END;
         CREATE TRIGGER {update6} AFTER UPDATE OF {geometry} ON {quoted_table} \
         WHEN OLD.{key} = NEW.{key} AND (NEW.{geometry} NOTNULL AND NOT ST_IsEmpty(NEW.{geometry})) \
         AND (OLD.{geometry} NOTNULL AND NOT ST_IsEmpty(OLD.{geometry})) \
         BEGIN UPDATE {quoted_rtree} SET minx = ST_MinX(NEW.{geometry}), maxx = ST_MaxX(NEW.{geometry}), \
         miny = ST_MinY(NEW.{geometry}), maxy = ST_MaxY(NEW.{geometry}) WHERE id = NEW.{key}; END;
         CREATE TRIGGER {update7} AFTER UPDATE OF {geometry} ON {quoted_table} \
         WHEN OLD.{key} = NEW.{key} AND (NEW.{geometry} NOTNULL AND NOT ST_IsEmpty(NEW.{geometry})) \
         AND (OLD.{geometry} ISNULL OR ST_IsEmpty(OLD.{geometry})) \
         BEGIN INSERT INTO {quoted_rtree} VALUES (NEW.{key}, {bounds}); END;
         CREATE TRIGGER {update2} AFTER UPDATE OF {geometry} ON {quoted_table} \
         WHEN OLD.{key} = NEW.{key} AND (NEW.{geometry} ISNULL OR ST_IsEmpty(NEW.{geometry})) \
         BEGIN DELETE FROM {quoted_rtree} WHERE id = OLD.{key}; END;
         CREATE TRIGGER {update5} AFTER UPDATE ON {quoted_table} \
         WHEN OLD.{key} != NEW.{key} AND (NEW.{geometry} NOTNULL AND NOT ST_IsEmpty(NEW.{geometry})) \
         BEGIN DELETE FROM {quoted_rtree} WHERE id = OLD.{key}; \
         INSERT OR REPLACE INTO {quoted_rtree} VALUES (NEW.{key}, {bounds}); END;
         CREATE TRIGGER {update4} AFTER UPDATE ON {quoted_table} \
         WHEN OLD.{key} != NEW.{key} AND (NEW.{geometry} ISNULL OR ST_IsEmpty(NEW.{geometry})) \
         BEGIN DELETE FROM {quoted_rtree} WHERE id IN (OLD.{key}, NEW.{key}); END;
         CREATE TRIGGER {delete} AFTER DELETE ON {quoted_table} WHEN old.{geometry} NOT NULL \
         BEGIN DELETE FROM {quoted_rtree} WHERE id = OLD.{key}; END;"
    ))
}

fn registered_epsg_srs(
    connection: &Connection,
    srs_id: i32,
    name: &str,
) -> std::result::Result<bool, String> {
    let registered: Option<(String, i64)> = connection
        .query_row(
            "SELECT organization, organization_coordsys_id FROM gpkg_spatial_ref_sys \
             WHERE srs_id = ?1",
            [srs_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    match registered {
        None => Ok(false),
        Some((organization, code))
            if organization.eq_ignore_ascii_case("EPSG") && code == i64::from(srs_id) =>
        {
            Ok(true)
        }
        Some((organization, code)) => Err(format!(
            "gpkg_spatial_ref_sys gives srs_id {srs_id} to {organization} {code}, not to {name}"
        )),
    }
}

// gdal's GetSrsId numbers a crs with no authority code from here up
const FIRST_CUSTOM_SRS_ID: i32 = 100000;

fn next_custom_srs_id(connection: &Connection) -> std::result::Result<i32, String> {
    let highest: Option<i32> = connection
        .query_row("SELECT MAX(srs_id) FROM gpkg_spatial_ref_sys", [], |row| {
            row.get(0)
        })
        .map_err(|e| e.to_string())?;
    match highest {
        None => Ok(FIRST_CUSTOM_SRS_ID),
        Some(highest) => Ok(highest
            .checked_add(1)
            .ok_or_else(|| format!("gpkg_spatial_ref_sys already uses srs_id {highest}"))?
            .max(FIRST_CUSTOM_SRS_ID)),
    }
}

fn table_exists(connection: &Connection, name: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        [name],
        |row| row.get(0),
    )
}

fn require_geopackage_tables(connection: &Connection) -> std::result::Result<(), String> {
    for required in [
        "gpkg_spatial_ref_sys",
        "gpkg_contents",
        "gpkg_geometry_columns",
    ] {
        if !table_exists(connection, required).map_err(|e| e.to_string())? {
            return Err(format!(
                "is a sqlite database without a {required} table, so not a geopackage"
            ));
        }
    }
    Ok(())
}

fn has_metadata_tables(connection: &Connection) -> rusqlite::Result<bool> {
    Ok(table_exists(connection, "gpkg_metadata")?
        && table_exists(connection, "gpkg_metadata_reference")?)
}

fn drop_feature_layer(connection: &Connection, table: &str) -> std::result::Result<(), String> {
    let sql_error = |e: rusqlite::Error| e.to_string();
    // sqlite matches table names ignoring ascii case
    let layer: Option<(String, String)> = connection
        .query_row(
            "SELECT table_name, data_type FROM gpkg_contents WHERE table_name = ?1 COLLATE NOCASE",
            [table],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(sql_error)?;
    let Some((layer, data_type)) = layer else {
        return Ok(());
    };
    if data_type != "features" && data_type != "attributes" {
        return Err(format!(
            "{layer} is a {data_type} table, which a feature layer cannot replace"
        ));
    }
    let geometry_column: Option<String> = connection
        .query_row(
            "SELECT column_name FROM gpkg_geometry_columns WHERE table_name = ?1",
            [&layer],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_error)?;
    // rusqlite's bundled sqlite enforces the foreign key from gpkg_geometry_columns to gpkg_contents
    for metadata in [
        "gpkg_geometry_columns",
        "gpkg_extensions",
        "gpkg_data_columns",
        "gpkg_ogr_contents",
        "gpkg_contents",
    ] {
        if table_exists(connection, metadata).map_err(sql_error)? {
            connection
                .execute(
                    &format!("DELETE FROM {metadata} WHERE table_name = ?1"),
                    [&layer],
                )
                .map_err(sql_error)?;
        }
    }
    if has_metadata_tables(connection).map_err(sql_error)? {
        // gdal's DeleteLayer keeps the metadata rows that another table also references
        let unshared: Vec<i64> = connection
            .prepare(
                "SELECT id FROM gpkg_metadata WHERE id IN (SELECT DISTINCT md_file_id FROM \
                 gpkg_metadata_reference WHERE lower(table_name) = lower(?1) AND md_parent_id \
                 IS NULL) AND id NOT IN (SELECT DISTINCT md_file_id FROM gpkg_metadata_reference \
                 WHERE md_file_id IN (SELECT DISTINCT md_file_id FROM gpkg_metadata_reference \
                 WHERE lower(table_name) = lower(?1) AND md_parent_id IS NULL) AND \
                 lower(table_name) <> lower(?1))",
            )
            .and_then(|mut select| {
                select
                    .query_map([&layer], |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()
            })
            .map_err(sql_error)?;
        // rusqlite's bundled sqlite enforces the foreign key from gpkg_metadata_reference to gpkg_metadata
        connection
            .execute(
                "DELETE FROM gpkg_metadata_reference WHERE lower(table_name) = lower(?1)",
                [&layer],
            )
            .map_err(sql_error)?;
        for id in unshared {
            connection
                .execute("DELETE FROM gpkg_metadata WHERE id = ?1", [id])
                .map_err(sql_error)?;
        }
    }
    // sqlite drops a table's triggers along with it
    connection
        .execute_batch(&format!("DROP TABLE {};", quote_identifier(&layer)?))
        .map_err(sql_error)?;
    if let Some(geometry_column) = geometry_column {
        let rtree = quote_identifier(&format!("rtree_{layer}_{geometry_column}"))?;
        connection
            .execute_batch(&format!("DROP TABLE IF EXISTS {rtree};"))
            .map_err(sql_error)?;
    }
    Ok(())
}

pub(crate) struct GeometryColumn<'a> {
    pub name: &'a str,
    pub type_name: &'a str,
    pub has_z: bool,
    pub has_m: bool,
    pub not_null: bool,
    pub crs: Option<&'a iso19111::Crs>,
    pub resolution: CoordinateResolution,
}

pub(crate) struct Column {
    pub name: String,
    pub sql_type: String,
    pub not_null: bool,
}

pub(crate) struct TableDefinition<'a> {
    pub name: &'a str,
    pub fid_column: &'a str,
    pub geometry: Option<GeometryColumn<'a>>,
    pub columns: Vec<Column>,
}

pub(crate) enum GeometryValue<'a> {
    Feature(&'a FeatureGeometry),
    Shape(Shape),
}

pub(crate) fn ogc_type_name(ogr_name: &str) -> String {
    ogc_camel_name(ogr_name).to_ascii_uppercase()
}

fn shape_type_names(geometry: &Geometry, names: &mut Vec<String>) {
    names.push(ogc_type_name(geometry.ogr_name()));
    // gdal's CreateGeometryExtensionIfNecessary descends into geometry collections only
    if let Geometry::MultiCurve(members)
    | Geometry::MultiSurface(members)
    | Geometry::GeometryCollection(members) = geometry
    {
        for member in members {
            shape_type_names(member, names);
        }
    }
}

fn shape_blob(shape: &Shape, srs_id: i32) -> Vec<u8> {
    // gdal's GPkgGeometryFromOGR: little endian header, no envelope on a point, x y z envelope when the shape has z
    let envelope = shape.envelope();
    let point = matches!(shape.geometry, Geometry::Point(_));
    let envelope_kind: u8 = match (&envelope, point, shape.has_z) {
        (None, _, _) | (_, true, _) => 0,
        (Some(_), false, true) => 2,
        (Some(_), false, false) => 1,
    };
    let empty_flag: u8 = if envelope.is_none() { 1 << 4 } else { 0 };
    let mut blob = vec![0x47, 0x50, 0, empty_flag | (envelope_kind << 1) | 1];
    blob.extend(srs_id.to_le_bytes());
    if let (Some(envelope), 1 | 2) = (envelope, envelope_kind) {
        for bound in [
            envelope.min_x,
            envelope.max_x,
            envelope.min_y,
            envelope.max_y,
        ] {
            blob.extend(bound.to_le_bytes());
        }
        if envelope_kind == 2 {
            blob.extend(envelope.min_z.to_le_bytes());
            blob.extend(envelope.max_z.to_le_bytes());
        }
    }
    blob.extend(shape.to_iso_wkb());
    blob
}

impl GeometryValue<'_> {
    fn blob(&self, srs_id: i32) -> Vec<u8> {
        match self {
            GeometryValue::Feature(geometry) => {
                topoi_core::write_geopackage_geometry(geometry, srs_id)
            }
            GeometryValue::Shape(shape) => shape_blob(shape, srs_id),
        }
    }

    fn envelope(&self) -> Option<Bbox> {
        match self {
            GeometryValue::Feature(geometry) => {
                let envelope = geometry_envelope(geometry);
                // geometry_envelope gives an empty geometry an infinite envelope
                envelope.min_x.is_finite().then_some(Bbox {
                    min_x: envelope.min_x,
                    min_y: envelope.min_y,
                    max_x: envelope.max_x,
                    max_y: envelope.max_y,
                })
            }
            GeometryValue::Shape(shape) => shape.envelope().map(|envelope| Bbox {
                min_x: envelope.min_x,
                min_y: envelope.min_y,
                max_x: envelope.max_x,
                max_y: envelope.max_y,
            }),
        }
    }

    fn type_names(&self) -> Vec<String> {
        match self {
            GeometryValue::Feature(geometry) => vec![geometry_type_name(geometry).to_string()],
            GeometryValue::Shape(shape) => {
                let mut names = Vec::new();
                shape_type_names(&shape.geometry, &mut names);
                names
            }
        }
    }
}

pub(crate) struct TableRow<'a> {
    pub fid: Option<i64>,
    pub geometry: Option<GeometryValue<'a>>,
    pub values: Vec<rusqlite::types::Value>,
}

pub(crate) struct SrsRegistration {
    pub epsg_srs_id: Option<i32>,
    reference: iso19111::Crs,
    pub wkt1: Option<String>,
}

pub(crate) fn srs_registration(
    crs: &iso19111::Crs,
) -> std::result::Result<SrsRegistration, String> {
    let missing_definition =
        |e: projicio_core::Error| format!("no definition for {}: {e}", crs.name());
    // gdal's GetSrsId runs AutoIdentifyEPSG on a crs without an authority, and imports a code it finds from EPSG
    let code = match epsg_identifier(crs) {
        Some(code) => code,
        None => {
            let identified = crs.auto_identify_epsg().map_err(missing_definition)?;
            match epsg_identifier(&identified) {
                Some(code) => code,
                None => {
                    return Ok(SrsRegistration {
                        epsg_srs_id: None,
                        wkt1: wkt1_definition(&identified),
                        reference: identified,
                    });
                }
            }
        }
    };
    let reference = create_coordinate_reference_system(code).map_err(missing_definition)?;
    Ok(SrsRegistration {
        epsg_srs_id: Some(
            i32::try_from(code).map_err(|_| format!("EPSG:{code} does not fit an i32 srs id"))?,
        ),
        wkt1: wkt1_definition(&reference),
        reference,
    })
}

fn wkt1_definition(reference: &iso19111::Crs) -> Option<String> {
    // gdal's GetSrsId writes no WKT1 for a geographic crs with three axes, which a compound crs over a geographic one is, nor for a derived geographic crs
    let geographic_with_three_axes = match reference {
        iso19111::Crs::Compound(compound) => {
            matches!(
                compound.components.first(),
                Some(iso19111::Crs::Geographic(_))
            )
        }
        iso19111::Crs::Geographic(geographic) => geographic.coordinate_system.axes.len() == 3,
        _ => false,
    };
    if geographic_with_three_axes || matches!(reference, iso19111::Crs::DerivedGeographic(_)) {
        return None;
    }
    // gdal's GetSrsId writes no WKT1 when the export fails, as it does for Equal Earth, which PROJ has no WKT1 name for
    reference
        .to_wkt_with_axes(WktDialect::Wkt1Gdal, WktLayout::SingleLine)
        .ok()
}

fn wkt2_definition(
    reference: &iso19111::Crs,
    dialect: WktDialect,
) -> std::result::Result<String, String> {
    reference
        .to_wkt_with_axes(dialect, WktLayout::SingleLine)
        .map_err(|e| format!("no WKT2 for {}: {e}", reference.name()))
}

fn has_wkt2_column(connection: &Connection) -> std::result::Result<bool, String> {
    connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_info('gpkg_spatial_ref_sys') \
             WHERE name = 'definition_12_063')",
            [],
            |row| row.get(0),
        )
        .map_err(|e| e.to_string())
}

fn add_wkt2_column(connection: &Connection) -> std::result::Result<(), String> {
    // gdal's ConvertGpkgSpatialRefSysToExtensionWkt2 rebuilds the table, giving each epsg row the WKT2 2015 of its definition and every other row undefined
    let sql_error = |e: rusqlite::Error| e.to_string();
    let rows: Vec<(String, i64, String, i64, String, Option<String>)> = connection
        .prepare(
            "SELECT srs_name, srs_id, organization, organization_coordsys_id, definition, \
             description FROM gpkg_spatial_ref_sys",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                })?
                .collect()
        })
        .map_err(sql_error)?;
    connection
        .execute_batch(
            "CREATE TABLE gpkg_spatial_ref_sys_temp (srs_name TEXT NOT NULL, \
             srs_id INTEGER NOT NULL PRIMARY KEY, organization TEXT NOT NULL, \
             organization_coordsys_id INTEGER NOT NULL, definition TEXT NOT NULL, \
             description TEXT, definition_12_063 TEXT NOT NULL, epoch DOUBLE);",
        )
        .map_err(sql_error)?;
    for (name, srs_id, organization, code, definition, description) in rows {
        let reference = match u32::try_from(code) {
            Ok(code) if organization.eq_ignore_ascii_case("EPSG") => match definition.as_str() {
                "undefined" => create_coordinate_reference_system(code).ok(),
                wkt => iso19111::Crs::from_wkt(wkt).ok(),
            },
            _ => None,
        };
        let wkt2 = match reference {
            Some(reference) => wkt2_definition(&reference, WktDialect::Wkt2_2015)?,
            None => "undefined".to_string(),
        };
        connection
            .execute(
                "INSERT INTO gpkg_spatial_ref_sys_temp (srs_name, srs_id, organization, \
                 organization_coordsys_id, definition, description, definition_12_063) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                rusqlite::params![
                    name,
                    srs_id,
                    organization,
                    code,
                    definition,
                    description,
                    wkt2
                ],
            )
            .map_err(sql_error)?;
    }
    connection
        .execute_batch(
            "DROP TABLE gpkg_spatial_ref_sys;
             ALTER TABLE gpkg_spatial_ref_sys_temp RENAME TO gpkg_spatial_ref_sys;
             INSERT INTO gpkg_extensions (table_name, column_name, extension_name, definition, \
             scope) VALUES ('gpkg_spatial_ref_sys', 'definition_12_063', 'gpkg_crs_wkt_1_1', \
             'http://www.geopackage.org/spec120/#extension_crs_wkt', 'read-write'), \
             ('gpkg_spatial_ref_sys', 'epoch', 'gpkg_crs_wkt_1_1', \
             'http://www.geopackage.org/spec/#extension_crs_wkt', 'read-write');",
        )
        .map_err(sql_error)
}

fn register_srs(
    connection: &Connection,
    registration: SrsRegistration,
) -> std::result::Result<i32, String> {
    let SrsRegistration {
        epsg_srs_id,
        reference,
        wkt1,
    } = registration;
    let name = reference.name();
    if let Some(srs_id) = epsg_srs_id
        && registered_epsg_srs(connection, srs_id, name)?
    {
        return Ok(srs_id);
    }
    let mut has_wkt2 = has_wkt2_column(connection)?;
    let wkt2_2015 = wkt2_definition(&reference, WktDialect::Wkt2_2015)?;
    if epsg_srs_id.is_none() {
        // gdal's GetSrsId reuses a row with the same definition before it adds one
        let registered: Option<i32> = if has_wkt2 {
            let wkt2_2019 = wkt2_definition(&reference, WktDialect::Wkt2_2019)?;
            connection
                .query_row(
                    "SELECT srs_id FROM gpkg_spatial_ref_sys WHERE definition = ?1 \
                     OR definition_12_063 IN (?2, ?3)",
                    rusqlite::params![wkt1, wkt2_2015, wkt2_2019],
                    |row| row.get(0),
                )
                .optional()
        } else {
            connection
                .query_row(
                    "SELECT srs_id FROM gpkg_spatial_ref_sys WHERE definition = ?1",
                    [&wkt1],
                    |row| row.get(0),
                )
                .optional()
        }
        .map_err(|e| e.to_string())?;
        if let Some(srs_id) = registered {
            return Ok(srs_id);
        }
    }
    if !has_wkt2 && wkt1.is_none() {
        add_wkt2_column(connection)?;
        has_wkt2 = true;
    }
    let (srs_id, organization) = match epsg_srs_id {
        Some(srs_id) => (srs_id, "EPSG"),
        None => (next_custom_srs_id(connection)?, "NONE"),
    };
    let definition = wkt1.unwrap_or_else(|| "undefined".to_string());
    let inserted = if has_wkt2 {
        connection.execute(
            "INSERT INTO gpkg_spatial_ref_sys (srs_name, srs_id, organization, \
             organization_coordsys_id, definition, definition_12_063) \
             VALUES (?1, ?2, ?3, ?2, ?4, ?5)",
            rusqlite::params![name, srs_id, organization, definition, wkt2_2015],
        )
    } else {
        connection.execute(
            "INSERT INTO gpkg_spatial_ref_sys (srs_name, srs_id, organization, \
             organization_coordsys_id, definition) VALUES (?1, ?2, ?3, ?2, ?4)",
            rusqlite::params![name, srs_id, organization, definition],
        )
    };
    inserted.map_err(|e| e.to_string())?;
    Ok(srs_id)
}

// gdal's GetSrsId gives a layer without a crs this row, one below its first custom srs_id
const UNDEFINED_SRS_ID: i32 = FIRST_CUSTOM_SRS_ID - 1;

fn register_undefined_srs(connection: &Connection) -> std::result::Result<i32, String> {
    let registered: Option<i32> = connection
        .query_row(
            "SELECT srs_id FROM gpkg_spatial_ref_sys WHERE srs_name = 'Undefined SRS' \
             AND organization = 'GDAL'",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|e| e.to_string())?;
    if let Some(srs_id) = registered {
        return Ok(srs_id);
    }
    let wkt1 = "LOCAL_CS[\"Undefined SRS\",LOCAL_DATUM[\"unknown\",32767],UNIT[\"unknown\",0],\
                AXIS[\"Easting\",EAST],AXIS[\"Northing\",NORTH]]";
    let inserted = if has_wkt2_column(connection)? {
        connection.execute(
            "INSERT INTO gpkg_spatial_ref_sys (srs_name, srs_id, organization, \
             organization_coordsys_id, definition, definition_12_063, description) VALUES \
             ('Undefined SRS', ?1, 'GDAL', ?1, ?2, 'ENGCRS[\"Undefined SRS\",EDATUM[\"unknown\"],\
             CS[Cartesian,2],AXIS[\"easting\",east,ORDER[1],LENGTHUNIT[\"unknown\",0]],\
             AXIS[\"northing\",north,ORDER[2],LENGTHUNIT[\"unknown\",0]]]', \
             'Custom undefined coordinate reference system')",
            rusqlite::params![UNDEFINED_SRS_ID, wkt1],
        )
    } else {
        connection.execute(
            "INSERT INTO gpkg_spatial_ref_sys (srs_name, srs_id, organization, \
             organization_coordsys_id, definition, description) VALUES ('Undefined SRS', ?1, \
             'GDAL', ?1, ?2, 'Custom undefined coordinate reference system')",
            rusqlite::params![UNDEFINED_SRS_ID, wkt1],
        )
    };
    inserted.map_err(|e| e.to_string())?;
    Ok(UNDEFINED_SRS_ID)
}

// the geometry types of the geopackage core, which need no gpkg_extensions row
const CORE_GEOMETRY_TYPE_NAMES: [&str; 8] = [
    "GEOMETRY",
    "POINT",
    "LINESTRING",
    "POLYGON",
    "MULTIPOINT",
    "MULTILINESTRING",
    "MULTIPOLYGON",
    "GEOMETRYCOLLECTION",
];

fn register_geometry_type_extension(
    connection: &Connection,
    table: &str,
    column: &str,
    type_name: &str,
) -> rusqlite::Result<()> {
    connection
        .execute(
            "INSERT OR IGNORE INTO gpkg_extensions (table_name, column_name, extension_name, \
             definition, scope) VALUES (?1, ?2, 'gpkg_geom_' || ?3, \
             'http://www.geopackage.org/spec120/#extension_geometry_types', 'read-write')",
            rusqlite::params![table, column, type_name],
        )
        .map(drop)
}

// gdal's CreateMetadataTables, which adds the spec's triggers only under CREATE_TRIGGERS=YES
const METADATA_TABLES_WITH_EXTENSIONS: &str = "
    CREATE TABLE gpkg_metadata (
        id INTEGER CONSTRAINT m_pk PRIMARY KEY ASC NOT NULL,
        md_scope TEXT NOT NULL DEFAULT 'dataset',
        md_standard_uri TEXT NOT NULL,
        mime_type TEXT NOT NULL DEFAULT 'text/xml',
        metadata TEXT NOT NULL DEFAULT '');
    CREATE TABLE gpkg_metadata_reference (
        reference_scope TEXT NOT NULL,
        table_name TEXT,
        column_name TEXT,
        row_id_value INTEGER,
        timestamp DATETIME NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ','now')),
        md_file_id INTEGER NOT NULL,
        md_parent_id INTEGER,
        CONSTRAINT crmr_mfi_fk FOREIGN KEY (md_file_id) REFERENCES gpkg_metadata(id),
        CONSTRAINT crmr_mpi_fk FOREIGN KEY (md_parent_id) REFERENCES gpkg_metadata(id));
    INSERT INTO gpkg_extensions (table_name, column_name, extension_name, definition, scope)
        VALUES ('gpkg_metadata', NULL, 'gpkg_metadata',
            'http://www.geopackage.org/spec120/#extension_metadata', 'read-write');
    INSERT INTO gpkg_extensions (table_name, column_name, extension_name, definition, scope)
        VALUES ('gpkg_metadata_reference', NULL, 'gpkg_metadata',
            'http://www.geopackage.org/spec120/#extension_metadata', 'read-write');";

fn register_coordinate_resolution(
    connection: &Connection,
    table: &str,
    column: &str,
    resolution: CoordinateResolution,
) -> rusqlite::Result<()> {
    let attributes: String = [
        ("xy_resolution", resolution.xy),
        ("z_resolution", resolution.z),
        ("m_resolution", resolution.m),
    ]
    .into_iter()
    .filter_map(|(name, value)| Some(format!(" {name}=\"{}\"", printf_g(value?, 6))))
    .collect();
    if attributes.is_empty() {
        return Ok(());
    }
    if !has_metadata_tables(connection)? {
        connection.execute_batch(METADATA_TABLES_WITH_EXTENSIONS)?;
    }
    // gdal's SetCreationParameters writes this element, with two spaces after its name
    let metadata = format!(
        "<CoordinatePrecision {attributes} discard_coord_lsb=\"false\" \
         undo_discard_coord_lsb_on_reading=\"false\" />"
    );
    connection.execute(
        "INSERT INTO gpkg_metadata (md_scope, md_standard_uri, mime_type, metadata) \
         VALUES ('dataset', 'http://gdal.org', 'text/xml', ?1)",
        [metadata],
    )?;
    connection.execute(
        "INSERT INTO gpkg_metadata_reference (reference_scope, table_name, column_name, \
         timestamp, md_file_id) VALUES ('column', ?1, ?2, \
         strftime('%Y-%m-%dT%H:%M:%fZ','now'), ?3)",
        rusqlite::params![table, column, connection.last_insert_rowid()],
    )?;
    Ok(())
}

pub(crate) fn write_table<'a>(
    path: &Path,
    table: &TableDefinition,
    rows: impl Iterator<Item = Result<TableRow<'a>>>,
) -> Result<u64> {
    let write_error = |message: String| Error::Write(format!("{}: {message}", path.display()));
    let sql_error = |e: rusqlite::Error| write_error(e.to_string());
    let registration = table
        .geometry
        .as_ref()
        .and_then(|geometry| geometry.crs)
        .map(srs_registration)
        .transpose()
        .map_err(write_error)?;
    let wgs84_definition = create_coordinate_reference_system(4326)
        .and_then(|wgs84| wgs84.to_wkt_with_axes(WktDialect::Wkt1Gdal, WktLayout::SingleLine))
        .map_err(|e| write_error(format!("no well-known text for EPSG:4326: {e}")))?;

    let quoted_table = quote_identifier(table.name).map_err(write_error)?;
    let quoted_fid = quote_identifier(table.fid_column).map_err(write_error)?;
    let mut inserted_columns = vec![quoted_fid.clone()];
    let mut column_definitions = vec![format!(
        "{quoted_fid} INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL"
    )];
    if let Some(geometry) = &table.geometry {
        let quoted = quote_identifier(geometry.name).map_err(write_error)?;
        let not_null = if geometry.not_null { " NOT NULL" } else { "" };
        column_definitions.push(format!("{quoted} {}{not_null}", geometry.type_name));
        inserted_columns.push(quoted);
    }
    for column in &table.columns {
        let quoted = quote_identifier(&column.name).map_err(write_error)?;
        let not_null = if column.not_null { " NOT NULL" } else { "" };
        column_definitions.push(format!("{quoted} {}{not_null}", column.sql_type));
        inserted_columns.push(quoted);
    }
    let insert_row = format!(
        "INSERT INTO {quoted_table} ({}) VALUES ({})",
        inserted_columns.join(", "),
        (1..=inserted_columns.len())
            .map(|i| format!("?{i}"))
            .collect::<Vec<_>>()
            .join(", "),
    );
    let rtree = table
        .geometry
        .as_ref()
        .map(|geometry| {
            let name = format!("rtree_{}_{}", table.name, geometry.name);
            let quoted = quote_identifier(&name)?;
            let triggers = rtree_triggers(table.name, &name, table.fid_column, geometry.name)?;
            Ok((quoted, triggers))
        })
        .transpose()
        .map_err(write_error)?;

    let mut connection = Connection::open(path).map_err(sql_error)?;
    if let Some(SrsRegistration { wkt1: None, .. }) = registration {
        // sqlite counts a foreign key violation when add_wkt2_column drops gpkg_spatial_ref_sys, and takes this pragma only outside a transaction
        connection
            .pragma_update(None, "foreign_keys", false)
            .map_err(sql_error)?;
    }
    let schema_error = |e: rusqlite::Error| match e.sqlite_error_code() {
        Some(ErrorCode::NotADatabase) => {
            write_error("is not a geopackage, nor any sqlite database".into())
        }
        _ => sql_error(e),
    };
    // sqlite takes the write lock at BEGIN IMMEDIATE, before the schema is read
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(schema_error)?;
    let schema_objects: i64 = transaction
        .query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))
        .map_err(schema_error)?;
    if schema_objects == 0 {
        transaction
            .pragma_update(None, "application_id", GPKG_APPLICATION_ID)
            .map_err(sql_error)?;
        transaction
            .pragma_update(None, "user_version", GPKG_USER_VERSION)
            .map_err(sql_error)?;
        transaction
            .execute_batch(METADATA_TABLES)
            .map_err(sql_error)?;
        transaction
            .execute(
                "INSERT INTO gpkg_spatial_ref_sys VALUES ('WGS 84 geodetic', 4326, 'EPSG', 4326, ?1, \
                 'longitude/latitude coordinates in decimal degrees on the WGS 84 spheroid')",
                [&wgs84_definition],
            )
            .map_err(sql_error)?;
    } else {
        require_geopackage_tables(&transaction).map_err(write_error)?;
        drop_feature_layer(&transaction, table.name).map_err(write_error)?;
    }
    transaction
        .execute_batch(EXTENSIONS_TABLE)
        .map_err(sql_error)?;
    let srs_id = match &table.geometry {
        // gdal's CreateLayer leaves an attributes table at srs_id 0
        None => Ok(0),
        Some(_) => match registration {
            Some(registration) => register_srs(&transaction, registration),
            None => register_undefined_srs(&transaction),
        },
    }
    .map_err(write_error)?;
    transaction
        .execute_batch(&format!(
            "CREATE TABLE {quoted_table} ( {});",
            column_definitions.join(", ")
        ))
        .map_err(sql_error)?;
    let data_type = if table.geometry.is_some() {
        "features"
    } else {
        "attributes"
    };
    transaction
        .execute(
            "INSERT INTO gpkg_contents (table_name, data_type, identifier, srs_id) \
             VALUES (?1, ?2, ?1, ?3)",
            rusqlite::params![table.name, data_type, srs_id],
        )
        .map_err(sql_error)?;
    if let (Some(geometry), Some((quoted_rtree, _))) = (&table.geometry, &rtree) {
        transaction
            .execute_batch(&format!(
                "CREATE VIRTUAL TABLE {quoted_rtree} USING rtree(id, minx, maxx, miny, maxy);"
            ))
            .map_err(sql_error)?;
        transaction
            .execute(
                "INSERT INTO gpkg_geometry_columns (table_name, column_name, geometry_type_name, \
                 srs_id, z, m) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![
                    table.name,
                    geometry.name,
                    geometry.type_name,
                    srs_id,
                    geometry.has_z,
                    geometry.has_m
                ],
            )
            .map_err(sql_error)?;
        if !CORE_GEOMETRY_TYPE_NAMES.contains(&geometry.type_name) {
            register_geometry_type_extension(
                &transaction,
                table.name,
                geometry.name,
                geometry.type_name,
            )
            .map_err(sql_error)?;
        }
        transaction
            .execute(
                "INSERT INTO gpkg_extensions (table_name, column_name, extension_name, definition, \
                 scope) VALUES (?1, ?2, 'gpkg_rtree_index', \
                 'http://www.geopackage.org/spec120/#extension_rtree', 'write-only')",
                rusqlite::params![table.name, geometry.name],
            )
            .map_err(sql_error)?;
        register_coordinate_resolution(
            &transaction,
            table.name,
            geometry.name,
            geometry.resolution,
        )
        .map_err(sql_error)?;
    }
    let mut extent: Option<Bbox> = None;
    let mut written = 0u64;
    {
        let mut insert = transaction.prepare(&insert_row).map_err(sql_error)?;
        let mut index = rtree
            .as_ref()
            .map(|(quoted_rtree, _)| {
                transaction.prepare(&format!(
                    "INSERT INTO {quoted_rtree} VALUES (?1, ?2, ?3, ?4, ?5)"
                ))
            })
            .transpose()
            .map_err(sql_error)?;
        for row in rows {
            let row = row?;
            let mut values = vec![row.fid.map_or(rusqlite::types::Value::Null, Into::into)];
            if table.geometry.is_some() {
                values.push(match &row.geometry {
                    Some(geometry) => rusqlite::types::Value::Blob(geometry.blob(srs_id)),
                    None => rusqlite::types::Value::Null,
                });
            }
            values.extend(row.values);
            let row_id = insert
                .insert(rusqlite::params_from_iter(values))
                .map_err(sql_error)?;
            written += 1;
            let (Some(geometry), Some(index), Some(geometry_column)) =
                (&row.geometry, &mut index, &table.geometry)
            else {
                continue;
            };
            let extension_type_names = geometry
                .type_names()
                .into_iter()
                .filter(|name| !CORE_GEOMETRY_TYPE_NAMES.contains(&name.as_str()));
            for type_name in extension_type_names {
                register_geometry_type_extension(
                    &transaction,
                    table.name,
                    geometry_column.name,
                    &type_name,
                )
                .map_err(sql_error)?;
            }
            let Some(envelope) = geometry.envelope() else {
                continue;
            };
            index
                .execute(rusqlite::params![
                    row_id,
                    envelope.min_x,
                    envelope.max_x,
                    envelope.min_y,
                    envelope.max_y
                ])
                .map_err(sql_error)?;
            extent = Some(match extent {
                Some(extent) => extent.union(&envelope),
                None => envelope,
            });
        }
    }
    if let Some(extent) = extent {
        // gdal's SaveExtent formats the extent with sqlite3_mprintf %.17g, which keeps 16 significant digits
        transaction
            .execute(
                "UPDATE gpkg_contents SET min_x = CAST(printf('%.17g', ?2) AS REAL), \
                 min_y = CAST(printf('%.17g', ?3) AS REAL), max_x = CAST(printf('%.17g', ?4) AS REAL), \
                 max_y = CAST(printf('%.17g', ?5) AS REAL) WHERE table_name = ?1",
                rusqlite::params![
                    table.name,
                    extent.min_x,
                    extent.min_y,
                    extent.max_x,
                    extent.max_y
                ],
            )
            .map_err(sql_error)?;
    }
    if let Some((_, triggers)) = &rtree {
        transaction.execute_batch(triggers).map_err(sql_error)?;
    }
    transaction.commit().map_err(sql_error)?;
    connection.close().map_err(|(_, e)| sql_error(e))?;
    Ok(written)
}

pub fn write_geopackage(
    path: &Path,
    table: &str,
    features: &[VectorFeature],
    crs: &Crs,
) -> Result<()> {
    let columns = property_columns(features)
        .map_err(|message| Error::Write(format!("{}: {message}", path.display())))?;
    let reference = crs.projicio()?;
    let definition = TableDefinition {
        name: table,
        fid_column: PRIMARY_KEY,
        geometry: Some(GeometryColumn {
            name: GEOMETRY_COLUMN,
            type_name: shared_geometry_type_name(features),
            has_z: false,
            has_m: false,
            not_null: false,
            crs: Some(&reference),
            resolution: CoordinateResolution::default(),
        }),
        columns: columns
            .iter()
            .map(|(name, kind)| Column {
                name: name.clone(),
                sql_type: kind.sql_name().to_string(),
                not_null: false,
            })
            .collect(),
    };
    let rows = features.iter().map(|feature| {
        let fid = i64::try_from(feature.id).map_err(|_| {
            Error::Write(format!(
                "{}: feature id {} does not fit a geopackage fid",
                path.display(),
                feature.id
            ))
        })?;
        Ok(TableRow {
            fid: Some(fid),
            geometry: Some(GeometryValue::Feature(&feature.geometry)),
            values: columns
                .iter()
                .map(|(name, kind)| kind.sql_value(feature.properties.get(name)))
                .collect(),
        })
    });
    write_table(path, &definition, rows).map(drop)
}
