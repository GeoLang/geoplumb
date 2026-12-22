use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};

use flate2::read::ZlibDecoder;
use projicio_core::iso19111;
use projicio_core::registry::CrsCode;
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry};
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring, read_wkb,
    read_wkt,
};

use super::ogr_text::{
    DateKind, ListKind, TextValueType, gdal_atof, gdal_atoll, gdal_value_type, json_real,
    ogr_integer, ogr_list_from_text, ogr_parse_date,
};
use super::vector::{OgrFlatType, OgrLayer, OgrType, VecSrc, geometries_extent};
use crate::caps::Crs;
use crate::error::{Error, Result};

impl VecSrc {
    pub fn from_sqlite(path: &Path, layer: Option<&str>, crs: Option<Crs>) -> Result<Self> {
        let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let database = SqliteDatabase::open(path)?;
        let layer = match layer {
            Some(layer) => layer.to_string(),
            None => match database.layer_names().as_slice() {
                [only] => only.to_string(),
                [] => return Err(named("holds no layer gdal lists".to_string())),
                names => {
                    return Err(named(format!(
                        "the database holds the layers {}, name one with layer",
                        names.join(", ")
                    )));
                }
            },
        };
        let read = database.read_layer(&layer)?;
        let crs = crs.or(read.crs).ok_or_else(|| {
            named(format!(
                "layer {layer} has no srid gdal reads as its crs, pass a crs"
            ))
        })?;
        if read
            .collection
            .features
            .iter()
            .all(|feature| feature.geometry.is_none())
        {
            return Err(named(format!(
                "layer {layer} holds no feature with a geometry"
            )));
        }
        VecSrc::new(read.collection, crs)
    }
}

pub fn is_sqlite(head: &[u8]) -> bool {
    // gdal's SQLite driver leaves a file whose application id at byte 68 names a geopackage to its GPKG driver
    head.starts_with(b"SQLite format 3")
        && !matches!(head.get(68..72), Some(b"GP10" | b"GP11" | b"GPKG"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    OgrStyle,
    Spatialite3,
    Spatialite4,
    Plain,
}

struct ViewDefinition {
    geometry_column: String,
    rowid_column: String,
    table: String,
    table_geometry_column: String,
}

enum LayerSource {
    Table { is_table: bool },
    View(ViewDefinition),
}

struct LayerEntry {
    name: String,
    source: LayerSource,
}

pub struct SqliteDatabase {
    path: PathBuf,
    connection: Connection,
    layout: Layout,
    layers: Vec<LayerEntry>,
    table_geometry_columns: Vec<TableGeometryColumn>,
}

struct TableGeometryColumn {
    table: String,
    lowercase_column: String,
}

fn sql_text(value: ValueRef) -> Option<String> {
    // sqlite3_get_table returns every value as text
    match value {
        ValueRef::Null => None,
        ValueRef::Integer(value) => Some(value.to_string()),
        ValueRef::Real(value) => Some(value.to_string()),
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            Some(String::from_utf8_lossy(bytes).into_owned())
        }
    }
}

fn text_rows(
    connection: &Connection,
    sql: &str,
    columns: usize,
) -> rusqlite::Result<Vec<Vec<Option<String>>>> {
    let mut statement = connection.prepare(sql)?;
    let mut rows = statement.query([])?;
    let mut texts = Vec::new();
    while let Some(row) = rows.next()? {
        texts.push(
            (0..columns)
                .map(|index| row.get_ref(index).map(sql_text))
                .collect::<rusqlite::Result<_>>()?,
        );
    }
    Ok(texts)
}

const OGR_STYLE_GEOMETRY_COLUMNS: &str = "SELECT f_table_name, f_geometry_column, geometry_type, \
     coord_dimension, geometry_format, srid FROM geometry_columns LIMIT 10000";
const SPATIALITE3_GEOMETRY_COLUMNS: &str = "SELECT sm.name, gc.f_geometry_column, gc.type, \
     gc.coord_dimension, gc.srid, gc.spatial_index_enabled FROM geometry_columns gc \
     JOIN sqlite_master sm ON LOWER(gc.f_table_name)=LOWER(sm.name) LIMIT 10000";
const SPATIALITE4_GEOMETRY_COLUMNS: &str = "SELECT sm.name, gc.f_geometry_column, \
     gc.geometry_type, gc.coord_dimension, gc.srid, gc.spatial_index_enabled FROM \
     geometry_columns gc JOIN sqlite_master sm ON LOWER(gc.f_table_name)=LOWER(sm.name) \
     LIMIT 10000";

fn raster_coverage_tables(connection: &Connection) -> rusqlite::Result<HashSet<String>> {
    // gdal's SQLite driver hides the tables of each RasterLite2 coverage in a spatialite 4 database
    let has_coverages = !text_rows(
        connection,
        "SELECT name FROM sqlite_master WHERE type = 'table' AND name = 'raster_coverages'",
        1,
    )?
    .is_empty();
    if !has_coverages {
        return Ok(HashSet::new());
    }
    let coverages = text_rows(
        connection,
        "SELECT coverage_name FROM raster_coverages LIMIT 10000",
        1,
    )
    .unwrap_or_default();
    Ok(coverages
        .into_iter()
        .filter_map(|row| row.into_iter().next().flatten())
        .flat_map(|coverage| [format!("{coverage}_sections"), format!("{coverage}_tiles")])
        .collect())
}

fn spatialite_views(connection: &Connection) -> Vec<LayerEntry> {
    // gdal's SQLite driver lists no view when views_geometry_columns is missing
    let Ok(rows) = text_rows(
        connection,
        "SELECT view_name, view_geometry, view_rowid, f_table_name, f_geometry_column \
         FROM views_geometry_columns LIMIT 10000",
        5,
    ) else {
        return Vec::new();
    };
    rows.into_iter()
        .filter_map(|row| {
            let [name, geometry, rowid, table, table_geometry] =
                <[Option<String>; 5]>::try_from(row).ok()?;
            Some(LayerEntry {
                name: name?,
                source: LayerSource::View(ViewDefinition {
                    geometry_column: geometry?,
                    rowid_column: rowid?,
                    table: table?,
                    table_geometry_column: table_geometry?,
                }),
            })
        })
        .collect()
}

fn listed_tables(rows: &[Vec<Option<String>>], hidden: &HashSet<String>) -> Vec<LayerEntry> {
    // gdal opens one layer per table, matching names in any case as GetLayerByName does
    let mut entries: Vec<LayerEntry> = Vec::new();
    for name in rows.iter().filter_map(|row| row[0].as_ref()) {
        if hidden.contains(name)
            || entries
                .iter()
                .any(|entry| entry.name.eq_ignore_ascii_case(name))
        {
            continue;
        }
        entries.push(LayerEntry {
            name: name.clone(),
            source: LayerSource::Table { is_table: true },
        });
    }
    entries
}

fn plain_tables(connection: &Connection) -> rusqlite::Result<Vec<LayerEntry>> {
    let rows = text_rows(
        connection,
        "SELECT name, type FROM sqlite_master WHERE type IN ('table','view') \
         UNION ALL SELECT name, type FROM sqlite_temp_master WHERE type IN ('table','view') \
         ORDER BY 1 LIMIT 10000",
        2,
    )?;
    Ok(rows
        .into_iter()
        .filter_map(|row| {
            let [name, kind] = <[Option<String>; 2]>::try_from(row).ok()?;
            Some(LayerEntry {
                name: name?,
                source: LayerSource::Table {
                    is_table: kind.as_deref() == Some("table"),
                },
            })
        })
        .collect())
}

impl SqliteDatabase {
    pub fn open(path: &Path) -> Result<Self> {
        let sql_error = |e: rusqlite::Error| Error::Source(format!("{}: {e}", path.display()));
        let connection = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(sql_error)?;
        // gdal's SQLite driver takes the layout of the first geometry_columns query that runs
        let attempts = [
            (Layout::OgrStyle, OGR_STYLE_GEOMETRY_COLUMNS),
            (Layout::Spatialite3, SPATIALITE3_GEOMETRY_COLUMNS),
            (Layout::Spatialite4, SPATIALITE4_GEOMETRY_COLUMNS),
        ];
        let found = attempts.into_iter().find_map(|(layout, sql)| {
            let rows = text_rows(&connection, sql, 2).ok()?;
            Some((layout, rows))
        });
        let Some((layout, rows)) = found else {
            let layers = plain_tables(&connection).map_err(sql_error)?;
            return Ok(SqliteDatabase {
                path: path.to_path_buf(),
                connection,
                layout: Layout::Plain,
                layers,
                table_geometry_columns: Vec::new(),
            });
        };
        let hidden = match layout {
            Layout::Spatialite4 => raster_coverage_tables(&connection).map_err(sql_error)?,
            _ => HashSet::new(),
        };
        let table_geometry_columns = rows
            .iter()
            .filter_map(|row| match (&row[0], &row[1]) {
                (Some(table), Some(column)) if !hidden.contains(table) => {
                    Some(TableGeometryColumn {
                        table: table.clone(),
                        lowercase_column: column.to_lowercase(),
                    })
                }
                _ => None,
            })
            .collect();
        let mut layers = listed_tables(&rows, &hidden);
        if layout != Layout::OgrStyle {
            layers.extend(spatialite_views(&connection));
        }
        Ok(SqliteDatabase {
            path: path.to_path_buf(),
            connection,
            layout,
            layers,
            table_geometry_columns,
        })
    }

    pub fn layer_names(&self) -> Vec<&str> {
        self.layers
            .iter()
            .map(|entry| entry.name.as_str())
            .collect()
    }

    fn layer(&self, name: &str) -> Option<&LayerEntry> {
        // gdal's GetLayerByName takes an exact match before one in any case
        self.layers
            .iter()
            .find(|entry| entry.name == name)
            .or_else(|| {
                self.layers
                    .iter()
                    .find(|entry| entry.name.eq_ignore_ascii_case(name))
            })
    }

    pub fn read_layer(&self, name: &str) -> Result<OgrLayer> {
        let entry = self.layer(name).ok_or_else(|| {
            Error::Source(format!(
                "{}: no layer {name}, the database holds {}",
                self.path.display(),
                self.layer_names().join(", ")
            ))
        })?;
        let read = match &entry.source {
            LayerSource::Table { is_table } => self.read_table(&entry.name, *is_table),
            LayerSource::View(view) => self.read_view(&entry.name, view),
        };
        read.map_err(|message| {
            Error::Source(format!(
                "{} layer {}: {message}",
                self.path.display(),
                entry.name
            ))
        })
    }

    fn read_table(&self, name: &str, is_table: bool) -> std::result::Result<OgrLayer, String> {
        // gdal's OGRSQLiteTableLayer::EstablishFeatureDefn
        let geometry_columns: Vec<String> = self
            .table_geometry_columns
            .iter()
            .filter(|column| column.table == name)
            .map(|column| column.lowercase_column.clone())
            .collect();
        let rowid = match is_table {
            true => Some("_rowid_".to_string()),
            false => None,
        };
        let query = LayerQuery {
            name,
            rowid,
            geometry_columns: &geometry_columns,
        };
        let schema = self.layer_schema(&query)?;
        let geometry = match &schema.geometry {
            Some(column) => Some(
                self.geometry_metadata(name, &column.name)
                    .map_err(|e| e.to_string())?,
            ),
            None => None,
        };
        self.read_features(&query, schema, geometry)
    }

    fn read_view(
        &self,
        name: &str,
        view: &ViewDefinition,
    ) -> std::result::Result<OgrLayer, String> {
        // gdal's OGRSQLiteViewLayer takes the geometry type and crs from the view's underlying table
        let geometry_columns = [view.geometry_column.clone()];
        let query = LayerQuery {
            name,
            rowid: Some(quoted(&view.rowid_column)),
            geometry_columns: &geometry_columns,
        };
        let schema = self.layer_schema(&query)?;
        let mut metadata = self
            .geometry_metadata(&view.table, &view.table_geometry_column)
            .map_err(|e| e.to_string())?;
        metadata.format = GeometryFormat::Spatialite;
        let geometry = schema.geometry.as_ref().map(|_| metadata);
        self.read_features(&query, schema, geometry)
    }

    fn geometry_metadata(&self, table: &str, column: &str) -> rusqlite::Result<GeometryMetadata> {
        let sql = match self.layout {
            Layout::OgrStyle => {
                "SELECT srid, geometry_type, coord_dimension, geometry_format FROM geometry_columns \
                 WHERE lower(f_table_name) = lower(?1) AND lower(f_geometry_column) = lower(?2)"
            }
            Layout::Spatialite3 => {
                "SELECT srid, type, coord_dimension, spatial_index_enabled FROM geometry_columns \
                 WHERE lower(f_table_name) = lower(?1) AND lower(f_geometry_column) = lower(?2)"
            }
            Layout::Spatialite4 => {
                "SELECT srid, geometry_type, coord_dimension, spatial_index_enabled FROM \
                 geometry_columns WHERE lower(f_table_name) = lower(?1) AND \
                 lower(f_geometry_column) = lower(?2)"
            }
            // gdal's metadata query fails on a database with no geometry_columns
            Layout::Plain => return Ok(UNKNOWN_METADATA),
        };
        let mut statement = self.connection.prepare(sql)?;
        let rows: Vec<[Option<String>; 4]> = statement
            .query_map([table, column], |row| {
                Ok([
                    sql_text(row.get_ref(0)?),
                    sql_text(row.get_ref(1)?),
                    sql_text(row.get_ref(2)?),
                    sql_text(row.get_ref(3)?),
                ])
            })?
            .collect::<rusqlite::Result<_>>()?;
        // gdal's EstablishFeatureDefn leaves the geometry unknown unless exactly one row describes it
        let [[srid, Some(geometry_type), Some(coord_dimension), format]] = rows.as_slice() else {
            return Ok(UNKNOWN_METADATA);
        };
        let (ogr_type, format) = match self.layout {
            Layout::OgrStyle => {
                let mut ogr_type = ogr_type_from_code(i64::from(ogr_integer(geometry_type)));
                ogr_type.z |= ogr_integer(coord_dimension) > 2;
                (ogr_type, geometry_format(format.as_deref()))
            }
            Layout::Spatialite3 => {
                let mut ogr_type = ogr_type_from_ogc_name(geometry_type);
                match coord_dimension.as_str() {
                    "XYZ" | "3" => ogr_type.z = true,
                    "XYM" => ogr_type.m = true,
                    "XYZM" => (ogr_type.z, ogr_type.m) = (true, true),
                    _ => {}
                }
                (ogr_type, GeometryFormat::Spatialite)
            }
            _ => (
                spatialite4_type(ogr_integer(geometry_type)),
                GeometryFormat::Spatialite,
            ),
        };
        let srid = srid.as_deref().map_or(0, ogr_integer);
        Ok(GeometryMetadata {
            format,
            ogr_type,
            crs: self.spatial_reference(i64::from(srid))?,
        })
    }

    fn spatial_reference_columns(&self) -> rusqlite::Result<HashSet<String>> {
        let mut statement = self
            .connection
            .prepare("SELECT name FROM pragma_table_info('spatial_ref_sys')")?;
        let names = statement.query_map([], |row| row.get::<_, String>(0))?;
        names
            .map(|name| name.map(|name| name.to_lowercase()))
            .collect()
    }

    fn spatial_reference(&self, srid: i64) -> rusqlite::Result<Option<Crs>> {
        // gdal's OGRSQLiteDataSource::FetchSRS, no crs where an import fails
        if srid <= 0 {
            return Ok(None);
        }
        let columns = self.spatial_reference_columns()?;
        if columns.contains("srtext") {
            let srtext: Option<Option<String>> = self
                .connection
                .query_row(
                    "SELECT srtext FROM spatial_ref_sys WHERE srid = ?1 LIMIT 2",
                    [srid],
                    |row| Ok(sql_text(row.get_ref(0)?)),
                )
                .optional()?;
            return Ok(srtext.flatten().and_then(|wkt| crs_from_wkt(&wkt)));
        }
        // gdal reads spatialite 4 and ogr style references from srtext only
        let has_spatialite3_columns = ["proj4text", "auth_name", "auth_srid"]
            .iter()
            .all(|column| columns.contains(*column));
        if self.layout != Layout::Spatialite3 || !has_spatialite3_columns {
            return Ok(None);
        }
        let wkt_column = match columns.contains("srs_wkt") {
            true => "srs_wkt",
            false => "NULL",
        };
        let row: Option<[Option<String>; 4]> = self
            .connection
            .query_row(
                &format!(
                    "SELECT proj4text, auth_name, auth_srid, {wkt_column} FROM spatial_ref_sys \
                     WHERE srid = ?1 LIMIT 2"
                ),
                [srid],
                |row| {
                    Ok([
                        sql_text(row.get_ref(0)?),
                        sql_text(row.get_ref(1)?),
                        sql_text(row.get_ref(2)?),
                        sql_text(row.get_ref(3)?),
                    ])
                },
            )
            .optional()?;
        let Some([proj4text, auth_name, auth_srid, wkt]) = row else {
            return Ok(None);
        };
        let epsg = auth_name
            .filter(|name| name.eq_ignore_ascii_case("EPSG"))
            .and_then(|_| u32::try_from(auth_srid.as_deref().map_or(0, ogr_integer)).ok())
            .and_then(|code| Crs::from_code_or_replacement(CrsCode::Epsg(code)).ok());
        Ok(epsg
            .or_else(|| wkt.and_then(|wkt| crs_from_wkt(&wkt)))
            .or_else(|| {
                let proj4 = iso19111::Crs::from_proj_string(&proj4text?).ok()?;
                Crs::from_projicio(&proj4).ok()
            }))
    }

    fn table_declared_types(&self, name: &str) -> rusqlite::Result<HashMap<String, String>> {
        let mut statement = self
            .connection
            .prepare("SELECT name, type FROM pragma_table_info(?1)")?;
        let rows = statement.query_map([name], |row| {
            Ok((sql_text(row.get_ref(0)?), sql_text(row.get_ref(1)?)))
        })?;
        let mut types = HashMap::new();
        for row in rows {
            if let (Some(column), Some(declared)) = row? {
                types.insert(column, declared);
            }
        }
        Ok(types)
    }

    fn create_table_sql(&self, name: &str) -> rusqlite::Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT sql FROM sqlite_master WHERE type='table' AND name=?1",
                [name],
                |row| Ok(sql_text(row.get_ref(0)?)),
            )
            .optional()
            .map(Option::flatten)
    }

    fn layer_schema(&self, query: &LayerQuery) -> std::result::Result<Schema, String> {
        let sql_error = |e: rusqlite::Error| e.to_string();
        let table = quoted(query.name);
        let without_rowid = || {
            self.connection
                .prepare(&format!("SELECT * FROM {table} LIMIT 1"))
                .map_err(sql_error)
        };
        let (mut statement, has_rowid) = match &query.rowid {
            Some(rowid) => match self
                .connection
                .prepare(&format!("SELECT {rowid}, * FROM {table} LIMIT 1"))
            {
                Ok(statement) => (statement, true),
                // gdal reads a table WITHOUT ROWID with no fid column
                Err(e) if rowid == "_rowid_" && e.to_string().contains("_rowid_") => {
                    (without_rowid()?, false)
                }
                Err(e) => return Err(e.to_string()),
            },
            None => (without_rowid()?, false),
        };
        let names: Vec<String> = statement.column_names().map(str::to_string).collect();
        let mut rows = statement.query([]).map_err(sql_error)?;
        let first_row: Vec<StorageClass> = match rows.next().map_err(sql_error)? {
            Some(row) => (0..names.len())
                .map(|index| row.get_ref(index).map(StorageClass::of))
                .collect::<rusqlite::Result<_>>()
                .map_err(sql_error)?,
            None => vec![StorageClass::Null; names.len()],
        };
        drop(rows);
        let fid_column = has_rowid.then(|| names[0].clone());
        let declared_types = self.table_declared_types(query.name).map_err(sql_error)?;
        let mut schema = Schema {
            has_rowid,
            geometry: None,
            fields: Vec::new(),
        };
        let mut seen_fields: HashSet<&str> = HashSet::new();
        for (index, name) in names.iter().enumerate() {
            let lower = name.to_lowercase();
            // gdal's BuildFeatureDefn
            let skipped = seen_fields.contains(name.as_str())
                || name.eq_ignore_ascii_case("OGR_NATIVE_DATA")
                || name.eq_ignore_ascii_case("OGR_NATIVE_MEDIA_TYPE")
                || fid_column
                    .as_ref()
                    .is_some_and(|fid| fid.eq_ignore_ascii_case(name));
            if skipped {
                continue;
            }
            let geometry = GeometryColumn {
                name: name.clone(),
                index,
            };
            if query.geometry_columns.contains(&lower) {
                // gdal reads every geometry column of a table, geoplumb the first
                schema.geometry.get_or_insert(geometry);
                continue;
            }
            let field =
                match declared_column(name, index, first_row[index], declared_types.get(name)) {
                    DeclaredColumn::Field(field) => field,
                    DeclaredColumn::Geometry => {
                        schema.geometry.get_or_insert(geometry);
                        continue;
                    }
                };
            if name.eq_ignore_ascii_case("_rowid_") || name.eq_ignore_ascii_case("OGC_FID") {
                continue;
            }
            seen_fields.insert(name);
            schema.fields.push(field);
        }
        if let Some(sql) = self.create_table_sql(query.name).map_err(sql_error)? {
            refine_from_create_table(&mut schema.fields, &sql);
        }
        Ok(schema)
    }

    fn read_features(
        &self,
        query: &LayerQuery,
        schema: Schema,
        geometry: Option<GeometryMetadata>,
    ) -> std::result::Result<OgrLayer, String> {
        let sql_error = |e: rusqlite::Error| e.to_string();
        let table = quoted(query.name);
        let sql = match (&query.rowid, schema.has_rowid) {
            (Some(rowid), true) => format!("SELECT {rowid}, * FROM {table}"),
            _ => format!("SELECT * FROM {table}"),
        };
        let mut decoder = geometry.as_ref().map(|metadata| GeometryDecoder {
            format: metadata.format,
            tried_as_spatialite: false,
        });
        let mut statement = self.connection.prepare(&sql).map_err(sql_error)?;
        let mut rows = statement.query([]).map_err(sql_error)?;
        let mut features = Vec::new();
        while let Some(row) = rows.next().map_err(sql_error)? {
            let geometry = match (&schema.geometry, &mut decoder) {
                (Some(column), Some(decoder)) => {
                    decoder.decode(row.get_ref(column.index).map_err(sql_error)?)
                }
                _ => None,
            };
            let mut properties = HashMap::new();
            for field in &schema.fields {
                if field.kind == FieldKind::Binary {
                    continue;
                }
                let value = row.get_ref(field.index).map_err(sql_error)?;
                properties.insert(
                    field.name.clone(),
                    self.field_value(field, value).map_err(sql_error)?,
                );
            }
            let id = match schema.has_rowid {
                true => {
                    let fid = sqlite_integer(row.get_ref(0).map_err(sql_error)?);
                    u64::try_from(fid).map_err(|_| format!("the row id {fid} is negative"))?
                }
                // gdal's OGRSQLiteLayer counts the rows of a table or view without a fid column from 0
                false => features.len() as u64,
            };
            features.push(Feature {
                id: Some(id.into()),
                geometry,
                properties,
            });
        }
        Ok(OgrLayer {
            extent: geometries_extent(
                features
                    .iter()
                    .filter_map(|feature| feature.geometry.as_ref()),
            ),
            ogr_geometry_type: geometry
                .as_ref()
                .map_or("None", |metadata| metadata.ogr_type.ogr_name()),
            ogr_field_types: schema
                .fields
                .iter()
                .map(|field| (field.name.clone(), field.ogr_name()))
                .collect(),
            collection: FeatureCollection { features },
            crs: geometry.and_then(|metadata| metadata.crs),
        })
    }

    fn real_as_text(&self, value: f64) -> rusqlite::Result<String> {
        // sqlite3_column_text renders a real as sqlite's own cast to text does
        self.connection
            .prepare_cached("SELECT CAST(?1 AS TEXT)")?
            .query_row([value], |row| row.get(0))
    }

    fn julian_day_text(&self, value: f64) -> rusqlite::Result<Option<String>> {
        self.connection
            .prepare_cached("SELECT strftime('%Y-%m-%d %H:%M:%S', ?1)")?
            .query_row([value], |row| row.get(0))
    }

    fn value_text(&self, value: ValueRef) -> rusqlite::Result<String> {
        // sqlite3_column_text
        Ok(match value {
            ValueRef::Null => String::new(),
            ValueRef::Integer(value) => value.to_string(),
            ValueRef::Real(value) => self.real_as_text(value)?,
            ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
                String::from_utf8_lossy(bytes).into_owned()
            }
        })
    }

    fn field_value(&self, field: &Field, value: ValueRef) -> rusqlite::Result<Value> {
        // gdal's OGRSQLiteLayer::GetNextRawFeature, a text value in a numeric field parsed as ogr's SetField parses it
        if value == ValueRef::Null {
            return Ok(Value::Null);
        }
        let text = |value: ValueRef| self.value_text(value);
        Ok(match field.kind {
            FieldKind::Integer if field.subtype == FieldSubtype::Boolean => {
                Value::Bool(match value {
                    ValueRef::Text(_) => boolean_from_text(&text(value)?),
                    other => sqlite_integer(other) != 0,
                })
            }
            FieldKind::Integer => Value::from(match value {
                ValueRef::Text(_) => int16_clamped(ogr_integer(&text(value)?), field.subtype),
                other => int32_field_value(sqlite_integer(other), field.subtype),
            }),
            FieldKind::Integer64 => Value::from(match value {
                ValueRef::Text(_) => gdal_atoll(&text(value)?),
                other => sqlite_integer(other),
            }),
            FieldKind::Real => json_real(match value {
                ValueRef::Integer(value) => value as f64,
                ValueRef::Real(value) => value,
                other => gdal_atof(&text(other)?),
            }),
            FieldKind::String if field.compressed => {
                // gdal inflates a _deflate column and reads it as plain text where that fails
                let bytes = match value {
                    ValueRef::Text(bytes) | ValueRef::Blob(bytes) => bytes.to_vec(),
                    other => text(other)?.into_bytes(),
                };
                let mut inflated = String::new();
                match ZlibDecoder::new(bytes.as_slice()).read_to_string(&mut inflated) {
                    Ok(_) => Value::String(inflated),
                    Err(_) => Value::String(String::from_utf8_lossy(&bytes).into_owned()),
                }
            }
            FieldKind::String => Value::String(text(value)?),
            FieldKind::Date | FieldKind::Time | FieldKind::DateTime => {
                let date_text = match value {
                    ValueRef::Text(_) => Some(text(value)?),
                    ValueRef::Real(value) => self.julian_day_text(value)?,
                    _ => None,
                };
                date_text
                    .and_then(|date_text| ogr_parse_date(&date_text))
                    .map_or(Value::Null, |date| {
                        Value::String(date.iso_text(field.kind.date_kind()))
                    })
            }
            FieldKind::IntegerList => ogr_list_from_text(ListKind::Integer, &text(value)?),
            FieldKind::Integer64List => ogr_list_from_text(ListKind::Integer64, &text(value)?),
            FieldKind::RealList => ogr_list_from_text(ListKind::Real, &text(value)?),
            FieldKind::StringList => ogr_list_from_text(ListKind::String, &text(value)?),
            FieldKind::Binary => unreachable!("binary fields are left out of the properties"),
        })
    }
}

fn quoted(identifier: &str) -> String {
    format!("\"{}\"", identifier.replace('"', "\"\""))
}

fn crs_from_wkt(wkt: &str) -> Option<Crs> {
    let parsed = iso19111::Crs::from_wkt(wkt).ok()?;
    Crs::from_projicio(&parsed).ok()
}

struct LayerQuery<'a> {
    name: &'a str,
    rowid: Option<String>,
    geometry_columns: &'a [String],
}

struct GeometryColumn {
    name: String,
    index: usize,
}

struct Schema {
    has_rowid: bool,
    geometry: Option<GeometryColumn>,
    fields: Vec<Field>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StorageClass {
    Null,
    Integer { fits_int32: bool },
    Real,
    Text,
    Blob,
}

impl StorageClass {
    fn of(value: ValueRef) -> StorageClass {
        match value {
            ValueRef::Null => StorageClass::Null,
            ValueRef::Integer(value) => StorageClass::Integer {
                fits_int32: i32::try_from(value).is_ok(),
            },
            ValueRef::Real(_) => StorageClass::Real,
            ValueRef::Text(_) => StorageClass::Text,
            ValueRef::Blob(_) => StorageClass::Blob,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldKind {
    Integer,
    Integer64,
    Real,
    String,
    Binary,
    Date,
    Time,
    DateTime,
    IntegerList,
    Integer64List,
    RealList,
    StringList,
}

impl FieldKind {
    fn date_kind(self) -> DateKind {
        match self {
            FieldKind::Date => DateKind::Date,
            FieldKind::Time => DateKind::Time,
            _ => DateKind::DateTime,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldSubtype {
    None,
    Boolean,
    Int16,
    Float32,
}

struct Field {
    name: String,
    index: usize,
    kind: FieldKind,
    subtype: FieldSubtype,
    compressed: bool,
}

impl Field {
    fn ogr_name(&self) -> &'static str {
        match (self.kind, self.subtype) {
            (FieldKind::Integer, FieldSubtype::Boolean) => "Integer(Boolean)",
            (FieldKind::Integer, FieldSubtype::Int16) => "Integer(Int16)",
            (FieldKind::Real, FieldSubtype::Float32) => "Real(Float32)",
            (FieldKind::Integer, _) => "Integer",
            (FieldKind::Integer64, _) => "Integer64",
            (FieldKind::Real, _) => "Real",
            (FieldKind::String, _) => "String",
            (FieldKind::Binary, _) => "Binary",
            (FieldKind::Date, _) => "Date",
            (FieldKind::Time, _) => "Time",
            (FieldKind::DateTime, _) => "DateTime",
            (FieldKind::IntegerList, _) => "IntegerList",
            (FieldKind::Integer64List, _) => "Integer64List",
            (FieldKind::RealList, _) => "RealList",
            (FieldKind::StringList, _) => "StringList",
        }
    }

    fn set_kind(&mut self, kind: FieldKind) {
        // ogr's SetType drops a subtype the new type cannot carry
        let compatible = match self.subtype {
            FieldSubtype::None => true,
            FieldSubtype::Boolean | FieldSubtype::Int16 => {
                matches!(kind, FieldKind::Integer | FieldKind::IntegerList)
            }
            FieldSubtype::Float32 => matches!(kind, FieldKind::Real | FieldKind::RealList),
        };
        if !compatible {
            self.subtype = FieldSubtype::None;
        }
        self.kind = kind;
    }
}

fn strip_domain_name(declared: &str) -> String {
    // gdal's SQLite driver writes a field domain's name in hex between these markers in the declared type
    let Some((before, rest)) = declared.split_once("_BEGIN_DOMAIN_NAME_") else {
        return declared.to_string();
    };
    match rest.split_once("_END_DOMAIN_NAME") {
        Some((_, after)) => format!("{before}{after}"),
        None => declared.to_string(),
    }
}

fn starts_with_ignore_case(text: &str, prefix: &str) -> bool {
    text.get(..prefix.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(prefix))
}

enum DeclaredColumn {
    Field(Field),
    Geometry,
}

fn declared_column(
    name: &str,
    index: usize,
    storage: StorageClass,
    declared: Option<&String>,
) -> DeclaredColumn {
    // gdal's BuildFeatureDefn types a field by its first row's storage class, then by its declared type
    let mut field = Field {
        name: name.to_string(),
        index,
        kind: match storage {
            StorageClass::Integer { fits_int32: true } => FieldKind::Integer,
            StorageClass::Integer { fits_int32: false } => FieldKind::Integer64,
            StorageClass::Real => FieldKind::Real,
            StorageClass::Blob => FieldKind::Binary,
            StorageClass::Null | StorageClass::Text => FieldKind::String,
        },
        subtype: FieldSubtype::None,
        compressed: false,
    };
    let Some(declared) = declared else {
        return DeclaredColumn::Field(field);
    };
    let declared = strip_domain_name(declared);
    let declared = declared.as_str();
    let is = |name: &str| declared.eq_ignore_ascii_case(name);
    let starts = |prefix: &str| starts_with_ignore_case(declared, prefix);
    let date_storage = matches!(
        storage,
        StorageClass::Text | StorageClass::Real | StorageClass::Null
    );
    if is("INTEGER_BOOLEAN") || is("BOOLEAN") {
        field.set_kind(FieldKind::Integer);
        field.subtype = FieldSubtype::Boolean;
    } else if is("INTEGER_INT16") {
        field.set_kind(FieldKind::Integer);
        field.subtype = FieldSubtype::Int16;
    } else if is("INTEGER_OR_TEXT") {
        field.set_kind(FieldKind::String);
    } else if is("JSONINTEGERLIST") {
        field.set_kind(FieldKind::IntegerList);
    } else if is("JSONINTEGER64LIST") {
        field.set_kind(FieldKind::Integer64List);
    } else if is("JSONREALLIST") {
        field.set_kind(FieldKind::RealList);
    } else if is("JSONSTRINGLIST") {
        field.set_kind(FieldKind::StringList);
    } else if is("BIGINT") || is("INT8") || is("UNSIGNED BIG INT") {
        field.set_kind(FieldKind::Integer64);
    } else if starts("INTEGER")
        || ["INT", "TINYINT", "SMALLINT", "MEDIUMINT", "INT2"]
            .iter()
            .any(|name| is(name))
    {
        field.set_kind(FieldKind::Integer);
    } else if is("FLOAT_FLOAT32") {
        field.set_kind(FieldKind::Real);
        field.subtype = FieldSubtype::Float32;
    } else if [
        "FLOAT",
        "DECIMAL",
        "REAL",
        "DOUBLE",
        "DOUBLE PRECISION",
        "NUMERIC",
    ]
    .iter()
    .any(|name| is(name))
    {
        field.set_kind(FieldKind::Real);
    } else if starts("BLOB") {
        // gdal reads a column declared BLOB_<type>_<dimension>... as a geometry, the type its OGRSQLiteExecuteSQL writes
        let is_geometry = declared
            .get(5..)
            .is_some_and(|rest| declared.as_bytes()[4] == b'_' && rest.contains('_'));
        if is_geometry {
            return DeclaredColumn::Geometry;
        }
        field.set_kind(FieldKind::Binary);
    } else if is("TEXT")
        || [
            "VARCHAR",
            "CHARACTER",
            "VARYING CHARACTER",
            "NCHAR",
            "NATIVE CHARACTER",
            "NVARCHAR",
        ]
        .iter()
        .any(|prefix| starts(prefix))
        || is("CLOB")
    {
        field.set_kind(FieldKind::String);
        field.compressed = declared.contains("_deflate");
    } else if (is("TIMESTAMP") || is("DATETIME")) && date_storage {
        field.set_kind(FieldKind::DateTime);
    } else if is("DATE") && date_storage {
        field.set_kind(FieldKind::Date);
    } else if is("TIME") && date_storage {
        field.set_kind(FieldKind::Time);
    }
    DeclaredColumn::Field(field)
}

fn refine_from_create_table(fields: &mut [Field], create_table: &str) {
    // gdal's EstablishFeatureDefn reads STRICT and the CHECK constraints its own CreateField writes
    let strict = create_table.rfind(')').is_some_and(|end| {
        create_table[end + 1..]
            .to_ascii_uppercase()
            .contains("STRICT")
    });
    for field in fields {
        let check = |condition: &str| {
            let quoted_name = field.name.replace('"', "\"\"");
            create_table.contains(&format!("CHECK (\"{quoted_name}\" {condition})"))
        };
        match field.kind {
            FieldKind::Integer => {
                // gdal reads an integer in a STRICT table as 64 bit unless a check bounds it to 32
                let int32 = check("BETWEEN -2147483648 AND 2147483647");
                let int64 = check("BETWEEN -9223372036854775808 AND 9223372036854775807");
                if strict {
                    field.set_kind(FieldKind::Integer64);
                }
                if int32 {
                    field.set_kind(FieldKind::Integer);
                } else if int64 {
                    field.set_kind(FieldKind::Integer64);
                }
            }
            FieldKind::String => {
                if check(
                    "LIKE '[0-9][0-9][0-9][0-9]-[0-1][0-9]-[0-3][0-9]T[0-2][0-9]:[0-5][0-9]:[0-6][0-9]*'",
                ) {
                    field.set_kind(FieldKind::DateTime);
                } else if check("LIKE '[0-9][0-9][0-9][0-9]-[0-1][0-9]-[0-3][0-9]T'") {
                    field.set_kind(FieldKind::Date);
                } else if check("LIKE '[0-2][0-9]:[0-5][0-9]:[0-6][0-9]*'") {
                    field.set_kind(FieldKind::Time);
                }
            }
            _ => {}
        }
    }
}

fn sqlite_integer(value: ValueRef) -> i64 {
    // sqlite3_column_int64, which truncates a real and saturates outside the 64 bit range
    match value {
        ValueRef::Null => 0,
        ValueRef::Integer(value) => value,
        ValueRef::Real(value) => value as i64,
        ValueRef::Text(bytes) | ValueRef::Blob(bytes) => {
            gdal_atoll(&String::from_utf8_lossy(bytes))
        }
    }
}

fn int16_clamped(value: i32, subtype: FieldSubtype) -> i32 {
    // ogr's OGRFeatureGetIntegerValue
    match subtype {
        FieldSubtype::Int16 => value.clamp(i32::from(i16::MIN), i32::from(i16::MAX)),
        _ => value,
    }
}

fn int32_field_value(value: i64, subtype: FieldSubtype) -> i32 {
    // gdal sets a value outside the 32 bit range through SetField, which clamps it
    match i32::try_from(value) {
        Ok(value) => value,
        Err(_) => int16_clamped(
            value.clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32,
            subtype,
        ),
    }
}

fn boolean_from_text(text: &str) -> bool {
    // ogr's SetField from text on a boolean field
    let is = |word: &str| text.eq_ignore_ascii_case(word);
    if text == "1" || is("true") || is("on") || is("yes") {
        return true;
    }
    if text == "0" || is("false") || is("off") || is("no") {
        return false;
    }
    gdal_value_type(text) != TextValueType::String
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GeometryFormat {
    Wkt,
    Wkb,
    Fgf,
    Spatialite,
    Unknown,
}

fn geometry_format(name: Option<&str>) -> GeometryFormat {
    // gdal's GetGeomFormat
    let formats = [
        ("WKT", GeometryFormat::Wkt),
        ("WKB", GeometryFormat::Wkb),
        ("FGF", GeometryFormat::Fgf),
        ("SpatiaLite", GeometryFormat::Spatialite),
    ];
    name.and_then(|name| {
        formats
            .into_iter()
            .find(|(format, _)| name.eq_ignore_ascii_case(format))
    })
    .map_or(GeometryFormat::Unknown, |(_, format)| format)
}

struct GeometryMetadata {
    format: GeometryFormat,
    ogr_type: OgrType,
    crs: Option<Crs>,
}

const UNKNOWN_TYPE: OgrType = OgrType {
    flat: OgrFlatType::Geometry,
    z: false,
    m: false,
};

const UNKNOWN_METADATA: GeometryMetadata = GeometryMetadata {
    format: GeometryFormat::Unknown,
    ogr_type: UNKNOWN_TYPE,
    crs: None,
};

const FLAT_TYPES: [OgrFlatType; 8] = [
    OgrFlatType::Geometry,
    OgrFlatType::Point,
    OgrFlatType::LineString,
    OgrFlatType::Polygon,
    OgrFlatType::MultiPoint,
    OgrFlatType::MultiLineString,
    OgrFlatType::MultiPolygon,
    OgrFlatType::GeometryCollection,
];

fn ogr_type_from_code(code: i64) -> OgrType {
    // ogr's wkb geometry codes, 1000, 2000 and 3000 above the flat code for z, m and zm, or the 2.5d bit for z
    let z_bit = code & 0x8000_0000 != 0;
    let iso = code & 0x7FFF_FFFF;
    let dimensions = iso / 1000;
    let Some(&flat) = usize::try_from(iso % 1000)
        .ok()
        .and_then(|flat| FLAT_TYPES.get(flat))
        .filter(|_| dimensions <= 3)
    else {
        return UNKNOWN_TYPE;
    };
    OgrType {
        flat,
        z: z_bit || matches!(dimensions, 1 | 3),
        m: matches!(dimensions, 2 | 3),
    }
}

fn spatialite4_type(code: i32) -> OgrType {
    // gdal's EstablishFeatureDefn takes 0 to 7 and the same codes 1000, 2000 and 3000 higher
    match code {
        0..=7 | 1000..=1007 | 2000..=2007 | 3000..=3007 => ogr_type_from_code(i64::from(code)),
        _ => UNKNOWN_TYPE,
    }
}

fn ogr_type_from_ogc_name(name: &str) -> OgrType {
    // ogr's OGRFromOGCGeomType, a trailing M for m and a Z before it or last for z
    let mut characters = name.chars().rev();
    let last = characters.next();
    let m = matches!(last, Some('m' | 'M'));
    let z_character = match m {
        true => characters.next().or(last),
        false => last,
    };
    let z = matches!(z_character, Some('z' | 'Z'));
    let flat = [
        ("POINT", OgrFlatType::Point),
        ("LINESTRING", OgrFlatType::LineString),
        ("POLYGON", OgrFlatType::Polygon),
        ("MULTIPOINT", OgrFlatType::MultiPoint),
        ("MULTILINESTRING", OgrFlatType::MultiLineString),
        ("MULTIPOLYGON", OgrFlatType::MultiPolygon),
        ("GEOMETRYCOLLECTION", OgrFlatType::GeometryCollection),
    ]
    .into_iter()
    .find(|(prefix, _)| starts_with_ignore_case(name, prefix))
    .map_or(OgrFlatType::Geometry, |(_, flat)| flat);
    OgrType { flat, z, m }
}

struct GeometryDecoder {
    format: GeometryFormat,
    tried_as_spatialite: bool,
}

impl GeometryDecoder {
    fn decode(&mut self, value: ValueRef) -> Option<FeatureGeometry> {
        // gdal's GetNextRawFeature leaves the geometry empty where a value does not decode
        match (self.format, value) {
            (GeometryFormat::Wkt, ValueRef::Text(text)) => {
                read_wkt(&String::from_utf8_lossy(text)).ok()
            }
            (GeometryFormat::Wkb, ValueRef::Blob(bytes)) => {
                // gdal tries the first blob of a wkb column as spatialite, and reads the column as spatialite if it is
                if !self.tried_as_spatialite {
                    self.tried_as_spatialite = true;
                    if let Ok(geometry) = read_spatialite(bytes) {
                        self.format = GeometryFormat::Spatialite;
                        return Some(geometry);
                    }
                }
                read_wkb(bytes).ok()
            }
            (GeometryFormat::Spatialite, ValueRef::Blob(bytes)) => read_spatialite(bytes).ok(),
            (GeometryFormat::Fgf, ValueRef::Blob(bytes)) => read_fgf(bytes).ok().flatten(),
            (GeometryFormat::Unknown, ValueRef::Blob(bytes)) => {
                if let Ok(geometry) = read_spatialite(bytes) {
                    self.format = GeometryFormat::Spatialite;
                    return Some(geometry);
                }
                let geometry = read_wkb(bytes).ok()?;
                self.format = GeometryFormat::Wkb;
                Some(geometry)
            }
            _ => None,
        }
    }
}

// spatialite blobs have a 39 byte header and an end marker around the geometry
const SPATIALITE_HEADER_LENGTH: usize = 39;
const SPATIALITE_MINIMUM_LENGTH: usize = 44;
const SPATIALITE_MBR_END: u8 = 0x7C;
const SPATIALITE_END: u8 = 0xFE;
const SPATIALITE_MEMBER_START: u8 = 0x69;
// spatialite adds this to the class of a geometry whose lines and rings store float deltas
const SPATIALITE_COMPRESSED: i32 = 1_000_000;
// gdal's createFromSpatialiteInternal and createFromFgfInternal give up past this many nested collections
const MAXIMUM_DEPTH: usize = 32;

fn read_spatialite(bytes: &[u8]) -> std::result::Result<FeatureGeometry, String> {
    // gdal's QuickCheckForSpatialiteGeometryValidity and ImportSpatiaLiteGeometry
    let valid = bytes.len() >= SPATIALITE_MINIMUM_LENGTH
        && bytes[0] == 0
        && bytes[1] <= 1
        && bytes[38] == SPATIALITE_MBR_END
        && bytes[bytes.len() - 1] == SPATIALITE_END;
    if !valid {
        return Err("not a spatialite blob".to_string());
    }
    let mut blob = BlobReader {
        bytes: &bytes[SPATIALITE_HEADER_LENGTH..],
        position: 0,
        little_endian: bytes[1] == 1,
    };
    let geometry = blob.spatialite_geometry(0)?;
    // gdal's OGR2SQLITE_ExportGeometry writes a curve's wkb after the end marker of its linear spatialite blob
    let rest = &bytes[SPATIALITE_HEADER_LENGTH + blob.position..];
    if rest.len() > 1 && rest[0] == SPATIALITE_END {
        return read_wkb(&rest[1..rest.len() - 1]).map_err(|e| e.to_string());
    }
    Ok(geometry)
}

fn read_fgf(bytes: &[u8]) -> std::result::Result<Option<FeatureGeometry>, String> {
    // gdal's createFromFgfInternal, fgf being little endian throughout
    let mut blob = BlobReader {
        bytes,
        position: 0,
        little_endian: true,
    };
    blob.fgf_geometry(0)
}

fn stored_polygon(mut rings: Vec<Ring>) -> FeatureGeometry {
    if rings.is_empty() {
        return FeatureGeometry::GeometryCollection(Vec::new());
    }
    // gdal's spatialite and fgf imports keep rings in their stored order, the first as the shell
    let shell = rings.remove(0);
    FeatureGeometry::Polygon(Polygon::new(shell, rings))
}

fn collection(
    kind: i32,
    members: Vec<FeatureGeometry>,
) -> std::result::Result<FeatureGeometry, String> {
    // ogr's addGeometryDirectly fails on a member of another type
    let member_error = |collection: &str| format!("a {collection} holds another geometry");
    Ok(match kind {
        4 => FeatureGeometry::MultiPoint(MultiPoint::new(
            members
                .into_iter()
                .map(|member| match member {
                    FeatureGeometry::Point(point) => Ok(point),
                    _ => Err(member_error("multipoint")),
                })
                .collect::<std::result::Result<_, _>>()?,
        )),
        5 => FeatureGeometry::MultiLineString(MultiLineString::new(
            members
                .into_iter()
                .map(|member| match member {
                    FeatureGeometry::LineString(line) => Ok(line),
                    _ => Err(member_error("multilinestring")),
                })
                .collect::<std::result::Result<_, _>>()?,
        )),
        6 => FeatureGeometry::MultiPolygon(MultiPolygon::new(
            members
                .into_iter()
                .filter_map(|member| match member {
                    FeatureGeometry::Polygon(polygon) => Some(Ok(polygon)),
                    FeatureGeometry::GeometryCollection(members) if members.is_empty() => None,
                    _ => Some(Err(member_error("multipolygon"))),
                })
                .collect::<std::result::Result<_, _>>()?,
        )),
        _ => FeatureGeometry::GeometryCollection(members),
    })
}

struct BlobReader<'a> {
    bytes: &'a [u8],
    position: usize,
    little_endian: bool,
}

#[derive(Clone, Copy)]
struct SpatialiteClass {
    kind: i32,
    z: bool,
    m: bool,
    compressed: bool,
}

impl SpatialiteClass {
    fn parse(code: i32) -> Option<SpatialiteClass> {
        let compressed = code >= SPATIALITE_COMPRESSED;
        let plain = match compressed {
            true => code - SPATIALITE_COMPRESSED,
            false => code,
        };
        let (dimensions, kind) = (plain / 1000, plain % 1000);
        // gdal reads no compressed point and no compressed multipoint
        let known = plain >= 0
            && dimensions <= 3
            && (1..=7).contains(&kind)
            && !(compressed && matches!(kind, 1 | 4));
        known.then_some(SpatialiteClass {
            kind,
            z: matches!(dimensions, 1 | 3),
            m: matches!(dimensions, 2 | 3),
            compressed,
        })
    }

    fn extra_ordinates(self) -> usize {
        usize::from(self.z) + usize::from(self.m)
    }

    fn smallest_point_bytes(self) -> usize {
        match self.compressed {
            // spatialite stores a compressed point's x, y and z as float deltas and its m as a double
            true => 4 * (2 + usize::from(self.z)) + 8 * usize::from(self.m),
            false => 8 * (2 + self.extra_ordinates()),
        }
    }
}

impl BlobReader<'_> {
    fn take<const N: usize>(&mut self) -> std::result::Result<[u8; N], String> {
        let bytes = self
            .bytes
            .get(self.position..self.position + N)
            .ok_or("ends early")?;
        self.position += N;
        Ok(bytes.try_into().expect("the slice is N bytes"))
    }

    fn int(&mut self) -> std::result::Result<i32, String> {
        let bytes = self.take::<4>()?;
        Ok(match self.little_endian {
            true => i32::from_le_bytes(bytes),
            false => i32::from_be_bytes(bytes),
        })
    }

    fn double(&mut self) -> std::result::Result<f64, String> {
        let bytes = self.take::<8>()?;
        Ok(match self.little_endian {
            true => f64::from_le_bytes(bytes),
            false => f64::from_be_bytes(bytes),
        })
    }

    fn float(&mut self) -> std::result::Result<f32, String> {
        let bytes = self.take::<4>()?;
        Ok(match self.little_endian {
            true => f32::from_le_bytes(bytes),
            false => f32::from_be_bytes(bytes),
        })
    }

    fn count(&mut self, smallest_item_bytes: usize) -> std::result::Result<usize, String> {
        // gdal refuses a count whose smallest items cannot fit in the bytes left
        let count = usize::try_from(self.int()?).map_err(|_| "negative count")?;
        let left = self.bytes.len() - self.position;
        match count.checked_mul(smallest_item_bytes) {
            Some(bytes) if bytes <= left => Ok(count),
            _ => Err(format!("count {count} exceeds the blob")),
        }
    }

    fn point(&mut self, extra_ordinates: usize) -> std::result::Result<Coord, String> {
        let coord = Coord::new(self.double()?, self.double()?);
        for _ in 0..extra_ordinates {
            self.double()?;
        }
        Ok(coord)
    }

    fn spatialite_coords(
        &mut self,
        class: SpatialiteClass,
    ) -> std::result::Result<Vec<Coord>, String> {
        let count = self.count(class.smallest_point_bytes())?;
        let mut coords = Vec::with_capacity(count);
        for index in 0..count {
            let is_end = index == 0 || index + 1 == count;
            if !class.compressed || is_end {
                coords.push(self.point(class.extra_ordinates())?);
                continue;
            }
            let previous = coords[index - 1];
            let dx = self.float()?;
            let dy = self.float()?;
            if class.z {
                self.float()?;
            }
            if class.m {
                self.double()?;
            }
            coords.push(Coord::new(
                f64::from(dx) + previous.x,
                f64::from(dy) + previous.y,
            ));
        }
        Ok(coords)
    }

    fn spatialite_geometry(
        &mut self,
        depth: usize,
    ) -> std::result::Result<FeatureGeometry, String> {
        if depth == MAXIMUM_DEPTH {
            return Err("collections nest too deep".to_string());
        }
        let code = self.int()?;
        let class = SpatialiteClass::parse(code).ok_or(format!("unknown class {code}"))?;
        match class.kind {
            1 => Ok(FeatureGeometry::Point(Point(
                self.point(class.extra_ordinates())?,
            ))),
            2 => Ok(FeatureGeometry::LineString(LineString::new(
                self.spatialite_coords(class)?,
            ))),
            3 => {
                let ring_count = self.count(4)?;
                let rings = (0..ring_count)
                    .map(|_| self.spatialite_coords(class).map(Ring::new))
                    .collect::<std::result::Result<_, _>>()?;
                Ok(stored_polygon(rings))
            }
            kind => {
                // each member is at least its start byte, its class and a count or two ordinates
                let count = self.count(9)?;
                let members = (0..count)
                    .map(|_| {
                        if self.take::<1>()? != [SPATIALITE_MEMBER_START] {
                            return Err("a collection member lacks its start byte".to_string());
                        }
                        self.spatialite_geometry(depth + 1)
                    })
                    .collect::<std::result::Result<_, _>>()?;
                collection(kind, members)
            }
        }
    }

    fn fgf_coords(&mut self, extra_ordinates: usize) -> std::result::Result<Vec<Coord>, String> {
        let count = self.count(8 * (2 + extra_ordinates))?;
        (0..count).map(|_| self.point(extra_ordinates)).collect()
    }

    fn fgf_geometry(
        &mut self,
        depth: usize,
    ) -> std::result::Result<Option<FeatureGeometry>, String> {
        if depth == MAXIMUM_DEPTH {
            return Err("collections nest too deep".to_string());
        }
        let kind = self.int()?;
        // fgf writes a dimension word after the type of a point, line or polygon, bit 0 for z and bit 1 for m
        let extra_ordinates = match kind {
            1..=3 => match self.int()? {
                dimensions @ 0..=3 => {
                    usize::from(dimensions & 1 != 0) + usize::from(dimensions & 2 != 0)
                }
                dimensions => return Err(format!("unknown fgf dimensions {dimensions}")),
            },
            _ => 0,
        };
        Ok(Some(match kind {
            0 => return Ok(None),
            1 => FeatureGeometry::Point(Point(self.point(extra_ordinates)?)),
            2 => FeatureGeometry::LineString(LineString::new(self.fgf_coords(extra_ordinates)?)),
            3 => {
                let ring_count = self.count(4)?;
                let rings = (0..ring_count)
                    .map(|_| self.fgf_coords(extra_ordinates).map(Ring::new))
                    .collect::<std::result::Result<_, _>>()?;
                stored_polygon(rings)
            }
            4..=7 => {
                let count = self.count(4)?;
                // gdal leaves out a member of fgf type 0, which has no geometry
                let members = (0..count)
                    .map(|_| self.fgf_geometry(depth + 1))
                    .collect::<std::result::Result<Vec<_>, _>>()?
                    .into_iter()
                    .flatten()
                    .collect();
                collection(kind, members)?
            }
            kind => return Err(format!("unknown fgf type {kind}")),
        }))
    }
}
