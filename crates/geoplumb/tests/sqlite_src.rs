use std::path::Path;

use geoplumb::elements::SqliteDatabase;
use rusqlite::Connection;
use serde_json::{Value, json};
use topoi_core::Coord;
use topoi_core::geojson::{FeatureGeometry, FeatureId};

const WGS84_WKT: &str = r#"GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563,AUTHORITY["EPSG","7030"]],AUTHORITY["EPSG","6326"]],PRIMEM["Greenwich",0,AUTHORITY["EPSG","8901"]],UNIT["degree",0.0174532925199433,AUTHORITY["EPSG","9122"]],AUTHORITY["EPSG","4326"]]"#;

fn spatialite_blob(srid: i32, class: i32, body: &[u8]) -> Vec<u8> {
    // byte order, srid, an mbr spatialite readers skip, the mbr end and class markers, the body and the end marker
    let mut blob = vec![0x00, 0x01];
    blob.extend(srid.to_le_bytes());
    blob.extend([0; 32]);
    blob.push(0x7C);
    blob.extend(class.to_le_bytes());
    blob.extend(body);
    blob.push(0xFE);
    blob
}

fn compressed_xyz_ring(points: &[(f64, f64)]) -> Vec<u8> {
    // spatialite stores the first and last point whole and float deltas between them
    let mut ring = (points.len() as i32).to_le_bytes().to_vec();
    let last = points.len() - 1;
    for (index, &(x, y)) in points.iter().enumerate() {
        if index == 0 || index == last {
            for ordinate in [x, y, 100.0] {
                ring.extend(ordinate.to_le_bytes());
            }
            continue;
        }
        let (previous_x, previous_y) = points[index - 1];
        for delta in [x - previous_x, y - previous_y, 0.0] {
            ring.extend((delta as f32).to_le_bytes());
        }
    }
    ring
}

fn coords(points: &[(f64, f64)]) -> Vec<Coord> {
    points.iter().map(|&(x, y)| Coord::new(x, y)).collect()
}

fn create(path: &Path, sql: &str) -> Connection {
    let connection = Connection::open(path).unwrap();
    connection.execute_batch(sql).unwrap();
    connection
}

#[test]
fn a_spatialite_table_reads_compressed_rings_as_stored_and_types_fields_as_declared() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("parcels.sqlite");
    let connection = create(
        &path,
        "CREATE TABLE spatial_ref_sys (srid INTEGER PRIMARY KEY, auth_name TEXT, auth_srid INTEGER, \
         ref_sys_name TEXT, proj4text TEXT, srtext TEXT);
         CREATE TABLE geometry_columns (f_table_name TEXT, f_geometry_column TEXT, geometry_type INTEGER, \
         coord_dimension INTEGER, srid INTEGER, spatial_index_enabled INTEGER);
         INSERT INTO geometry_columns VALUES ('parcels', 'geom', 1003, 3, 4326, 0);
         CREATE TABLE parcels (pk INTEGER PRIMARY KEY, name TEXT, built DATETIME, vacant BOOLEAN, \
         area REAL, photo BLOB, geom BLOB);",
    );
    connection
        .execute(
            "INSERT INTO spatial_ref_sys VALUES (4326, 'epsg', 4326, 'WGS 84', '', ?1)",
            [WGS84_WKT],
        )
        .unwrap();
    // gdal's spatialite import keeps a hole wound like its shell as the second ring
    let shell = [
        (0.0, 0.0),
        (10.0, 0.0),
        (10.0, 10.0),
        (0.0, 10.0),
        (0.0, 0.0),
    ];
    let hole = [(2.0, 2.0), (4.0, 2.0), (4.0, 4.5), (2.0, 4.5), (2.0, 2.0)];
    let mut body = 2_i32.to_le_bytes().to_vec();
    body.extend(compressed_xyz_ring(&shell));
    body.extend(compressed_xyz_ring(&hole));
    connection
        .execute(
            "INSERT INTO parcels VALUES (7, 'lot', '2024-05-06 07:08:09', 1, 12.5, x'00', ?1)",
            [spatialite_blob(4326, 1_001_003, &body)],
        )
        .unwrap();
    connection
        .execute(
            "INSERT INTO parcels VALUES (8, 'empty', 2460000.5, 'no', '3.25', NULL, NULL)",
            [],
        )
        .unwrap();

    let database = SqliteDatabase::open(&path).unwrap();
    assert_eq!(database.layer_names(), ["parcels"]);
    let layer = database.read_layer("PARCELS").unwrap();

    assert_eq!(layer.ogr_geometry_type, "PolygonZ");
    assert_eq!(layer.crs.unwrap().epsg(), Some(4326));
    let types: Vec<(&str, &str)> = layer
        .ogr_field_types
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    assert_eq!(
        types,
        [
            ("name", "String"),
            ("built", "DateTime"),
            ("vacant", "Integer(Boolean)"),
            ("area", "Real"),
            ("photo", "Binary"),
        ]
    );
    let [lot, empty] = layer.collection.features.as_slice() else {
        panic!("two features");
    };
    assert_eq!(lot.properties["vacant"], json!(true));
    assert_eq!(lot.properties["built"], json!("2024-05-06T07:08:09"));
    assert_eq!(empty.properties["vacant"], json!(false));
    assert_eq!(empty.properties["area"], json!(3.25));
    assert_eq!(empty.properties["built"], json!("2023-02-25T00:00:00"));
    assert_eq!(empty.geometry, None);
    let Some(FeatureGeometry::Polygon(polygon)) = &lot.geometry else {
        panic!("a polygon, got {:?}", lot.geometry);
    };
    assert_eq!(polygon.exterior().coords(), coords(&shell));
    let [interior] = polygon.interiors() else {
        panic!("one hole");
    };
    assert_eq!(interior.coords(), coords(&hole));
}

#[test]
fn an_ogr_style_database_lists_its_geometry_tables_in_row_order_and_reads_wkt_and_wkb() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ogr.sqlite");
    let connection = create(
        &path,
        "CREATE TABLE spatial_ref_sys (srid INTEGER UNIQUE, auth_name TEXT, auth_srid TEXT, srtext TEXT);
         CREATE TABLE geometry_columns (f_table_name VARCHAR, f_geometry_column VARCHAR, \
         geometry_type INTEGER, coord_dimension INTEGER, srid INTEGER, geometry_format VARCHAR);
         INSERT INTO geometry_columns VALUES ('wells', 'GEOMETRY', 1, 2, 4326, 'WKB');
         INSERT INTO geometry_columns VALUES ('roads', 'GEOMETRY', 2, 2, 4326, 'WKT');
         CREATE TABLE notes (body TEXT);
         CREATE TABLE wells (ogc_fid INTEGER PRIMARY KEY, depth BIGINT, GEOMETRY BLOB);
         CREATE TABLE roads (ogc_fid INTEGER PRIMARY KEY, lanes INTEGER, GEOMETRY TEXT);
         INSERT INTO roads VALUES (1, '2 lanes', 'LINESTRING (0 0, 1.5 2)');",
    );
    connection
        .execute(
            "INSERT INTO spatial_ref_sys VALUES (4326, 'EPSG', '4326', ?1)",
            [WGS84_WKT],
        )
        .unwrap();
    let mut point = vec![1, 1, 0, 0, 0];
    point.extend(3.5_f64.to_le_bytes());
    point.extend((-1.25_f64).to_le_bytes());
    connection
        .execute("INSERT INTO wells VALUES (1, 4000000000, ?1)", [point])
        .unwrap();

    let database = SqliteDatabase::open(&path).unwrap();
    assert_eq!(database.layer_names(), ["wells", "roads"]);

    let wells = database.read_layer("wells").unwrap();
    assert_eq!(wells.ogr_geometry_type, "Point");
    assert_eq!(wells.ogr_field_types, [("depth".to_string(), "Integer64")]);
    let [well] = wells.collection.features.as_slice() else {
        panic!("one well");
    };
    assert_eq!(well.properties["depth"], json!(4_000_000_000_i64));
    let Some(FeatureGeometry::Point(point)) = &well.geometry else {
        panic!("a point, got {:?}", well.geometry);
    };
    assert_eq!(point.0, Coord::new(3.5, -1.25));

    let roads = database.read_layer("roads").unwrap();
    assert_eq!(roads.ogr_geometry_type, "LineString");
    let [road] = roads.collection.features.as_slice() else {
        panic!("one road");
    };
    // ogr parses text in an integer field up to its first non digit
    assert_eq!(road.properties["lanes"], json!(2));
    let Some(FeatureGeometry::LineString(line)) = &road.geometry else {
        panic!("a line, got {:?}", road.geometry);
    };
    assert_eq!(line.coords(), coords(&[(0.0, 0.0), (1.5, 2.0)]));
}

#[test]
fn a_plain_database_lists_every_table_and_view_by_name_without_geometry() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plain.db");
    create(
        &path,
        "CREATE TABLE zones (id INTEGER, code INTEGER, label TEXT) STRICT;
         CREATE TABLE codes (code TEXT PRIMARY KEY, total INTEGER) WITHOUT ROWID;
         CREATE VIEW big_zones AS SELECT id, label FROM zones WHERE code > 1;
         INSERT INTO zones VALUES (1, 5, 'north');
         INSERT INTO codes VALUES ('a', 9);",
    );

    let database = SqliteDatabase::open(&path).unwrap();
    assert_eq!(database.layer_names(), ["big_zones", "codes", "zones"]);

    let zones = database.read_layer("zones").unwrap();
    assert_eq!(zones.ogr_geometry_type, "None");
    // gdal reads an integer column of a STRICT table as 64 bit
    assert_eq!(
        zones.ogr_field_types,
        [
            ("id".to_string(), "Integer64"),
            ("code".to_string(), "Integer64"),
            ("label".to_string(), "String"),
        ]
    );
    // WITHOUT ROWID tables have no fid column, so their key stays a field
    let codes = database.read_layer("codes").unwrap();
    assert_eq!(
        codes.ogr_field_types,
        [
            ("code".to_string(), "String"),
            ("total".to_string(), "Integer"),
        ]
    );
    let view = database.read_layer("big_zones").unwrap();
    let [zone] = view.collection.features.as_slice() else {
        panic!("one zone");
    };
    assert_eq!(zone.properties["label"], Value::String("north".to_string()));
}

#[test]
fn fgf_geometry_and_json_list_columns_read_as_gdal_reads_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("fgf.sqlite");
    let connection = create(
        &path,
        "CREATE TABLE geometry_columns (f_table_name VARCHAR, f_geometry_column VARCHAR, \
         geometry_type INTEGER, coord_dimension INTEGER, srid INTEGER, geometry_format VARCHAR);
         INSERT INTO geometry_columns VALUES ('lots', 'shape', 3, 2, 0, 'FGF');
         CREATE TABLE lots (id INTEGER PRIMARY KEY, sizes JSONINTEGERLIST, names JSONSTRINGLIST, shape BLOB);",
    );
    // fgf is little endian: the type, a dimension word with bit 1 for m, the ring count, then each ring's points
    let ring = [(0.0, 0.0), (2.0, 0.0), (2.0, 2.0), (0.0, 0.0)];
    let mut polygon = [3_i32, 2, 1, ring.len() as i32]
        .iter()
        .flat_map(|word| word.to_le_bytes())
        .collect::<Vec<u8>>();
    for (x, y) in ring {
        for ordinate in [x, y, 9.0] {
            polygon.extend(f64::to_le_bytes(ordinate));
        }
    }
    connection
        .execute(
            "INSERT INTO lots VALUES (1, '(2:4,5)', '[\"a\", 1, null]', ?1)",
            [polygon],
        )
        .unwrap();

    let layer = SqliteDatabase::open(&path)
        .unwrap()
        .read_layer("lots")
        .unwrap();

    assert_eq!(
        layer.ogr_field_types,
        [
            ("sizes".to_string(), "IntegerList"),
            ("names".to_string(), "StringList"),
        ]
    );
    let [lot] = layer.collection.features.as_slice() else {
        panic!("one lot");
    };
    assert_eq!(lot.properties["sizes"], json!([4, 5]));
    assert_eq!(lot.properties["names"], json!(["a", "1", ""]));
    let Some(FeatureGeometry::Polygon(polygon)) = &lot.geometry else {
        panic!("a polygon, got {:?}", lot.geometry);
    };
    assert_eq!(polygon.exterior().coords(), coords(&ring));
}

#[test]
fn the_row_id_is_the_feature_id_and_a_table_without_one_counts_its_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.db");
    let connection = create(
        &path,
        "CREATE TABLE rows (body TEXT);
         INSERT INTO rows VALUES ('a'), ('b'), ('c');
         DELETE FROM rows WHERE body = 'a';
         CREATE TABLE keyed (id INTEGER PRIMARY KEY, body TEXT);
         INSERT INTO keyed VALUES (70, 'a'), (9, 'b');
         CREATE TABLE codes (code TEXT PRIMARY KEY, body TEXT) WITHOUT ROWID;
         INSERT INTO codes VALUES ('y', 'a'), ('x', 'b');
         CREATE VIEW last_rows AS SELECT body FROM rows;",
    );
    let database = SqliteDatabase::open(&path).unwrap();
    for (name, expected) in [
        ("rows", [2, 3]),
        ("keyed", [9, 70]),
        ("codes", [0, 1]),
        ("last_rows", [0, 1]),
    ] {
        let layer = database.read_layer(name).unwrap();
        let ids: Vec<Option<FeatureId>> = layer
            .collection
            .features
            .iter()
            .map(|f| f.id.clone())
            .collect();
        assert_eq!(ids, expected.map(|id| Some(FeatureId::from(id))), "{name}");
    }

    connection
        .execute("INSERT INTO keyed VALUES (-4, 'c')", [])
        .unwrap();
    let error = database.read_layer("keyed").err().unwrap().to_string();
    assert!(error.contains("the row id -4 is negative"), "{error}");
}
