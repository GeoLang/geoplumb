use std::path::Path;

use geoplumb::elements::{Geodatabase, write_filegdb_geopackage};
use rusqlite::types::ValueRef;
use rusqlite::{Connection, OptionalExtension};
use serde_json::{Value, json};

fn fixture_dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/filegdb_fixture"
    ))
}

fn json_value(value: ValueRef) -> Value {
    match value {
        ValueRef::Null => Value::Null,
        ValueRef::Integer(number) => Value::from(number),
        ValueRef::Real(number) => Value::from(number),
        ValueRef::Text(text) => Value::from(std::str::from_utf8(text).unwrap()),
        ValueRef::Blob(bytes) => Value::from(
            bytes
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect::<String>(),
        ),
    }
}

fn query_rows(connection: &Connection, sql: &str, params: impl rusqlite::Params) -> Vec<Value> {
    let mut statement = connection.prepare(sql).unwrap();
    let columns = statement.column_count();
    statement
        .query_map(params, |row| {
            Ok(Value::Array(
                (0..columns)
                    .map(|i| json_value(row.get_ref(i).unwrap()))
                    .collect(),
            ))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

fn dump_table(connection: &Connection, table: &str) -> Value {
    let first = |sql: &str| query_rows(connection, sql, [table]).into_iter().next();
    let contents = first(
        "SELECT data_type, identifier, min_x, min_y, max_x, max_y, srs_id FROM gpkg_contents \
         WHERE table_name = ?1",
    )
    .unwrap();
    let srs = query_rows(
        connection,
        "SELECT srs_name, organization, organization_coordsys_id FROM gpkg_spatial_ref_sys \
         WHERE srs_id = ?1",
        [contents[6].as_i64().unwrap()],
    )
    .into_iter()
    .next();
    let sql: String = connection
        .query_row(
            "SELECT sql FROM sqlite_master WHERE name = ?1",
            [table],
            |row| row.get(0),
        )
        .optional()
        .unwrap()
        .unwrap();
    let rows = query_rows(
        connection,
        &format!("SELECT * FROM \"{table}\" ORDER BY 1"),
        [],
    );
    json!({
        "sql": sql,
        "contents": contents,
        "geometry_column": first(
            "SELECT column_name, geometry_type_name, srs_id, z, m FROM gpkg_geometry_columns \
             WHERE table_name = ?1",
        ),
        "srs": srs,
        "extensions": query_rows(
            connection,
            "SELECT column_name, extension_name, definition, scope FROM gpkg_extensions \
             WHERE table_name = ?1 AND (extension_name LIKE 'gpkg_geom_%' \
             OR extension_name = 'gpkg_rtree_index') ORDER BY extension_name",
            [table],
        ),
        "metadata": query_rows(
            connection,
            "SELECT md.id, md.md_scope, md.md_standard_uri, md.mime_type, md.metadata, \
             mdr.reference_scope, mdr.column_name, mdr.row_id_value, mdr.md_parent_id \
             FROM gpkg_metadata md JOIN gpkg_metadata_reference mdr ON md.id = mdr.md_file_id \
             WHERE mdr.table_name = ?1 ORDER BY md.id",
            [table],
        ),
        "rows": rows,
    })
}

#[test]
fn writes_geodatabase_tables_as_ogr2ogr_does() {
    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture_dir().join("geopackage_expected.json")).unwrap(),
    )
    .unwrap();
    let dir = tempfile::tempdir().unwrap();
    let mut compared = 0;
    for (name, tables) in expected.as_object().unwrap() {
        let geodatabase = Geodatabase::open(&fixture_dir().join(format!("{name}.gdb"))).unwrap();
        let layers = geodatabase.layers();
        let layers: Vec<&str> = layers.iter().map(String::as_str).collect();
        let path = dir.path().join(format!("{name}.gpkg"));
        let written = write_filegdb_geopackage(&geodatabase, &layers, &path).unwrap();
        let connection = Connection::open(&path).unwrap();
        let tables = tables.as_object().unwrap();
        assert_eq!(written.len(), tables.len(), "{name}");
        for table in written {
            let expected_table = &tables[&table.name];
            let context = format!("{name} table {}", table.name);
            assert_eq!(
                table.feature_count as usize,
                expected_table["rows"].as_array().unwrap().len(),
                "{context}"
            );
            assert_eq!(
                &dump_table(&connection, &table.name),
                expected_table,
                "{context}"
            );
            compared += 1;
        }
    }
    assert_eq!(compared, 19);
}

#[test]
fn rewriting_a_table_replaces_its_coordinate_resolution_metadata() {
    let geodatabase = Geodatabase::open(&fixture_dir().join("fixture.gdb")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("twice.gpkg");
    write_filegdb_geopackage(&geodatabase, &["parcels", "roads"], &path).unwrap();
    write_filegdb_geopackage(&geodatabase, &["parcels"], &path).unwrap();
    let connection = Connection::open(&path).unwrap();
    let references = query_rows(
        &connection,
        "SELECT mdr.table_name, md.metadata FROM gpkg_metadata md \
         JOIN gpkg_metadata_reference mdr ON md.id = mdr.md_file_id ORDER BY 1",
        [],
    );
    let metadata_rows: i64 = connection
        .query_row("SELECT count(*) FROM gpkg_metadata", [], |row| row.get(0))
        .unwrap();
    let precision = "<CoordinatePrecision  xy_resolution=\"0.0001\" z_resolution=\"0.0001\" \
                     m_resolution=\"0.0001\" discard_coord_lsb=\"false\" \
                     undo_discard_coord_lsb_on_reading=\"false\" />";
    assert_eq!(
        references,
        vec![json!(["parcels", precision]), json!(["roads", precision])]
    );
    assert_eq!(metadata_rows, 2);
}
