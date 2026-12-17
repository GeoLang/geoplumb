use std::collections::HashMap;
use std::io::Write;

use postgres::Transaction;
use postgres::error::SqlState;
use serde_json::Value;

use super::gpkg::{shared_geometry_type_name, srs_registration};
use super::postgis::{Database, postgres_message, quote_identifier, quoted_table};
use super::vector::{OgrFieldType, integer_value, property_types, real_value, text_value};
use crate::caps::Crs;
use crate::chunk::VectorFeature;
use crate::error::{Error, Result};

// the column names gdal's PostgreSQL driver gives a new table
const KEY_COLUMN: &str = "ogc_fid";
const GEOMETRY_COLUMN: &str = "wkb_geometry";

// postgres cuts a longer identifier with no more than a notice
const MAX_IDENTIFIER_BYTES: usize = 63;

fn laundered_identifier(name: &str) -> std::result::Result<String, String> {
    // gdal's OGRPGCommonLaunderName lowers ascii letters and replaces these three characters
    let laundered: String = name
        .chars()
        .map(|character| match character {
            '\'' | '-' | '#' => '_',
            other => other.to_ascii_lowercase(),
        })
        .collect();
    if laundered.len() > MAX_IDENTIFIER_BYTES {
        return Err(format!(
            "{name} is {} bytes, and a postgres name has at most {MAX_IDENTIFIER_BYTES}",
            laundered.len()
        ));
    }
    Ok(laundered)
}

#[derive(Clone, Copy)]
enum ColumnType {
    Boolean,
    Integer,
    BigInteger,
    Double,
    Text,
    Json,
}

impl ColumnType {
    fn sql_name(self) -> &'static str {
        match self {
            ColumnType::Boolean => "BOOLEAN",
            ColumnType::Integer => "INTEGER",
            ColumnType::BigInteger => "INT8",
            ColumnType::Double => "FLOAT8",
            ColumnType::Text => "VARCHAR",
            ColumnType::Json => "JSON",
        }
    }

    fn copy_text(self, value: &Value) -> String {
        match self {
            ColumnType::Boolean => String::from(if integer_value(value) == 1 { "t" } else { "f" }),
            ColumnType::Integer | ColumnType::BigInteger => integer_value(value).to_string(),
            ColumnType::Double => real_value(value).to_string(),
            ColumnType::Text => copy_escaped(&text_value(value)),
            ColumnType::Json => copy_escaped(&value.to_string()),
        }
    }
}

fn copy_escaped(text: &str) -> String {
    // postgres's COPY text format splits on tabs and line ends and reads a backslash as an escape
    text.replace('\\', "\\\\")
        .replace('\t', "\\t")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

struct PropertyColumn<'a> {
    property: &'a str,
    name: String,
    column_type: ColumnType,
}

fn property_columns(
    features: &[VectorFeature],
) -> std::result::Result<Vec<PropertyColumn<'_>>, String> {
    let mut taken: HashMap<String, &str> =
        HashMap::from([KEY_COLUMN, GEOMETRY_COLUMN].map(|name| (name.to_string(), name)));
    property_types(features)
        .into_iter()
        .map(|(property, field_type)| {
            let name = laundered_identifier(property)?;
            if let Some(other) = taken.insert(name.clone(), property) {
                return Err(format!(
                    "property {property} and column {other} are both named {name} in postgres, \
                     rename the property"
                ));
            }
            let mut values = features
                .iter()
                .filter_map(|feature| feature.properties.get(property))
                .filter(|value| !value.is_null())
                .peekable();
            let only_json = values.peek().is_some()
                && values.all(|value| value.is_array() || value.is_object());
            let column_type = match field_type {
                OgrFieldType::Boolean => ColumnType::Boolean,
                OgrFieldType::Integer => ColumnType::Integer,
                OgrFieldType::Integer64 => ColumnType::BigInteger,
                OgrFieldType::Float32 | OgrFieldType::Real => ColumnType::Double,
                OgrFieldType::String if only_json => ColumnType::Json,
                OgrFieldType::String => ColumnType::Text,
            };
            Ok(PropertyColumn {
                property,
                name,
                column_type,
            })
        })
        .collect()
}

fn hex_ewkb(feature: &VectorFeature, srid: i32) -> String {
    let wkb = topoi_core::write_wkb(&feature.geometry);
    let (byte_order, rest) = wkb.split_at(1);
    let (geometry_type, coordinates) = rest.split_at(4);
    let geometry_type = u32::from_le_bytes(geometry_type.try_into().expect("four bytes"));
    // postgis's EWKB flags a srid after the geometry type with this bit
    let geometry_type = geometry_type | 0x2000_0000;
    [
        byte_order,
        &geometry_type.to_le_bytes(),
        &srid.to_le_bytes(),
        coordinates,
    ]
    .concat()
    .iter()
    .map(|byte| format!("{byte:02X}"))
    .collect()
}

fn registered_srid(transaction: &mut Transaction, crs: &Crs) -> std::result::Result<i32, String> {
    let sql_error = |e: postgres::Error| postgres_message(&e);
    let registration = srs_registration(&crs.projicio().map_err(|e| e.to_string())?)?;
    // gdal's FetchSRSId looks a crs up by its code, then by its WKT, then adds a row past the highest srid
    if let Some(code) = registration.epsg_srs_id
        && let Some(row) = transaction
            .query_opt(
                "SELECT srid FROM spatial_ref_sys WHERE auth_name = 'EPSG' AND auth_srid = $1 \
                 ORDER BY srid LIMIT 1",
                &[&code],
            )
            .map_err(sql_error)?
    {
        return Ok(row.get(0));
    }
    let wkt = registration
        .wkt1
        .ok_or_else(|| format!("{crs} has no WKT1 for the srtext column of spatial_ref_sys"))?;
    if let Some(row) = transaction
        .query_opt(
            "SELECT srid FROM spatial_ref_sys WHERE srtext = $1 ORDER BY srid LIMIT 1",
            &[&wkt],
        )
        .map_err(sql_error)?
    {
        return Ok(row.get(0));
    }
    let authority = registration.epsg_srs_id.map(|_| "EPSG");
    transaction
        .query_one(
            "INSERT INTO spatial_ref_sys (srid, auth_name, auth_srid, srtext) \
             SELECT coalesce(max(srid), 0) + 1, $1, $2, $3 FROM spatial_ref_sys RETURNING srid",
            &[&authority, &registration.epsg_srs_id, &wkt],
        )
        .map(|row| row.get(0))
        .map_err(sql_error)
}

fn write_table(
    transaction: &mut Transaction,
    layer: &str,
    features: &[VectorFeature],
    crs: &Crs,
) -> std::result::Result<(), String> {
    let sql_error = |e: postgres::Error| postgres_message(&e);
    let table_name = match layer.split_once('.') {
        Some((schema, name)) => format!(
            "{}.{}",
            laundered_identifier(schema)?,
            laundered_identifier(name)?
        ),
        None => laundered_identifier(layer)?,
    };
    let table = quoted_table(&table_name);
    let columns = property_columns(features)?;
    let keys = features
        .iter()
        .map(|feature| {
            i64::try_from(feature.id)
                .map_err(|_| format!("feature id {} does not fit a bigint", feature.id))
        })
        .collect::<std::result::Result<Vec<i64>, String>>()?;
    let highest_key = keys.iter().copied().max();
    let wide_keys = highest_key.is_some_and(|key| i32::try_from(key).is_err());
    let srid = registered_srid(transaction, crs)?;

    let definitions: String = columns
        .iter()
        .map(|column| {
            format!(
                ", {} {}",
                quote_identifier(&column.name),
                column.column_type.sql_name()
            )
        })
        .collect();
    transaction
        .batch_execute(&format!(
            "CREATE TABLE {table} ({KEY_COLUMN} {} PRIMARY KEY, {GEOMETRY_COLUMN} \
             geometry({}, {srid}){definitions})",
            if wide_keys { "BIGSERIAL" } else { "SERIAL" },
            shared_geometry_type_name(features),
        ))
        .map_err(|e| match e.code() {
            Some(code) if *code == SqlState::DUPLICATE_TABLE => {
                format!("table {table_name} already exists, drop it or give the layer another name")
            }
            _ => postgres_message(&e),
        })?;

    let names: String = columns
        .iter()
        .map(|column| format!(", {}", quote_identifier(&column.name)))
        .collect();
    let written_columns = format!("{KEY_COLUMN}, {GEOMETRY_COLUMN}{names}");
    let mut copy = transaction
        .copy_in(&format!("COPY {table} ({written_columns}) FROM STDIN"))
        .map_err(sql_error)?;
    for (feature, key) in features.iter().zip(keys) {
        let values: String = columns
            .iter()
            .map(|column| {
                let value = feature.properties.get(column.property);
                match value.filter(|value| !value.is_null()) {
                    Some(value) => format!("\t{}", column.column_type.copy_text(value)),
                    None => "\t\\N".to_string(),
                }
            })
            .collect();
        writeln!(copy, "{key}\t{}{values}", hex_ewkb(feature, srid))
            .map_err(|e| format!("feature {}: {e}", feature.id))?;
    }
    copy.finish().map_err(sql_error)?;

    transaction
        .batch_execute(&format!(
            "CREATE INDEX ON {table} USING GIST ({GEOMETRY_COLUMN})"
        ))
        .map_err(sql_error)?;
    // sequences start at 1, so a highest id of 0 leaves the key's sequence where it starts
    if let Some(highest_key) = highest_key.filter(|key| *key > 0) {
        transaction
            .execute(
                "SELECT setval(pg_get_serial_sequence($1, $2), $3)",
                &[&table, &KEY_COLUMN, &highest_key],
            )
            .map_err(sql_error)?;
    }
    Ok(())
}

pub fn write_postgis_table(
    connection: &str,
    layer: &str,
    features: &[VectorFeature],
    crs: &Crs,
) -> Result<()> {
    let write_error = |error: Error| match error {
        Error::Source(message) => Error::Write(message),
        other => other,
    };
    let database = Database::open(connection).map_err(write_error)?;
    let in_layer =
        |message: String| write_error(database.error(format!("layer {layer}: {message}")));
    let mut client = database.connect().map_err(write_error)?;
    let mut transaction = client
        .transaction()
        .map_err(|e| in_layer(postgres_message(&e)))?;
    write_table(&mut transaction, layer, features, crs).map_err(in_layer)?;
    transaction
        .commit()
        .map_err(|e| in_layer(postgres_message(&e)))
}
