use std::collections::HashMap;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use postgres::types::ToSql;
use postgres::{Client, NoTls, Row};
use serde_json::Value;

use super::gpkg::authority_or_definition_crs;
use super::vector::window_fragments;
use crate::caps::{CapsPattern, CapsSet, Constraint, Crs, ResRange, SetField, VectorPattern};
use crate::chunk::{Chunk, VectorChunk, VectorFeature};
use crate::element::Source;
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

const MAX_POOLED_CONNECTIONS: usize = 4;

pub(crate) struct Database {
    pub(crate) connection: String,
    config: postgres::Config,
    clients: Mutex<Vec<Client>>,
}

pub(crate) fn postgres_message(error: &postgres::Error) -> String {
    // postgres prints a server error as "db error" and keeps the server's message in the source
    match std::error::Error::source(error) {
        Some(cause) => format!("{error}: {cause}"),
        None => error.to_string(),
    }
}

impl Database {
    pub(crate) fn open(connection: &str) -> Result<Database> {
        let mut config = postgres::Config::from_str(connection)
            .map_err(|e| Error::Source(format!("postgres connection string: {e}")))?;
        if config.get_password().is_some() {
            return Err(Error::Source(
                "the postgres connection string holds a password, set PGPASSWORD instead".into(),
            ));
        }
        // the postgres crate does not read libpq's environment variables
        match std::env::var("PGPASSWORD") {
            Ok(password) => {
                config.password(password);
            }
            Err(std::env::VarError::NotPresent) => {}
            Err(e) => return Err(Error::Source(format!("PGPASSWORD: {e}"))),
        }
        Ok(Database {
            connection: connection.to_string(),
            config,
            clients: Mutex::new(Vec::new()),
        })
    }

    pub(crate) fn error(&self, message: impl std::fmt::Display) -> Error {
        Error::Source(format!("postgres {}: {message}", self.connection))
    }

    pub(crate) fn connect(&self) -> Result<Client> {
        self.config
            .connect(NoTls)
            .map_err(|e| self.error(postgres_message(&e)))
    }

    fn with_client<T>(
        &self,
        run: impl FnOnce(&mut Client) -> std::result::Result<T, postgres::Error>,
    ) -> Result<T> {
        let pooled = self.clients.lock().unwrap().pop();
        let mut client = match pooled {
            Some(client) => client,
            None => self.connect()?,
        };
        let result = run(&mut client).map_err(|e| self.error(postgres_message(&e)))?;
        let mut pool = self.clients.lock().unwrap();
        if pool.len() < MAX_POOLED_CONNECTIONS {
            pool.push(client);
        }
        Ok(result)
    }

    pub(crate) fn query(&self, sql: &str, parameters: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>> {
        self.with_client(|client| client.query(sql, parameters))
    }

    pub(crate) fn columns(&self, from: &str) -> Result<Vec<ColumnType>> {
        let statement =
            self.with_client(|client| client.prepare(&format!("SELECT * FROM {from} LIMIT 0")))?;
        Ok(statement
            .columns()
            .iter()
            .map(|column| ColumnType {
                name: column.name().to_string(),
                type_name: column.type_().name().to_string(),
                type_modifier: column.type_modifier(),
            })
            .collect())
    }

    pub(crate) fn srid_crs(&self, srid: i32) -> std::result::Result<Crs, String> {
        if srid == 0 {
            return Err("srid 0 names no crs".into());
        }
        let rows = self
            .query(
                "SELECT srtext, auth_name, auth_srid FROM spatial_ref_sys WHERE srid = $1",
                &[&srid],
            )
            .map_err(|e| e.to_string())?;
        let [row] = &rows[..] else {
            return Err("spatial_ref_sys has no row for it".into());
        };
        let definition: Option<String> = row.get(0);
        let authority: Option<String> = row.get(1);
        let code: Option<i32> = row.get(2);
        authority_or_definition_crs(
            authority.as_deref(),
            code.map(i64::from),
            i64::from(srid),
            definition.as_deref().unwrap_or_default(),
        )
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let clients = std::mem::take(self.clients.get_mut().unwrap());
        // postgres clients block on a runtime of their own as they close, which panics on a tokio worker thread
        if !clients.is_empty() {
            std::thread::spawn(move || drop(clients));
        }
    }
}

pub(crate) struct ColumnType {
    pub name: String,
    pub type_name: String,
    pub type_modifier: i32,
}

pub(crate) fn quote_identifier(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

pub(crate) fn quoted_table(table: &str) -> String {
    match table.split_once('.') {
        Some((schema, name)) => format!("{}.{}", quote_identifier(schema), quote_identifier(name)),
        None => quote_identifier(table),
    }
}

#[derive(Debug, Clone)]
pub enum FeatureQuery {
    Table(String),
    Sql(String),
}

#[derive(Debug, Clone)]
pub struct PostgisLayer {
    pub connection: String,
    pub query: FeatureQuery,
    pub geometry_column: Option<String>,
    pub crs: Option<Crs>,
}

#[derive(Debug, Clone, Copy)]
enum Decode {
    Boolean,
    Integer,
    Real,
    Text,
    Json,
}

impl Decode {
    fn select(self, column: &str) -> String {
        match self {
            Decode::Boolean => column.to_string(),
            Decode::Integer => format!("{column}::int8"),
            // gdal reads a real column as text through CPLAtof, which rounds as float8's input function does
            Decode::Real => format!("{column}::text::float8"),
            Decode::Text => format!("{column}::text"),
            Decode::Json => format!("to_json({column})::text"),
        }
    }
}

struct PropertyColumn {
    name: String,
    decode: Decode,
    ogr_type: &'static str,
}

fn numeric_reading(type_modifier: i32, query: &FeatureQuery) -> (Decode, &'static str) {
    // postgres packs a numeric's typmod as (width << 16) + scale + 4
    if type_modifier < 4 {
        return (Decode::Real, "Real");
    }
    let width = (type_modifier - 4) >> 16;
    let scale = (type_modifier - 4) & 0xFFFF;
    if scale > 0 {
        return (Decode::Real, "Real");
    }
    // gdal types a table's numeric by OGRPGCommonLayerSetType and a query's by ReadResultDefinition
    match query {
        FeatureQuery::Table(_) if width >= 10 => (Decode::Integer, "Integer64"),
        FeatureQuery::Table(_) => (Decode::Integer, "Integer"),
        FeatureQuery::Sql(_) if width <= 10 => (Decode::Integer, "Integer"),
        FeatureQuery::Sql(_) => (Decode::Real, "Real"),
    }
}

fn property_reading(column: &ColumnType, query: &FeatureQuery) -> (Decode, &'static str) {
    // the ogr field types gdal's PostgreSQL driver gives these postgres types, unknown ones read as strings
    match column.type_name.as_str() {
        "bool" => (Decode::Boolean, "Integer(Boolean)"),
        "int2" => (Decode::Integer, "Integer(Int16)"),
        "int4" => (Decode::Integer, "Integer"),
        "int8" => (Decode::Integer, "Integer64"),
        "float4" => (Decode::Real, "Real(Float32)"),
        "float8" => (Decode::Real, "Real"),
        "numeric" => numeric_reading(column.type_modifier, query),
        "json" | "jsonb" => (Decode::Json, "String(JSON)"),
        "uuid" => (Decode::Text, "String(UUID)"),
        "date" => (Decode::Text, "Date"),
        "time" | "timetz" => (Decode::Text, "Time"),
        "timestamp" | "timestamptz" => (Decode::Text, "DateTime"),
        "bytea" => (Decode::Text, "Binary"),
        "_bool" | "_int2" | "_int4" => (Decode::Json, "IntegerList"),
        "_int8" => (Decode::Json, "Integer64List"),
        "_float4" | "_float8" | "_numeric" => (Decode::Json, "RealList"),
        "_text" | "_varchar" | "_bpchar" => (Decode::Json, "StringList"),
        _ => (Decode::Text, "String"),
    }
}

fn integer_primary_key(database: &Database, table: &str) -> Result<Option<String>> {
    let rows = database.query(
        "SELECT a.attname, t.typname FROM pg_index i \
         JOIN pg_attribute a ON a.attrelid = i.indrelid AND a.attnum = ANY(i.indkey) \
         JOIN pg_type t ON t.oid = a.atttypid \
         WHERE i.indrelid = $1::text::regclass AND i.indisprimary",
        &[&table],
    )?;
    let [row] = &rows[..] else {
        return Ok(None);
    };
    let type_name: String = row.get(1);
    Ok(matches!(type_name.as_str(), "int2" | "int4" | "int8").then(|| row.get(0)))
}

pub struct PostgisSrc {
    table: Arc<FeatureTable>,
    extent: Bbox,
    base_resolution: f64,
    crs: Crs,
}

struct FeatureTable {
    database: Database,
    label: String,
    from: String,
    window_query: String,
    properties: Vec<PropertyColumn>,
    rows_read: AtomicU64,
}

impl PostgisSrc {
    pub fn open(layer: &PostgisLayer) -> Result<PostgisSrc> {
        let database = Database::open(&layer.connection)?;
        let (from, label) = match &layer.query {
            FeatureQuery::Table(name) => (quoted_table(name), format!("table {name}")),
            FeatureQuery::Sql(sql) => (format!("({sql}) AS geoplumb_query"), "query".to_string()),
        };
        let in_layer = |message: String| database.error(format!("{label}: {message}"));
        let columns = database.columns(&from)?;

        let geometry_column = match &layer.geometry_column {
            Some(name) => {
                let column = columns
                    .iter()
                    .find(|column| column.name == *name)
                    .ok_or_else(|| in_layer(format!("has no column {name}")))?;
                if column.type_name != "geometry" {
                    return Err(in_layer(format!(
                        "column {name} is a {}, geoplumb reads geometry columns",
                        column.type_name
                    )));
                }
                name.clone()
            }
            None => {
                let geometry_columns: Vec<&str> = columns
                    .iter()
                    .filter(|column| column.type_name == "geometry")
                    .map(|column| column.name.as_str())
                    .collect();
                match geometry_columns[..] {
                    [only] => only.to_string(),
                    [] => return Err(in_layer("has no geometry column".into())),
                    _ => {
                        return Err(in_layer(format!(
                            "has geometry columns {}, name one in geometry_column",
                            geometry_columns.join(", ")
                        )));
                    }
                }
            }
        };

        let primary_key = match &layer.query {
            FeatureQuery::Table(_) => integer_primary_key(&database, &from)?,
            FeatureQuery::Sql(_) => None,
        };
        // gdal's PostgreSQL driver takes a table's one integer primary key as the feature id, else a column named ogc_fid
        let fid_column = match primary_key {
            Some(key) => key,
            None => columns
                .iter()
                .find(|column| column.name.eq_ignore_ascii_case("ogc_fid"))
                .map(|column| column.name.clone())
                .ok_or_else(|| {
                    in_layer(
                        "has no integer primary key and no ogc_fid column, one of which gives \
                         each feature its id"
                            .into(),
                    )
                })?,
        };
        let properties: Vec<PropertyColumn> = columns
            .iter()
            .filter(|column| {
                column.name != fid_column
                    && !matches!(column.type_name.as_str(), "geometry" | "geography")
            })
            .map(|column| {
                let (decode, ogr_type) = property_reading(column, &layer.query);
                PropertyColumn {
                    name: column.name.clone(),
                    decode,
                    ogr_type,
                }
            })
            .collect();

        let geometry = quote_identifier(&geometry_column);
        let summary = database.query(
            &format!(
                "SELECT srids, srid, ST_XMin(extent), ST_YMin(extent), ST_XMax(extent), \
                 ST_YMax(extent) FROM (SELECT count(DISTINCT ST_SRID({geometry})) AS srids, \
                 min(ST_SRID({geometry})) AS srid, ST_Extent({geometry}) AS extent \
                 FROM {from}) AS summary"
            ),
            &[],
        )?;
        let srids: i64 = summary[0].get(0);
        if srids > 1 {
            return Err(in_layer(format!(
                "column {geometry_column} mixes {srids} srids"
            )));
        }
        let srid: Option<i32> = summary[0].get(1);
        let bounds: [Option<f64>; 4] = [2, 3, 4, 5].map(|index| summary[0].get(index));
        let (Some(srid), [Some(min_x), Some(min_y), Some(max_x), Some(max_y)]) = (srid, bounds)
        else {
            return Err(in_layer(format!(
                "column {geometry_column} holds no geometry"
            )));
        };
        let longer_side = (max_x - min_x).max(max_y - min_y);
        if longer_side <= 0.0 {
            return Err(in_layer(format!(
                "column {geometry_column} has a zero-size extent"
            )));
        }
        let crs = match &layer.crs {
            Some(crs) => crs.clone(),
            None => database
                .srid_crs(srid)
                .map_err(|e| in_layer(format!("srid {srid}: {e}, pass a crs")))?,
        };

        let selected: Vec<String> = [
            format!("{}::int8", quote_identifier(&fid_column)),
            format!("ST_AsBinary(ST_Force2D({geometry}))"),
        ]
        .into_iter()
        .chain(
            properties
                .iter()
                .map(|property| property.decode.select(&quote_identifier(&property.name))),
        )
        .collect();
        let window_query = format!(
            "SELECT {} FROM {from} WHERE {geometry} && ST_MakeEnvelope($1, $2, $3, $4, {srid})",
            selected.join(", ")
        );

        Ok(PostgisSrc {
            table: Arc::new(FeatureTable {
                database,
                label,
                from,
                window_query,
                properties,
                rows_read: AtomicU64::new(0),
            }),
            extent: Bbox::new(min_x, min_y, max_x, max_y),
            // VecSrc's base when it has no segment lengths, which would need every row read
            base_resolution: longer_side / 1024.0,
            crs,
        })
    }

    pub fn crs(&self) -> &Crs {
        &self.crs
    }

    pub fn rows_read(&self) -> u64 {
        self.table.rows_read.load(Ordering::Relaxed)
    }

    pub fn ogr_field_types(&self) -> Vec<(&str, &'static str)> {
        self.table
            .properties
            .iter()
            .map(|property| (property.name.as_str(), property.ogr_type))
            .collect()
    }

    pub fn features_count(&self) -> Result<u64> {
        let table = &self.table;
        let rows = table
            .database
            .query(&format!("SELECT count(*) FROM {}", table.from), &[])?;
        let count: i64 = rows[0].get(0);
        Ok(u64::try_from(count).expect("count(*) is never negative"))
    }
}

impl FeatureTable {
    fn read_window(&self, req: &WindowReq, base_resolution: f64, crs: Crs) -> Result<VectorChunk> {
        let bbox = &req.bbox;
        let rows = self.database.query(
            &self.window_query,
            &[&bbox.min_x, &bbox.min_y, &bbox.max_x, &bbox.max_y],
        )?;
        self.rows_read
            .fetch_add(rows.len() as u64, Ordering::Relaxed);
        let features = rows
            .iter()
            .map(|row| self.feature(row))
            .collect::<Result<Vec<_>>>()?;
        let fragments = window_fragments(features, req, base_resolution);
        Ok(VectorChunk::new(fragments, req.bbox, req.resolution, crs))
    }

    fn feature(&self, row: &Row) -> Result<VectorFeature> {
        let in_table = |message: String| self.database.error(format!("{}: {message}", self.label));
        let fid: Option<i64> = row.try_get(0).map_err(|e| in_table(e.to_string()))?;
        let fid = fid.ok_or_else(|| in_table("a feature has a null id".into()))?;
        let in_feature = |message: String| in_table(format!("feature {fid}: {message}"));
        let id = u64::try_from(fid).map_err(|_| in_feature("the id is negative".into()))?;
        let wkb: &[u8] = row.try_get(1).map_err(|e| in_feature(e.to_string()))?;
        let geometry =
            topoi_core::read_wkb(wkb).map_err(|e| in_feature(format!("geometry: {e}")))?;
        let mut properties = HashMap::with_capacity(self.properties.len());
        for (index, property) in self.properties.iter().enumerate() {
            let at = index + 2;
            let column_error = |e: postgres::Error| in_feature(format!("{}: {e}", property.name));
            let value = match property.decode {
                Decode::Boolean => row
                    .try_get::<_, Option<bool>>(at)
                    .map_err(column_error)?
                    .map(Value::Bool),
                Decode::Integer => row
                    .try_get::<_, Option<i64>>(at)
                    .map_err(column_error)?
                    .map(Value::from),
                Decode::Real => row
                    .try_get::<_, Option<f64>>(at)
                    .map_err(column_error)?
                    .map(Value::from),
                Decode::Text => row
                    .try_get::<_, Option<String>>(at)
                    .map_err(column_error)?
                    .map(Value::String),
                Decode::Json => row
                    .try_get::<_, Option<&str>>(at)
                    .map_err(column_error)?
                    .map(serde_json::from_str::<Value>)
                    .transpose()
                    .map_err(|e| in_feature(format!("{}: {e}", property.name)))?,
            };
            properties.insert(property.name.clone(), value.unwrap_or(Value::Null));
        }
        Ok(VectorFeature {
            id,
            geometry,
            properties,
        })
    }
}

impl Source for PostgisSrc {
    fn identity(&self) -> String {
        let table = &self.table;
        format!(
            "PostgisSrc connection={:?} from={:?} query={:?} base_resolution={:?} crs={:?}",
            table.database.connection,
            table.from,
            table.window_query,
            self.base_resolution,
            self.crs
        )
    }

    fn identity_names_data_version(&self) -> bool {
        false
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
            origin_x: self.extent.min_x,
            origin_y: self.extent.max_y,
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

pub struct GeometryTable {
    pub layer: String,
    pub table: String,
    pub geometry_column: String,
    pub geometry_type: &'static str,
}

fn ogr_geometry_type(postgis_type: &str) -> std::result::Result<&'static str, String> {
    Ok(match postgis_type {
        "POINT" => "Point",
        "LINESTRING" => "LineString",
        "POLYGON" => "Polygon",
        "MULTIPOINT" => "MultiPoint",
        "MULTILINESTRING" => "MultiLineString",
        "MULTIPOLYGON" => "MultiPolygon",
        "GEOMETRYCOLLECTION" => "GeometryCollection",
        "GEOMETRY" => "Geometry",
        other => return Err(format!("geometry type {other} is not one geoplumb reads")),
    })
}

pub fn geometry_tables(connection: &str) -> Result<Vec<GeometryTable>> {
    let database = Database::open(connection)?;
    let rows = database.query(
        "SELECT f_table_schema::text, f_table_name::text, f_geometry_column::text, type, \
         count(*) OVER (PARTITION BY f_table_schema, f_table_name) FROM geometry_columns \
         ORDER BY f_table_schema, f_table_name, f_geometry_column",
        &[],
    )?;
    rows.iter()
        .map(|row| {
            let schema: String = row.get(0);
            let name: String = row.get(1);
            let geometry_column: String = row.get(2);
            let postgis_type: String = row.get(3);
            let columns_in_table: i64 = row.get(4);
            // ogr names a table in the public schema without it
            let table = match schema.as_str() {
                "public" => name,
                _ => format!("{schema}.{name}"),
            };
            let layer = match columns_in_table {
                1 => table.clone(),
                _ => format!("{table}({geometry_column})"),
            };
            Ok(GeometryTable {
                geometry_type: ogr_geometry_type(&postgis_type)
                    .map_err(|e| database.error(format!("table {table}: {e}")))?,
                layer,
                table,
                geometry_column,
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_connection_string_with_a_password_is_refused() {
        let error = Database::open("host=localhost user=postgres password=secret")
            .err()
            .expect("a password is refused");
        assert!(!error.to_string().contains("secret"), "{error}");
    }

    #[test]
    fn numeric_columns_read_as_gdal_types_them() {
        let typmod = |width: i32, scale: i32| (width << 16) + scale + 4;
        let table = FeatureQuery::Table("t".into());
        let sql = FeatureQuery::Sql("SELECT 1".into());
        let cases = [
            (-1, &table, "Real"),
            (typmod(9, 0), &table, "Integer"),
            (typmod(12, 0), &table, "Integer64"),
            (typmod(12, 2), &table, "Real"),
            (typmod(10, 0), &sql, "Integer"),
            (typmod(11, 0), &sql, "Real"),
        ];
        for (type_modifier, query, wanted) in cases {
            assert_eq!(
                numeric_reading(type_modifier, query).1,
                wanted,
                "{type_modifier}"
            );
        }
    }
}
