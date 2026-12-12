use std::path::Path;

use rusqlite::types::Value as Sql;

use super::{FieldDefinition, FieldKind, FieldValue, FileGdbTable, Geodatabase, RasterStorage};
use crate::elements::gpkg::{
    Column, GeometryColumn, GeometryValue, TableDefinition, TableRow, ogc_type_name, write_table,
};
use crate::error::{Error, Result};

pub struct WrittenTable {
    pub name: String,
    pub feature_count: u64,
}

fn column_type(field: &FieldDefinition) -> String {
    // gdal's GPkgFieldFromOGR, given the field types OpenFileGDB reads
    match field.kind {
        FieldKind::Int16 => "SMALLINT",
        FieldKind::Int32 | FieldKind::Raster(RasterStorage::Managed) => "MEDIUMINT",
        FieldKind::Int64 => "INTEGER",
        FieldKind::Float32 => "FLOAT",
        FieldKind::Float64 => "REAL",
        FieldKind::String => {
            return match field.width {
                Some(width) => format!("TEXT({width})"),
                None => "TEXT".to_string(),
            };
        }
        FieldKind::Guid
        | FieldKind::GlobalId
        | FieldKind::Xml
        | FieldKind::Time
        | FieldKind::Raster(RasterStorage::External) => "TEXT",
        FieldKind::Binary | FieldKind::Raster(RasterStorage::Inline) => "BLOB",
        FieldKind::Date => "DATE",
        FieldKind::DateTime | FieldKind::DateTimeWithOffset => "DATETIME",
        FieldKind::ObjectId | FieldKind::Geometry => {
            unreachable!("FileGdbTable fields leave out the object id and geometry")
        }
    }
    .to_string()
}

fn sql_value(value: FieldValue) -> Sql {
    match value {
        FieldValue::Null => Sql::Null,
        FieldValue::Integer(number) => Sql::Integer(number),
        FieldValue::Real(number) => Sql::Real(number),
        FieldValue::Text(text) | FieldValue::Date(text) | FieldValue::Time(text) => Sql::Text(text),
        // gdal's GeoPackage driver writes a utc datetime with a Z suffix
        FieldValue::DateTime(text) => Sql::Text(match text.strip_suffix("+00:00") {
            Some(local) => format!("{local}Z"),
            None => text,
        }),
        FieldValue::Binary(bytes) => Sql::Blob(bytes),
    }
}

fn write_table_of(table: &FileGdbTable, path: &Path) -> Result<u64> {
    let object_id_field = table
        .table
        .fields
        .iter()
        .find(|field| field.kind == FieldKind::ObjectId)
        .ok_or_else(|| Error::Source(format!("layer {} has no object id field", table.name)))?;
    let geometry_type_name = table.geometry.as_ref().map(|geometry| {
        geometry
            .kind
            .map_or_else(|| "GEOMETRY".to_string(), ogc_type_name)
    });
    let definition = TableDefinition {
        name: &table.name,
        fid_column: &object_id_field.name,
        geometry: table
            .geometry
            .as_ref()
            .zip(geometry_type_name.as_deref())
            .map(|(geometry, type_name)| GeometryColumn {
                name: &geometry.name,
                type_name,
                has_z: geometry.has_z,
                has_m: geometry.has_m,
                not_null: !geometry.nullable,
                crs: geometry.spatial_reference.as_ref(),
                resolution: geometry.resolution,
            }),
        columns: table
            .fields
            .iter()
            .map(|field| Column {
                name: field.name.clone(),
                sql_type: column_type(field),
                not_null: !field.nullable,
            })
            .collect(),
    };
    let rows = table.rows().map(|row| {
        let row = row?;
        let fid = i64::try_from(row.object_id).map_err(|_| {
            Error::Source(format!(
                "layer {} object id {} does not fit a geopackage fid",
                table.name, row.object_id
            ))
        })?;
        Ok(TableRow {
            fid: Some(fid),
            geometry: row.shape.map(GeometryValue::Shape),
            values: row.values.into_iter().map(sql_value).collect(),
        })
    });
    write_table(path, &definition, rows)
}

pub fn write_filegdb_geopackage(
    geodatabase: &Geodatabase,
    tables: &[&str],
    path: &Path,
) -> Result<Vec<WrittenTable>> {
    let opened = tables
        .iter()
        .map(|&name| geodatabase.table(name))
        .collect::<Result<Vec<_>>>()?;
    // gdal's GeoPackage driver creates a table at its first feature, so an empty one is created when the file closes
    let (filled, empty): (Vec<_>, Vec<_>) =
        opened.into_iter().partition(|table| table.row_count() > 0);
    filled
        .iter()
        .chain(&empty)
        .map(|table| {
            Ok(WrittenTable {
                name: table.name.clone(),
                feature_count: write_table_of(table, path)?,
            })
        })
        .collect()
}
