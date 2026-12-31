mod geopackage;
mod spatial_reference;

use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use geoplumb_filegdb::{TableRows, dimension_prefix, feature_geometry};
use projicio_core::Coord3d;
use projicio_core::iso19111::{self, WktDialect, WktLayout};
use serde_json::Value;
use topoi_core::geojson::{Feature, FeatureCollection};

use self::spatial_reference::spatial_reference;
use super::vector::{OgrLayer, VecSrc};
use crate::caps::Crs;
use crate::error::{Error, Result};
use crate::window::Bbox;

pub use self::geopackage::{WrittenTable, write_filegdb_geopackage};
pub use geoplumb_filegdb::{
    Cardinality, CatalogItem, CodedValue, CoordinateResolution, DomainFieldType, DomainKind,
    FieldDefinition, FieldDomain, FieldKind, FieldValue, Geometry, MergePolicy, Position,
    RangeBound, RangeDateTime, RasterStorage, RelatedTableType, Relationship, RelationshipType,
    Row, Shape, ShapeEnvelope, SplitPolicy,
};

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
            Some(shape) => feature_geometry(shape)
                .map_err(|e| in_layer(format!("feature {}: {e}", row.object_id)))?,
            None => None,
        };
        let properties: HashMap<String, Value> = table
            .fields
            .iter()
            .zip(row.values)
            .filter(|(field, _)| field.ogr_type() != "Binary")
            .filter_map(|(field, value)| Some((field.name.clone(), value.json()?)))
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

pub struct Geodatabase {
    path: PathBuf,
    stored: geoplumb_filegdb::Geodatabase<PathBuf>,
}

impl Deref for Geodatabase {
    type Target = geoplumb_filegdb::Geodatabase<PathBuf>;

    fn deref(&self) -> &Self::Target {
        &self.stored
    }
}

fn in_geodatabase(path: &Path, error: impl std::fmt::Display) -> Error {
    Error::Source(format!("{}: {error}", path.display()))
}

impl Geodatabase {
    pub fn open(path: &Path) -> Result<Geodatabase> {
        let stored = geoplumb_filegdb::Geodatabase::open(path.to_path_buf())
            .map_err(|e| in_geodatabase(path, e))?;
        Ok(Geodatabase {
            path: path.to_path_buf(),
            stored,
        })
    }

    pub fn table(&self, name: &str) -> Result<FileGdbTable> {
        let table = self
            .stored
            .table(name)
            .map_err(|e| in_geodatabase(&self.path, e))?;
        let geometry = table
            .geometry
            .map(geometry_definition)
            .transpose()
            .map_err(|e| in_geodatabase(&self.path, format!("layer {name}: {e}")))?;
        Ok(FileGdbTable {
            name: table.name,
            fields: table.fields,
            geometry,
            stored_rows: table.rows,
        })
    }
}

fn geometry_definition(stored: geoplumb_filegdb::GeometryDefinition) -> Result<GeometryDefinition> {
    let mut resolved = None;
    for candidate in &stored.spatial_reference_candidates {
        resolved = spatial_reference(candidate)?;
        if resolved.is_some() {
            break;
        }
    }
    let crs = resolved.as_ref().map(Crs::from_identified).transpose()?;
    Ok(GeometryDefinition {
        name: stored.name,
        kind: stored.kind,
        has_z: stored.has_z,
        has_m: stored.has_m,
        nullable: stored.nullable,
        spatial_reference: resolved,
        crs,
        extent: stored
            .extent
            .map(|[min_x, min_y, max_x, max_y]| Bbox::new(min_x, min_y, max_x, max_y)),
        resolution: stored.resolution,
    })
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
            dimension_prefix(self.has_z, self.has_m),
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

pub struct FileGdbTable {
    pub name: String,
    pub fields: Vec<FieldDefinition>,
    pub geometry: Option<GeometryDefinition>,
    stored_rows: TableRows,
}

impl FileGdbTable {
    pub fn row_count(&self) -> usize {
        self.stored_rows.count()
    }

    pub fn rows(&self) -> impl Iterator<Item = Result<Row>> + '_ {
        self.stored_rows.iter().map(|row| Ok(row?))
    }
}
