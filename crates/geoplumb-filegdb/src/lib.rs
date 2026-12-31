mod curves;
mod domains;
mod items;
pub mod numbers;
pub mod organize_polygons;
mod relationships;
mod shape;
mod spatial_reference;
mod table;
pub mod xml;

use std::path::PathBuf;

use serde_json::Value;

use self::items::{parse_definition, read_items, table_definition, table_info};
use self::spatial_reference::definition_spatial_reference;
use self::table::{RowValue, Table, table_file_name};

pub use self::domains::{
    CodedValue, DomainFieldType, DomainKind, FieldDomain, MergePolicy, RangeBound, RangeDateTime,
    SplitPolicy,
};
pub use self::items::CatalogItem;
pub use self::relationships::{Cardinality, RelatedTableType, Relationship, RelationshipType};
pub use self::shape::{
    Geometry, Position, Shape, ShapeEnvelope, dimension_prefix, feature_geometry,
};
pub use self::spatial_reference::{LARGEST_EPSG_CODE, StoredSpatialReference};
pub use self::table::{FieldKind, RasterStorage, civil_from_days};

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct Error(pub String);

pub type Result<T> = std::result::Result<T, Error>;

pub trait GeodatabaseFiles {
    fn read(&self, name: &str) -> std::result::Result<Vec<u8>, String>;
    fn contains(&self, name: &str) -> bool;
}

impl GeodatabaseFiles for PathBuf {
    fn read(&self, name: &str) -> std::result::Result<Vec<u8>, String> {
        std::fs::read(self.join(name)).map_err(|e| e.to_string())
    }

    fn contains(&self, name: &str) -> bool {
        self.join(name).is_file()
    }
}

fn private_layer_name(name: &str) -> bool {
    // gdal's OpenFileGDB IsPrivateLayerName hides the GDB_ system tables and the VAT_ raster attribute tables
    let prefix = name.get(..4).map(str::to_ascii_lowercase);
    matches!(prefix.as_deref(), Some("gdb_" | "vat_"))
}

fn catalog(files: &impl GeodatabaseFiles) -> std::result::Result<Vec<(String, u64)>, String> {
    // filegdb's GDB_SystemCatalog lists every table, and the table in row n is the file a<n in hex>
    let table = Table::open(files, 1)?;
    let name_field = table.field_index("Name", FieldKind::String)?;
    let mut names = Vec::new();
    for &(object_id, offset) in &table.rows {
        let values = table.row_values(offset)?;
        if let Some(RowValue::Text(name)) = values.into_iter().nth(name_field) {
            names.push((name, object_id));
        }
    }
    Ok(names)
}

pub struct Geodatabase<Files> {
    files: Files,
    catalog: Vec<(String, u64)>,
    items: Vec<CatalogItem>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FieldDefinition {
    pub name: String,
    pub alias: Option<String>,
    pub kind: FieldKind,
    pub nullable: bool,
    pub width: Option<u32>,
    pub domain: Option<String>,
}

impl FieldDefinition {
    pub fn ogr_type(&self) -> &'static str {
        self.kind
            .ogr_type()
            .expect("the object id and geometry fields are not field definitions")
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct GeometryDefinition {
    pub name: String,
    pub kind: Option<&'static str>,
    pub has_z: bool,
    pub has_m: bool,
    pub nullable: bool,
    pub spatial_reference_candidates: Vec<StoredSpatialReference>,
    pub extent: Option<[f64; 4]>,
    pub resolution: CoordinateResolution,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CoordinateResolution {
    pub xy: Option<f64>,
    pub z: Option<f64>,
    pub m: Option<f64>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum FieldValue {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Date(String),
    Time(String),
    DateTime(String),
    Binary(Vec<u8>),
}

impl FieldValue {
    pub fn json(self) -> Option<Value> {
        Some(match self {
            FieldValue::Null => Value::Null,
            FieldValue::Integer(number) => Value::from(number),
            FieldValue::Real(number) => Value::from(number),
            FieldValue::Text(text)
            | FieldValue::Date(text)
            | FieldValue::Time(text)
            | FieldValue::DateTime(text) => Value::from(text),
            FieldValue::Binary(_) => return None,
        })
    }
}

pub struct Row {
    pub object_id: u64,
    pub values: Vec<FieldValue>,
    pub shape: Option<Shape>,
}

pub struct FileGdbTable {
    pub name: String,
    pub fields: Vec<FieldDefinition>,
    pub geometry: Option<GeometryDefinition>,
    pub rows: TableRows,
}

pub struct TableRows {
    table_name: String,
    table: Table,
    time_in_utc: bool,
}

fn layer_kind(esri_shape_type: &str) -> Option<&'static str> {
    // gdal's GetGeometryTypeFromESRI, a multipatch being unknown until its features say otherwise
    match esri_shape_type {
        "esriGeometryPoint" => Some("Point"),
        "esriGeometryMultipoint" => Some("Multi Point"),
        "esriGeometryLine" | "esriGeometryPolyline" => Some("Multi Line String"),
        "esriGeometryPolygon" => Some("Multi Polygon"),
        _ => None,
    }
}

fn header_kind(layer_geometry_type: u8) -> Option<&'static str> {
    match layer_geometry_type {
        1 => Some("Point"),
        2 => Some("Multi Point"),
        3 => Some("Multi Line String"),
        4 => Some("Multi Polygon"),
        _ => None,
    }
}

const MULTIPATCH_LAYER: u8 = 9;

impl<Files: GeodatabaseFiles> Geodatabase<Files> {
    pub fn open(files: Files) -> Result<Geodatabase<Files>> {
        let catalog = catalog(&files).map_err(Error)?;
        // gdal's OpenFileGDB reads version 9 geodatabases, which lack GDB_Items, from the catalog alone
        let items = match catalog.iter().find(|(name, _)| name == "GDB_Items") {
            Some(&(_, items_number)) => read_items(&files, items_number).map_err(Error)?,
            None => Vec::new(),
        };
        Ok(Geodatabase {
            files,
            catalog,
            items,
        })
    }

    pub fn items(&self) -> &[CatalogItem] {
        &self.items
    }

    fn table_number(&self, name: &str) -> Option<u64> {
        self.catalog
            .iter()
            .find(|(catalogued, _)| catalogued == name)
            .map(|&(_, table_number)| table_number)
    }

    fn compressed(&self, table_number: u64) -> Option<&'static str> {
        [
            ("Compressed Data Format", "gdbtable.cdf"),
            ("Smart Data Compression", "gdbtable.sdc"),
        ]
        .into_iter()
        .find(|(_, extension)| {
            self.files
                .contains(&table_file_name(table_number, extension))
        })
        .map(|(compression, _)| compression)
    }

    fn table_item(&self, name: &str) -> Option<&CatalogItem> {
        self.items.iter().find(|item| {
            item.name == name
                && item.definition.as_deref().is_some_and(|definition| {
                    definition.contains("DEFeatureClassInfo") || definition.contains("DETableInfo")
                })
        })
    }

    fn feature_dataset_spatial_reference(
        &self,
        item: &CatalogItem,
    ) -> Result<Option<StoredSpatialReference>> {
        // gdal's OpenFileGDB finds a table's feature dataset at the parent of its GDB_Items path
        let Some(parent_path) = item
            .path
            .rfind('\\')
            .filter(|&at| at != 0)
            .map(|at| &item.path[..at])
        else {
            return Ok(None);
        };
        let Some(dataset) = self.items.iter().find(|candidate| {
            candidate.path == parent_path
                && candidate
                    .definition
                    .as_deref()
                    .is_some_and(|definition| definition.contains("DEFeatureDataset"))
        }) else {
            return Ok(None);
        };
        let document = parse_definition(dataset).map_err(Error)?;
        let Some(info) = document.as_ref().and_then(|document| {
            document
                .children
                .iter()
                .find(|child| child.name == "DEFeatureDataset")
        }) else {
            return Ok(None);
        };
        Ok(definition_spatial_reference(info))
    }

    fn listed(&self, all_tables: bool) -> Vec<String> {
        // gdal's OpenFileGDB lists the GDB_Items feature classes and tables first, then the other catalogued tables by name
        let has_table = |table_number: u64| {
            self.files
                .contains(&table_file_name(table_number, "gdbtable"))
        };
        let mut remaining: Vec<(&str, u64)> = self
            .catalog
            .iter()
            .map(|(name, table_number)| (name.as_str(), *table_number))
            .collect();
        let mut listed = Vec::new();
        for item in &self.items {
            let Some(definition) = &item.definition else {
                continue;
            };
            if !definition.contains("DEFeatureClassInfo") && !definition.contains("DETableInfo") {
                continue;
            }
            let Some(position) = remaining.iter().position(|(name, _)| *name == item.name) else {
                continue;
            };
            let (name, table_number) = remaining.remove(position);
            if has_table(table_number) {
                listed.push(name.to_string());
            }
        }
        // gdal's OpenFileGDB leaves out the tables behind a raster dataset
        let raster_tables: Vec<String> = self
            .items
            .iter()
            .filter(|item| {
                item.definition
                    .as_deref()
                    .is_some_and(|definition| definition.contains("DERasterDataset"))
            })
            .flat_map(|item| {
                ["", "fras_ras_", "fras_aux_", "fras_bnd_", "fras_blk_"]
                    .map(|prefix| format!("{prefix}{}", item.name))
            })
            .collect();
        remaining.sort_by(|a, b| a.0.cmp(b.0));
        listed.extend(
            remaining
                .into_iter()
                .filter(|(name, table_number)| {
                    (all_tables || !private_layer_name(name))
                        && !raster_tables.iter().any(|raster| raster == name)
                        && has_table(*table_number)
                })
                .map(|(name, _)| name.to_string()),
        );
        listed
    }

    pub fn layers(&self) -> Vec<String> {
        self.listed(false)
    }

    pub fn all_tables(&self) -> Vec<String> {
        self.listed(true)
    }

    pub fn table_file(&self, name: &str) -> Option<String> {
        self.table_number(name)
            .map(|table_number| table_file_name(table_number, "gdbtable"))
    }

    pub fn is_table_without_geometry(&self, name: &str) -> bool {
        self.layer_definition(name)
            .is_some_and(|definition| !definition.contains("DEFeatureClassInfo"))
    }

    pub fn layer_definition(&self, name: &str) -> Option<&str> {
        self.table_item(name)?.definition.as_deref()
    }

    pub fn layer_metadata(&self, name: &str) -> Option<&str> {
        self.table_item(name)?.documentation.as_deref()
    }

    pub fn table(&self, name: &str) -> Result<FileGdbTable> {
        let table_number = self
            .table_number(name)
            .ok_or_else(|| Error(format!("the geodatabase has no layer {name}")))?;
        let table_file = table_file_name(table_number, "gdbtable");
        let in_layer = |message: String| Error(format!("layer {name} ({table_file}): {message}"));
        if let Some(compression) = self.compressed(table_number) {
            return Err(in_layer(format!(
                "the layer is stored in Esri's {compression}, which gdal's OpenFileGDB driver does not read either"
            )));
        }
        let table = Table::open(&self.files, table_number).map_err(in_layer)?;
        let item = self.table_item(name);
        let document = match item {
            Some(item) => parse_definition(item).map_err(Error)?,
            None => None,
        };
        let info = document.as_ref().and_then(table_info);
        let definition = info.map(table_definition);
        let domain_of = |field: &str| {
            definition.as_ref().and_then(|definition| {
                definition
                    .field_domains
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(field))
                    .map(|(_, domain)| domain.clone())
            })
        };
        let fields = table
            .fields
            .iter()
            .filter(|field| field.kind.ogr_type().is_some())
            .map(|field| FieldDefinition {
                name: field.name.clone(),
                alias: (!field.alias.is_empty()).then(|| field.alias.clone()),
                kind: field.kind,
                nullable: field.nullable,
                // gdal's OpenFileGDB reports no width at 65536, which esri writes for unlimited strings
                width: (field.kind == FieldKind::String && (1..65536).contains(&field.width))
                    .then_some(field.width),
                domain: domain_of(&field.name),
            })
            .collect();
        let geometry_field = table
            .fields
            .iter()
            .find(|field| field.kind == FieldKind::Geometry);
        let geometry = match (geometry_field, &table.geometry) {
            (Some(field), Some(grid)) => {
                let spatial_reference_candidates = match (item, info) {
                    // gdal's OpenFileGDB gives a table in a feature dataset the dataset's crs
                    (Some(item), Some(info)) => self
                        .feature_dataset_spatial_reference(item)?
                        .into_iter()
                        .chain(definition_spatial_reference(info))
                        .collect(),
                    _ => StoredSpatialReference::from_wkt(&grid.wkt)
                        .into_iter()
                        .collect(),
                };
                // gdal's OpenFileGDB GetExtent takes the geometry field's stored extent, NaN when it has none
                let extent = Some(grid.extent)
                    .filter(|extent| !table.rows.is_empty() && !extent[0].is_nan());
                let (kind, has_z, has_m, resolution) = match &definition {
                    Some(definition) => (
                        definition.shape_type.as_deref().and_then(layer_kind),
                        definition.has_z,
                        definition.has_m,
                        definition.resolution,
                    ),
                    // gdal's OpenFileGDB reads the resolution only from the GDB_Items definition
                    None => (
                        header_kind(table.layer_geometry_type),
                        table.layer_has_z,
                        table.layer_has_m,
                        CoordinateResolution::default(),
                    ),
                };
                let mut geometry = GeometryDefinition {
                    name: field.name.clone(),
                    kind,
                    has_z,
                    has_m,
                    nullable: field.nullable,
                    spatial_reference_candidates,
                    extent,
                    resolution,
                };
                if table.layer_geometry_type == MULTIPATCH_LAYER {
                    let detected = multipatch_kind(&table).map_err(in_layer)?;
                    geometry.kind = detected;
                    geometry.has_z |= detected.is_some();
                }
                Some(geometry)
            }
            _ => None,
        };
        Ok(FileGdbTable {
            name: name.to_string(),
            fields,
            geometry,
            rows: TableRows {
                table_name: name.to_string(),
                time_in_utc: definition
                    .as_ref()
                    .is_some_and(|definition| definition.time_in_utc),
                table,
            },
        })
    }
}

fn unwrapped_ogr_name(geometry: &Geometry) -> &'static str {
    // gdal's GetAsGeometry gives a lone polygon, line or curve before OpenFileGDB wraps it in a multi geometry
    match geometry {
        Geometry::MultiPolygon(polygons) if polygons.len() == 1 => "Polygon",
        Geometry::MultiLineString(lines) if lines.len() == 1 => "Line String",
        Geometry::MultiSurface(members) | Geometry::MultiCurve(members) if members.len() == 1 => {
            members[0].ogr_name()
        }
        other => other.ogr_name(),
    }
}

fn multipatch_kind(table: &Table) -> std::result::Result<Option<&'static str>, String> {
    // gdal's TryToDetectMultiPatchKind names the layer after its first and last features when the two agree
    let shape_of = |offset: u64| -> std::result::Result<Option<&'static str>, String> {
        let values = table.row_values(offset)?;
        let grid = table
            .geometry
            .as_ref()
            .expect("a multipatch table has a geometry field");
        for (field, value) in table.fields.iter().zip(values) {
            if let (FieldKind::Geometry, RowValue::Bytes(bytes)) = (field.kind, value) {
                return Ok(
                    shape::decode(&bytes, grid)?.map(|shape| unwrapped_ogr_name(&shape.geometry))
                );
            }
        }
        Ok(None)
    };
    let (Some(&(_, first)), Some(&(_, last))) = (table.rows.first(), table.rows.last()) else {
        return Ok(None);
    };
    let Some(first_kind) = shape_of(first)? else {
        return Ok(None);
    };
    if table.rows.len() == 1 {
        return Ok(None);
    }
    match shape_of(last)? {
        None => Ok(Some(first_kind)),
        Some(last_kind) if last_kind == first_kind => Ok(Some(first_kind)),
        Some(_) => Ok(None),
    }
}

impl TableRows {
    pub fn count(&self) -> usize {
        self.table.rows.len()
    }

    pub fn object_id_field(&self) -> Option<&str> {
        self.table
            .fields
            .iter()
            .find(|field| field.kind == FieldKind::ObjectId)
            .map(|field| field.name.as_str())
    }

    pub fn read(&self, index: usize) -> Result<Row> {
        let (object_id, offset) = self.table.rows[index];
        let (values, shape) = self.row(offset).map_err(|e| {
            Error(format!(
                "layer {} feature {object_id}: {e}",
                self.table_name
            ))
        })?;
        Ok(Row {
            object_id,
            values,
            shape,
        })
    }

    pub fn iter(&self) -> impl Iterator<Item = Result<Row>> + '_ {
        (0..self.count()).map(|index| self.read(index))
    }

    fn row(&self, offset: u64) -> std::result::Result<(Vec<FieldValue>, Option<Shape>), String> {
        let stored = self.table.row_values(offset)?;
        let mut values = Vec::with_capacity(self.table.fields.len());
        let mut shape = None;
        for (field, value) in self.table.fields.iter().zip(stored) {
            match (field.kind, value) {
                (FieldKind::ObjectId, _) => {}
                (FieldKind::Geometry, RowValue::Bytes(bytes)) => {
                    let grid = self
                        .table
                        .geometry
                        .as_ref()
                        .expect("Table::open keeps the geometry field's grid");
                    shape = shape::decode(&bytes, grid)?;
                }
                (FieldKind::Geometry, _) => {}
                (_, RowValue::Null) => values.push(FieldValue::Null),
                (_, RowValue::Integer(number)) => values.push(FieldValue::Integer(number)),
                (_, RowValue::Real(number)) => values.push(FieldValue::Real(number)),
                (_, RowValue::Bytes(bytes)) => values.push(FieldValue::Binary(bytes)),
                (FieldKind::Date, RowValue::Text(text)) => values.push(FieldValue::Date(text)),
                (FieldKind::Time, RowValue::Text(text)) => values.push(FieldValue::Time(text)),
                // gdal's OpenFileGDB marks datetimes of a table with IsTimeInUTC as utc
                (FieldKind::DateTime, RowValue::Text(text)) if self.time_in_utc => {
                    values.push(FieldValue::DateTime(format!("{text}+00:00")))
                }
                (FieldKind::DateTime | FieldKind::DateTimeWithOffset, RowValue::Text(text)) => {
                    values.push(FieldValue::DateTime(text))
                }
                (_, RowValue::Text(text)) => values.push(FieldValue::Text(text)),
            }
        }
        Ok((values, shape))
    }
}
