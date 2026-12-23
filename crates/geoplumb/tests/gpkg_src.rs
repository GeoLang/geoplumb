mod gpkg_fixture;

use std::collections::HashMap;
use std::path::Path;

use geoplumb::element::Source;
use geoplumb::elements::{GpkgSrc, VecSrc, read_geopackage};
use geoplumb::{Bbox, Crs, Engine, Graph, VectorChunk, VectorFeature, WindowReq};
use gpkg_fixture::{FixtureFeature, Layer, Srs, TABLE, WGS84, envelope, write_geopackage};
use rusqlite::types::Value;
use topoi_core::geojson::{Feature, FeatureCollection, FeatureGeometry, FeatureId};
use topoi_core::{Coord, LineString, Point, Polygon};

// 63 cells of side 2 every 33 units span 62 * 33 + 2 = 2048 units, so the
// extent's longer side over 1024 and the median segment length are both 2:
// GpkgSrc and VecSrc anchor the same grid
const CELLS_PER_SIDE: usize = 63;
const CELL_SIDE: f64 = 2.0;
const CELL_STRIDE: f64 = 33.0;
const ORIGIN_X: f64 = 500.0;
const ORIGIN_Y: f64 = 100.0;
const EXTENT_SIDE: f64 = 2048.0;
const BASE_RESOLUTION: f64 = 2.0;
const TILE_SIDE: f64 = 256.0 * BASE_RESOLUTION;
const LINE_EVERY: usize = 7;
const NULL_WEIGHT_EVERY: usize = 5;
const COLUMNS: &[(&str, &str)] = &[("name", "TEXT"), ("weight", "REAL")];

fn cell_geometry(index: usize) -> FeatureGeometry {
    let x = ORIGIN_X + (index % CELLS_PER_SIDE) as f64 * CELL_STRIDE;
    let y = ORIGIN_Y + (index / CELLS_PER_SIDE) as f64 * CELL_STRIDE;
    if index.is_multiple_of(LINE_EVERY) {
        return FeatureGeometry::LineString(LineString::new(vec![
            Coord::new(x, y),
            Coord::new(x + CELL_SIDE, y),
            Coord::new(x + CELL_SIDE, y + CELL_SIDE),
        ]));
    }
    FeatureGeometry::Polygon(Polygon::from_coords(&[
        Coord::new(x, y),
        Coord::new(x + CELL_SIDE, y),
        Coord::new(x + CELL_SIDE, y + CELL_SIDE),
        Coord::new(x, y + CELL_SIDE),
        Coord::new(x, y),
    ]))
}

fn cell_weight(index: usize) -> Option<f64> {
    (!index.is_multiple_of(NULL_WEIGHT_EVERY)).then_some(index as f64 * 0.25)
}

fn fixture_features() -> Vec<FixtureFeature> {
    (0..CELLS_PER_SIDE * CELLS_PER_SIDE)
        .map(|i| FixtureFeature {
            id: i as i64,
            geometry: cell_geometry(i),
            properties: vec![
                Value::Text(format!("cell {i}")),
                cell_weight(i).map_or(Value::Null, Value::Real),
            ],
        })
        .collect()
}

// the same features as a collection, in id order, so VecSrc numbers them
// the way the table's primary key does
fn fixture_collection() -> FeatureCollection {
    let features = (0..CELLS_PER_SIDE * CELLS_PER_SIDE)
        .map(|i| Feature {
            id: None,
            geometry: Some(cell_geometry(i)),
            properties: HashMap::from([
                ("name".to_string(), serde_json::json!(format!("cell {i}"))),
                ("weight".to_string(), serde_json::json!(cell_weight(i))),
            ]),
        })
        .collect();
    FeatureCollection { features }
}

fn write_fixture(dir: &Path, srs: Srs, rtree: bool) -> std::path::PathBuf {
    let path = dir.join("cells.gpkg");
    let features = fixture_features();
    write_geopackage(
        &path,
        &Layer {
            srs,
            columns: COLUMNS,
            features: &features,
            rtree,
        },
    );
    path
}

fn open_error(path: &Path, table: Option<&str>, crs: Option<Crs>) -> String {
    match GpkgSrc::open(path, table, crs) {
        Ok(_) => panic!("{} opened", path.display()),
        Err(e) => e.to_string(),
    }
}

fn request(bbox: Bbox) -> WindowReq {
    WindowReq {
        bbox,
        resolution: BASE_RESOLUTION,
        time: None,
    }
}

// the rtree's own test, inclusive on every side
fn touches(geometry: &FeatureGeometry, bbox: &Bbox) -> bool {
    let [min_x, max_x, min_y, max_y] = envelope(geometry);
    max_x >= bbox.min_x && min_x <= bbox.max_x && max_y >= bbox.min_y && min_y <= bbox.max_y
}

#[tokio::test]
async fn a_tile_read_decodes_only_the_rows_its_bbox_touches() {
    let dir = tempfile::tempdir().unwrap();
    let src = GpkgSrc::open(write_fixture(dir.path(), WGS84, true), None, None).unwrap();
    let grid = src.grid();
    assert_eq!(grid.base_resolution, BASE_RESOLUTION);
    let features = fixture_features();
    let tiles_per_side = (EXTENT_SIDE / TILE_SIDE) as usize;

    for row in 0..tiles_per_side {
        for column in 0..tiles_per_side {
            let min_x = grid.origin_x + column as f64 * TILE_SIDE;
            let max_y = grid.origin_y - row as f64 * TILE_SIDE;
            let bbox = Bbox::new(min_x, max_y - TILE_SIDE, min_x + TILE_SIDE, max_y);
            let expected = features
                .iter()
                .filter(|f| touches(&f.geometry, &bbox))
                .count() as u64;

            let before = src.rows_read();
            let chunk = src.read(&request(bbox)).await.unwrap();
            let rows = src.rows_read() - before;

            assert_eq!(rows, expected, "tile {column},{row}");
            assert!(
                rows * 10 < features.len() as u64,
                "tile {column},{row} read {rows} of {} rows",
                features.len()
            );
            assert!(!chunk.into_vector().unwrap().features.is_empty());
        }
    }
}

async fn whole_window(src: Box<dyn Source>) -> VectorChunk {
    let mut graph = Graph::new();
    let node = graph.add_source(src);
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let grid = engine.grid(node);
    let bbox = Bbox::new(
        grid.origin_x,
        grid.origin_y - EXTENT_SIDE,
        grid.origin_x + EXTENT_SIDE,
        grid.origin_y,
    );
    engine
        .pull(node, request(bbox))
        .await
        .unwrap()
        .into_vector()
        .unwrap()
}

#[tokio::test]
async fn a_whole_window_pull_matches_vecsrc_fragment_for_fragment() {
    let dir = tempfile::tempdir().unwrap();
    let gpkg = GpkgSrc::open(write_fixture(dir.path(), WGS84, true), None, None).unwrap();
    let resident = VecSrc::new(fixture_collection(), Crs::wgs84()).unwrap();
    assert_eq!(gpkg.grid(), resident.grid());

    let windowed = whole_window(Box::new(gpkg)).await;
    let resident = whole_window(Box::new(resident)).await;

    assert_eq!(windowed.features.len(), resident.features.len());
    for (w, r) in windowed.features.iter().zip(&resident.features) {
        assert_eq!(w.id, r.id);
        assert_eq!(w.geometry, r.geometry, "feature {}", w.id);
        assert_eq!(w.properties, r.properties, "feature {}", w.id);
    }

    let windowed = windowed.dissolve();
    let resident = resident.dissolve();
    let ids: Vec<u64> = windowed.features.iter().map(|f| f.id).collect();
    let expected: Vec<u64> = (0..(CELLS_PER_SIDE * CELLS_PER_SIDE) as u64).collect();
    assert_eq!(ids, expected, "every cell survives, once");
    for (w, r) in windowed.features.iter().zip(&resident.features) {
        assert_eq!(w.id, r.id);
        assert_eq!(w.geometry, r.geometry, "dissolved feature {}", w.id);
    }
}

#[tokio::test]
async fn features_outside_a_stale_gpkg_contents_extent_are_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_fixture(dir.path(), WGS84, true);
    let current_grid = GpkgSrc::open(&path, None, None).unwrap().grid();
    // the extent of the north west cell alone
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            "UPDATE gpkg_contents SET max_x = min_x + ?1, min_y = max_y - ?1",
            [CELL_SIDE],
        )
        .unwrap();

    let stale = GpkgSrc::open(&path, None, None).unwrap();
    assert_eq!(stale.grid(), current_grid);
    let read = whole_window(Box::new(stale)).await.dissolve();
    assert_eq!(read.features.len(), CELLS_PER_SIDE * CELLS_PER_SIDE);
}

#[test]
fn a_file_without_an_rtree_fails_at_open_naming_the_table() {
    let dir = tempfile::tempdir().unwrap();
    let error = open_error(&write_fixture(dir.path(), WGS84, false), None, None);
    assert!(error.contains(TABLE), "{error}");
    assert!(error.contains("rtree"), "{error}");
}

#[test]
fn a_table_not_in_gpkg_contents_fails_at_open() {
    let dir = tempfile::tempdir().unwrap();
    let error = open_error(&write_fixture(dir.path(), WGS84, true), Some("roads"), None);
    assert!(error.contains("roads"), "{error}");
}

#[tokio::test]
async fn an_srs_whose_definition_does_not_parse_needs_a_crs_override() {
    let dir = tempfile::tempdir().unwrap();
    let local = Srs {
        id: 100_000,
        organization: "local",
        organization_coordsys_id: 1,
    };
    let path = write_fixture(dir.path(), local, true);

    let error = open_error(&path, None, None);
    assert!(error.contains("100000"), "{error}");
    assert!(error.contains("pass a crs"), "{error}");

    let src = GpkgSrc::open(&path, None, Some(Crs::web_mercator())).unwrap();
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(src));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    assert_eq!(engine.caps(node).vector().crs, Crs::web_mercator());
}

#[tokio::test]
async fn a_geometry_that_does_not_decode_fails_the_read_naming_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_fixture(dir.path(), WGS84, true);
    let broken_id = 1;
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute(
            &format!("UPDATE \"{TABLE}\" SET geom = x'47500001' WHERE fid = ?1"),
            [broken_id],
        )
        .unwrap();

    let src = GpkgSrc::open(&path, None, None).unwrap();
    let grid = src.grid();
    let bbox = Bbox::new(
        grid.origin_x,
        grid.origin_y - EXTENT_SIDE,
        grid.origin_x + TILE_SIDE,
        grid.origin_y - EXTENT_SIDE + TILE_SIDE,
    );
    let error = src.read(&request(bbox)).await.unwrap_err().to_string();
    assert!(error.contains(TABLE), "{error}");
    assert!(error.contains(&format!("row {broken_id}")), "{error}");
}

#[test]
fn read_features_returns_every_row_with_its_properties() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_fixture(dir.path(), WGS84, true);
    let read = GpkgSrc::open(&path, None, None)
        .unwrap()
        .read_features()
        .unwrap();
    let written = fixture_collection();
    assert_eq!(read.features.len(), written.features.len());
    for (read, written) in read.features.iter().zip(&written.features) {
        assert_eq!(read.geometry, written.geometry);
        assert_eq!(read.properties, written.properties);
    }
}

fn write_points(path: &Path, points: &[(f64, f64)]) {
    let features: Vec<VectorFeature> = points
        .iter()
        .enumerate()
        .map(|(index, &(x, y))| VectorFeature {
            id: index as u64,
            geometry: FeatureGeometry::Point(Point::new(x, y)),
            properties: HashMap::from([("n".to_string(), serde_json::json!(index))]),
        })
        .collect();
    geoplumb::elements::write_geopackage(path, "points", &features, &Crs::wgs84()).unwrap();
    // geopackage rtree triggers call ST_ functions plain sqlite lacks
    for suffix in [
        "insert", "update2", "update4", "update5", "update6", "update7", "delete",
    ] {
        edit(path, &format!("DROP TRIGGER rtree_points_geom_{suffix}"));
    }
}

fn edit(path: &Path, sql: &str) {
    rusqlite::Connection::open(path)
        .unwrap()
        .execute_batch(&format!("PRAGMA foreign_keys = OFF; {sql}"))
        .unwrap();
}

fn point_blob(x: f64, y: f64) -> String {
    let hex: String =
        topoi_core::write_geopackage_geometry(&FeatureGeometry::Point(Point::new(x, y)), 4326)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
    format!("x'{hex}'")
}

#[test]
fn a_whole_layer_read_takes_layers_the_tiled_source_refuses() {
    let dir = tempfile::tempdir().unwrap();
    let two = &[(1.0, 2.0), (3.0, 4.0)][..];
    let undefined = |srs_id: i32| {
        format!(
            "UPDATE gpkg_contents SET srs_id = {srs_id};
             UPDATE gpkg_geometry_columns SET srs_id = {srs_id};"
        )
    };
    let wgs84 = Some(Crs::wgs84());
    for (case, points, sql, crs) in [
        ("empty", &[][..], String::new(), wgs84.clone()),
        ("one point", &two[..1], String::new(), wgs84.clone()),
        (
            "no rtree",
            two,
            "DROP TABLE rtree_points_geom".into(),
            wgs84.clone(),
        ),
        (
            "null extent",
            two,
            "UPDATE gpkg_contents SET min_x = NULL".into(),
            wgs84,
        ),
        ("undefined cartesian", two, undefined(-1), None),
        ("undefined geographic", two, undefined(0), None),
    ] {
        let path = dir.path().join(format!("{case}.gpkg"));
        write_points(&path, points);
        edit(&path, &sql);

        open_error(&path, None, None);
        let (collection, read_crs) = read_geopackage(&path, None, None).unwrap();
        assert_eq!(read_crs, crs, "{case}");
        let read: Vec<_> = collection
            .features
            .iter()
            .map(|feature| {
                (
                    feature.id.clone(),
                    feature.geometry.clone(),
                    &feature.properties,
                )
            })
            .collect();
        assert_eq!(read.len(), points.len(), "{case}");
        for (index, ((id, geometry, properties), &(x, y))) in read.iter().zip(points).enumerate() {
            assert_eq!(*id, Some(FeatureId::from(index as u64)), "{case}");
            assert_eq!(
                *geometry,
                Some(FeatureGeometry::Point(Point::new(x, y))),
                "{case}"
            );
            assert_eq!(properties["n"], serde_json::json!(index), "{case}");
        }
    }
}

#[test]
fn a_whole_layer_read_returns_rows_the_rtree_and_the_geometry_column_lack() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("rows.gpkg");
    write_points(&path, &[(1.0, 2.0), (3.0, 4.0), (5.0, 6.0)]);
    edit(
        &path,
        "DELETE FROM rtree_points_geom WHERE id = 0;
         UPDATE points SET geom = NULL WHERE fid = 2;",
    );
    let (collection, _) = read_geopackage(&path, None, None).unwrap();
    let with_geometry: Vec<bool> = collection
        .features
        .iter()
        .map(|feature| feature.geometry.is_some())
        .collect();
    assert_eq!(with_geometry, [true, true, false]);
}

#[test]
fn a_whole_layer_read_defaults_to_the_layer_registered_first() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("layers.gpkg");
    let write = |layer: &str, x: f64| {
        let feature = VectorFeature {
            id: 0,
            geometry: FeatureGeometry::Point(Point::new(x, 0.0)),
            properties: HashMap::new(),
        };
        geoplumb::elements::write_geopackage(&path, layer, &[feature], &Crs::web_mercator())
            .unwrap();
    };
    write("wells", 1.0);
    write("Bores", 2.0);

    for (layer, x) in [
        (None, 1.0),
        (Some("Bores"), 2.0),
        // sqlite finds a table by its name in any case
        (Some("bores"), 2.0),
    ] {
        let (collection, crs) = read_geopackage(&path, layer, None).unwrap();
        assert_eq!(crs, Some(Crs::web_mercator()), "{layer:?}");
        assert_eq!(
            collection.features[0].geometry,
            Some(FeatureGeometry::Point(Point::new(x, 0.0))),
            "{layer:?}"
        );
    }
    let error = read_geopackage(&path, Some("roads"), None).unwrap_err();
    assert!(error.to_string().contains("table roads"), "{error}");
}

#[test]
fn a_whole_layer_read_takes_ids_from_one_integer_primary_key() {
    let dir = tempfile::tempdir().unwrap();
    let blob = point_blob(1.0, 2.0);
    let text = |value: &str| serde_json::json!(value);
    for (case, columns, values, id, properties) in [
        (
            "fid",
            "fid INTEGER PRIMARY KEY, geom BLOB",
            "41, {}",
            Some(41),
            vec![],
        ),
        (
            "negative",
            "fid INTEGER PRIMARY KEY, geom BLOB",
            "-7, {}",
            Some(-7),
            vec![],
        ),
        (
            "another name",
            "code INTEGER PRIMARY KEY, geom BLOB",
            "41, {}",
            Some(41),
            vec![("code", serde_json::json!(41))],
        ),
        (
            "fid is a plain column",
            "code INTEGER PRIMARY KEY, geom BLOB, fid TEXT",
            "41, {}, 'a'",
            Some(41),
            vec![("code", serde_json::json!(41)), ("fid", text("a"))],
        ),
        (
            "text key",
            "fid TEXT PRIMARY KEY, geom BLOB",
            "'a7', {}",
            None,
            vec![("fid", text("a7"))],
        ),
        (
            "no key",
            "code INTEGER, geom BLOB",
            "41, {}",
            None,
            vec![("code", serde_json::json!(41))],
        ),
        (
            "composite key",
            "fid INTEGER, part INTEGER, geom BLOB, PRIMARY KEY (fid, part)",
            "41, 2, {}",
            None,
            vec![
                ("fid", serde_json::json!(41)),
                ("part", serde_json::json!(2)),
            ],
        ),
    ] {
        let path = dir.path().join(format!("{case}.gpkg"));
        write_points(&path, &[]);
        edit(
            &path,
            &format!(
                "DROP TABLE points; CREATE TABLE points ({columns});
                 INSERT INTO points VALUES ({});",
                values.replace("{}", &blob)
            ),
        );
        let (collection, _) = read_geopackage(&path, None, None).unwrap();
        let [feature] = &collection.features[..] else {
            panic!("{case}: {} features", collection.features.len());
        };
        assert_eq!(
            feature.id,
            id.map(|id: i64| FeatureId::Number(id.into())),
            "{case}"
        );
        let properties: HashMap<String, serde_json::Value> = properties
            .into_iter()
            .map(|(name, value)| (name.to_string(), value))
            .collect();
        assert_eq!(feature.properties, properties, "{case}");
    }
}

#[test]
fn a_whole_layer_read_leaves_out_blobs_and_fails_on_values_json_cannot_hold() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("values.gpkg");
    write_points(&path, &[(1.0, 2.0)]);
    edit(
        &path,
        "ALTER TABLE points ADD COLUMN photo BLOB; UPDATE points SET photo = x'ffd8';",
    );
    let (collection, _) = read_geopackage(&path, None, None).unwrap();
    assert_eq!(
        collection.features[0].properties,
        HashMap::from([("n".to_string(), serde_json::json!(0))])
    );

    for value in ["CAST(x'ff41' AS TEXT)", "9e999"] {
        edit(&path, &format!("UPDATE points SET n = {value}"));
        let error = read_geopackage(&path, None, None).unwrap_err().to_string();
        assert!(error.contains("table points: row 1: column n"), "{error}");
    }
}

#[test]
fn a_whole_layer_read_takes_the_crs_the_tiled_source_does() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("crs.gpkg");
    write_points(&path, &[(1.0, 2.0), (3.0, 4.0)]);
    let utm = Crs::from_epsg(32632).unwrap();
    let wkt2 = "PROJCRS[\"custom\",BASEGEOGCRS[\"WGS 84\",DATUM[\"World Geodetic System 1984\",\
         ELLIPSOID[\"WGS 84\",6378137,298.257223563]]],CONVERSION[\"custom\",\
         METHOD[\"Transverse Mercator\",ID[\"EPSG\",9807]],\
         PARAMETER[\"Latitude of natural origin\",0],\
         PARAMETER[\"Longitude of natural origin\",15.3],\
         PARAMETER[\"Scale factor at natural origin\",0.9996],\
         PARAMETER[\"False easting\",123456],PARAMETER[\"False northing\",0]],\
         CS[Cartesian,2],AXIS[\"easting\",east],AXIS[\"northing\",north],\
         LENGTHUNIT[\"metre\",1]]";
    edit(
        &path,
        &format!(
            "ALTER TABLE gpkg_spatial_ref_sys ADD COLUMN definition_12_063 TEXT;
             INSERT INTO gpkg_spatial_ref_sys
                 VALUES ('custom', 100000, 'NONE', 0, 'undefined', NULL, '{wkt2}');
             UPDATE gpkg_geometry_columns SET srs_id = 100000;"
        ),
    );
    let (_, crs) = read_geopackage(&path, None, None).unwrap();
    assert_eq!(crs.as_ref().unwrap().to_string(), "custom");
    assert_eq!(
        crs.as_ref(),
        Some(GpkgSrc::open(&path, None, None).unwrap().crs())
    );

    edit(&path, "UPDATE gpkg_geometry_columns SET srs_id = 555");
    let error = read_geopackage(&path, None, None).unwrap_err().to_string();
    assert!(error.contains("srs_id 555"), "{error}");
    let (_, crs) = read_geopackage(&path, None, Some(utm.clone())).unwrap();
    assert_eq!(crs, Some(utm));
}

#[test]
fn a_whole_layer_read_fails_on_a_geometry_that_does_not_decode() {
    let dir = tempfile::tempdir().unwrap();
    for stored in ["x'47500001'", "x''", "'POINT (1 2)'"] {
        let path = dir.path().join("broken.gpkg");
        write_points(&path, &[(1.0, 2.0), (3.0, 4.0)]);
        edit(
            &path,
            &format!("UPDATE points SET geom = {stored} WHERE fid = 1"),
        );
        let error = read_geopackage(&path, None, None).unwrap_err().to_string();
        assert!(error.contains("table points: row 2: geometry"), "{error}");
        std::fs::remove_file(&path).unwrap();
    }
}
