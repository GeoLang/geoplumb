mod curves;
mod domains;
mod geopackage;
mod items;
mod relationships;
mod shape;
mod spatial_reference;
mod table;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use projicio_core::Coord3d;
use projicio_core::iso19111::{self, WktDialect, WktLayout};
use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection};

use self::items::{parse_definition, read_items, table_definition, table_info};
use self::spatial_reference::{definition_spatial_reference, wkt_spatial_reference};
use self::table::{RowValue, Table, table_path};
use super::vector::{OgrLayer, VecSrc};
use crate::caps::Crs;
use crate::error::{Error, Result};
use crate::window::Bbox;

pub use self::domains::{
    CodedValue, DomainFieldType, DomainKind, FieldDomain, MergePolicy, RangeBound, RangeDateTime,
    SplitPolicy,
};
pub use self::geopackage::{WrittenTable, write_filegdb_geopackage};
pub use self::items::CatalogItem;
pub use self::relationships::{Cardinality, RelatedTableType, Relationship, RelationshipType};
pub use self::shape::{Geometry, Position, Shape, ShapeEnvelope};
pub use self::table::{FieldKind, RasterStorage};

impl VecSrc {
    pub fn from_filegdb(path: &Path, layer: Option<&str>, crs: Option<Crs>) -> Result<Self> {
        let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let layer = match layer {
            Some(layer) => layer.to_string(),
            None => only_layer(path)?,
        };
        let read = read_filegdb_layer(path, &layer)?;
        let crs = match (crs, read.crs) {
            (Some(crs), _) | (None, Some(crs)) => crs,
            (None, None) => {
                return Err(named(format!(
                    "layer {layer} has an unknown coordinate system, pass a crs"
                )));
            }
        };
        VecSrc::new(read.collection, crs)
    }
}

fn only_layer(path: &Path) -> Result<String> {
    let mut layers = filegdb_layers(path)?;
    match layers.len() {
        1 => Ok(layers.remove(0)),
        _ => Err(Error::Source(format!(
            "{}: the geodatabase holds the layers {}, name one with layer",
            path.display(),
            layers.join(", ")
        ))),
    }
}

pub fn filegdb_layers(path: &Path) -> Result<Vec<String>> {
    Ok(Geodatabase::open(path)?.layers())
}

pub fn read_filegdb_layer(path: &Path, layer: &str) -> Result<OgrLayer> {
    let table = Geodatabase::open(path)?.table(layer)?;
    let in_layer =
        |message: String| Error::Source(format!("{} layer {layer}: {message}", path.display()));
    let mut features = Vec::with_capacity(table.row_count());
    for row in table.rows() {
        let row = row?;
        let geometry = match row.shape {
            Some(shape) => shape::feature_geometry(shape)
                .map_err(|e| in_layer(format!("feature {}: {e}", row.object_id)))?,
            None => None,
        };
        let properties: HashMap<String, Value> = table
            .fields
            .iter()
            .zip(row.values)
            .filter(|(field, _)| field.ogr_type() != "Binary")
            .map(|(field, value)| (field.name.clone(), value.json()))
            .collect();
        features.push(Feature {
            id: Some(row.object_id.into()),
            geometry,
            properties,
        });
    }
    let ogr_geometry_type = match &table.geometry {
        None => "None",
        Some(geometry) => match geometry.kind {
            Some("Point") => "Point",
            Some("Multi Point") => "MultiPoint",
            Some("Multi Line String") => "MultiLineString",
            Some("Multi Polygon") => "MultiPolygon",
            other => {
                return Err(in_layer(format!(
                    "layer geometry type {} is not read",
                    other.unwrap_or("unknown")
                )));
            }
        },
    };
    let ogr_field_types = table
        .fields
        .iter()
        .map(|field| (field.name.clone(), field.ogr_type()))
        .collect();
    let (crs, extent) = match table.geometry {
        Some(geometry) => (geometry.crs, geometry.extent),
        None => (None, None),
    };
    Ok(OgrLayer {
        collection: FeatureCollection { features },
        crs,
        ogr_geometry_type,
        ogr_field_types,
        extent,
    })
}

fn private_layer_name(name: &str) -> bool {
    // gdal's OpenFileGDB IsPrivateLayerName hides the GDB_ system tables and the VAT_ raster attribute tables
    let prefix = name.get(..4).map(str::to_ascii_lowercase);
    matches!(prefix.as_deref(), Some("gdb_" | "vat_"))
}

fn catalog(path: &Path) -> std::result::Result<Vec<(String, u64)>, String> {
    // filegdb's GDB_SystemCatalog lists every table, and the table in row n is the file a<n in hex>
    let table = Table::open(path, 1)?;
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

pub struct Geodatabase {
    path: PathBuf,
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
    pub spatial_reference: Option<iso19111::Crs>,
    pub crs: Option<Crs>,
    pub extent: Option<Bbox>,
    pub resolution: CoordinateResolution,
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct CoordinateResolution {
    pub xy: Option<f64>,
    pub z: Option<f64>,
    pub m: Option<f64>,
}

pub(crate) fn ogc_camel_name(ogr_name: &str) -> String {
    // gdal's OGRToOGCGeomType in camel case is the OGR type name without spaces, with TIN as Tin
    match ogr_name {
        "TIN" => "Tin".to_string(),
        name => name.replace(' ', ""),
    }
}

impl GeometryDefinition {
    pub fn ogc_name(&self) -> String {
        let suffix = match (self.has_z, self.has_m) {
            (false, false) => "",
            (true, false) => "Z",
            (false, true) => "M",
            (true, true) => "ZM",
        };
        let name = self.kind.map_or("Geometry".to_string(), ogc_camel_name);
        format!("{name}{suffix}")
    }

    pub fn ogr_name(&self) -> String {
        format!(
            "{}{}",
            shape::dimension_prefix(self.has_z, self.has_m),
            self.kind.unwrap_or("Unknown (any)")
        )
    }

    pub fn crs_name(&self) -> Option<&str> {
        self.spatial_reference.as_ref().map(iso19111::Crs::name)
    }

    pub fn wkt2(&self) -> Result<Option<String>> {
        let Some(spatial_reference) = &self.spatial_reference else {
            return Ok(None);
        };
        let wkt = spatial_reference
            .to_wkt(WktDialect::Wkt2_2019, WktLayout::SingleLine)
            .map_err(|e| Error::Crs(format!("{}: {e}", self.name)))?;
        Ok(Some(wkt))
    }
}

pub struct ShapeTransform {
    transform: projicio_core::Transform,
}

impl ShapeTransform {
    pub fn new(from: &Crs, to: &Crs) -> Result<ShapeTransform> {
        let transform =
            projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
                .map_err(|e| Error::Projection(format!("{from} to {to}: {e}")))?;
        Ok(ShapeTransform { transform })
    }

    pub fn apply(&self, shape: &Shape) -> Result<Shape> {
        let mut moved = shape.clone();
        let mut failure = None;
        moved.map_positions(|position| {
            if failure.is_some() {
                return;
            }
            match self
                .transform
                .convert(Coord3d::new(position.x, position.y, 0.0))
            {
                Ok(converted) => (position.x, position.y) = (converted.x, converted.y),
                Err(e) => failure = Some(e),
            }
        });
        match failure {
            Some(e) => Err(Error::Projection(e.to_string())),
            None => Ok(moved),
        }
    }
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
    fn json(self) -> Value {
        match self {
            FieldValue::Null => Value::Null,
            FieldValue::Integer(number) => Value::from(number),
            FieldValue::Real(number) => Value::from(number),
            FieldValue::Text(text)
            | FieldValue::Date(text)
            | FieldValue::Time(text)
            | FieldValue::DateTime(text) => Value::from(text),
            FieldValue::Binary(_) => unreachable!("read_filegdb_layer leaves out binary fields"),
        }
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

impl Geodatabase {
    pub fn open(path: &Path) -> Result<Geodatabase> {
        let named = |message: String| Error::Source(format!("{}: {message}", path.display()));
        let catalog = catalog(path).map_err(named)?;
        // gdal's OpenFileGDB reads version 9 geodatabases, which lack GDB_Items, from the catalog alone
        let items = match catalog.iter().find(|(name, _)| name == "GDB_Items") {
            Some(&(_, items_number)) => read_items(path, items_number).map_err(named)?,
            None => Vec::new(),
        };
        Ok(Geodatabase {
            path: path.to_path_buf(),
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
        .find(|(_, extension)| table_path(&self.path, table_number, extension).is_file())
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
    ) -> Result<Option<iso19111::Crs>> {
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
        let document = parse_definition(dataset)
            .map_err(|e| Error::Source(format!("{}: {e}", self.path.display())))?;
        let Some(info) = document.as_ref().and_then(|document| {
            document
                .children
                .iter()
                .find(|child| child.name == "DEFeatureDataset")
        }) else {
            return Ok(None);
        };
        definition_spatial_reference(info)
    }

    fn listed(&self, all_tables: bool) -> Vec<String> {
        // gdal's OpenFileGDB lists the GDB_Items feature classes and tables first, then the other catalogued tables by name
        let has_table =
            |table_number: u64| table_path(&self.path, table_number, "gdbtable").is_file();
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

    pub fn layer_definition(&self, name: &str) -> Option<&str> {
        self.table_item(name)?.definition.as_deref()
    }

    pub fn layer_metadata(&self, name: &str) -> Option<&str> {
        self.table_item(name)?.documentation.as_deref()
    }

    pub fn table(&self, name: &str) -> Result<FileGdbTable> {
        let named = |message: String| Error::Source(format!("{}: {message}", self.path.display()));
        let table_number = self
            .table_number(name)
            .ok_or_else(|| named(format!("the geodatabase has no layer {name}")))?;
        let table_file = table_path(&self.path, table_number, "gdbtable");
        let in_layer = |message: String| {
            Error::Source(format!(
                "{} layer {name} ({}): {message}",
                self.path.display(),
                table_file.display()
            ))
        };
        if let Some(compression) = self.compressed(table_number) {
            return Err(in_layer(format!(
                "the layer is stored in Esri's {compression}, which gdal's OpenFileGDB driver does not read either"
            )));
        }
        let table = Table::open(&self.path, table_number).map_err(in_layer)?;
        let item = self.table_item(name);
        let document = match item {
            Some(item) => parse_definition(item).map_err(named)?,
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
                let spatial_reference = match (item, info) {
                    // gdal's OpenFileGDB gives a table in a feature dataset the dataset's crs
                    (Some(item), Some(info)) => {
                        match self.feature_dataset_spatial_reference(item)? {
                            Some(dataset_reference) => Some(dataset_reference),
                            None => definition_spatial_reference(info)?,
                        }
                    }
                    // esri writes a class id in braces for UnknownCoordinateSystem
                    _ => Some(grid.wkt.as_str())
                        .filter(|wkt| !wkt.is_empty() && !wkt.starts_with('{'))
                        .map(wkt_spatial_reference)
                        .transpose()?,
                };
                let crs = spatial_reference
                    .as_ref()
                    .map(Crs::from_identified)
                    .transpose()
                    .map_err(|e| in_layer(e.to_string()))?;
                // gdal's OpenFileGDB GetExtent takes the geometry field's stored extent, NaN when it has none
                let extent = Some(grid.extent)
                    .filter(|extent| !table.rows.is_empty() && !extent[0].is_nan())
                    .map(|[min_x, min_y, max_x, max_y]| Bbox::new(min_x, min_y, max_x, max_y));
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
                    spatial_reference,
                    crs,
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
            time_in_utc: definition
                .as_ref()
                .is_some_and(|definition| definition.time_in_utc),
            table,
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

impl FileGdbTable {
    pub fn row_count(&self) -> usize {
        self.table.rows.len()
    }

    pub fn rows(&self) -> impl Iterator<Item = Result<Row>> + '_ {
        self.table.rows.iter().map(|&(object_id, offset)| {
            self.row(offset)
                .map_err(|e| Error::Source(format!("layer {} feature {object_id}: {e}", self.name)))
                .map(|(values, shape)| Row {
                    object_id,
                    values,
                    shape,
                })
        })
    }

    fn row(&self, offset: u64) -> std::result::Result<(Vec<FieldValue>, Option<Shape>), String> {
        let stored = self.table.row_values(offset)?;
        let mut values = Vec::with_capacity(self.fields.len());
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
