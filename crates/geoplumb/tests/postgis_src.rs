use std::collections::HashMap;
use std::str::FromStr;

use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::{
    FeatureQuery, PostgisLayer, PostgisRasterSrc, PostgisSrc, write_postgis_table,
};
use geoplumb::{Bbox, Crs, Engine, Graph, VectorChunk, VectorFeature, WindowReq};
use serde_json::{Value, json};
use terrano_core::TypedBand;
use topoi_core::Point;
use topoi_core::geojson::FeatureGeometry;

const CELLS_PER_SIDE: usize = 20;
const CELL_SIDE: f64 = 2.0;
const CELL_STRIDE: f64 = 5.0;

fn test_database(schema: &str, setup: &str) -> Option<String> {
    let Ok(connection) = std::env::var("GEOPLUMB_TEST_POSTGIS") else {
        eprintln!("skipped: GEOPLUMB_TEST_POSTGIS names no PostGIS database to test against");
        return None;
    };
    let mut config = postgres::Config::from_str(&connection).unwrap();
    if let Ok(password) = std::env::var("PGPASSWORD") {
        config.password(password);
    }
    let mut client = config.connect(postgres::NoTls).unwrap();
    client
        .batch_execute(&format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; \
             SET search_path TO {schema}, public; {setup}"
        ))
        .unwrap();
    Some(connection)
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn cells_setup() -> String {
    format!(
        "CREATE TABLE cells (id serial PRIMARY KEY, name text, weight float8, geom geometry(Polygon, 4326));
         INSERT INTO cells (name, weight, geom)
         SELECT 'cell ' || i, CASE WHEN i % 5 = 0 THEN NULL ELSE i * 0.25 END,
                ST_MakeEnvelope(x, y, x + {CELL_SIDE}, y + {CELL_SIDE}, 4326)
         FROM (SELECT i, (i % {CELLS_PER_SIDE}) * {CELL_STRIDE} AS x,
                      (i / {CELLS_PER_SIDE}) * {CELL_STRIDE} AS y
               FROM generate_series(0, {} - 1) AS i) AS cell;
         CREATE INDEX ON cells USING gist (geom);",
        CELLS_PER_SIDE * CELLS_PER_SIDE
    )
}

fn table_layer(connection: &str, table: &str) -> PostgisLayer {
    PostgisLayer {
        connection: connection.to_string(),
        query: FeatureQuery::Table(table.to_string()),
        geometry_column: None,
        crs: None,
    }
}

fn whole_extent(source: &dyn Source) -> WindowReq {
    let extent = source.extent().unwrap();
    WindowReq {
        bbox: extent,
        resolution: source.grid().base_resolution,
        time: None,
    }
}

fn pull_whole(runtime: &tokio::runtime::Runtime, source: Box<dyn Source>) -> VectorChunk {
    // features on the extent's east or north edge fall outside a window that ends there
    let extent = source.extent().unwrap();
    let margin = extent.width().max(extent.height());
    let request = WindowReq {
        bbox: Bbox::new(
            extent.min_x - margin,
            extent.min_y - margin,
            extent.max_x + margin,
            extent.max_y + margin,
        ),
        resolution: source.grid().base_resolution,
        time: None,
    };
    let mut graph = Graph::new();
    let node = graph.add_source(source);
    let engine = Engine::new(graph, 64 << 20).unwrap();
    runtime
        .block_on(engine.pull(node, request))
        .unwrap()
        .into_vector()
        .unwrap()
        .dissolve()
}

#[test]
fn a_window_read_fetches_only_the_rows_whose_bbox_touches_it() {
    let Some(connection) = test_database("geoplumb_window", &cells_setup()) else {
        return;
    };
    let source = PostgisSrc::open(&table_layer(&connection, "geoplumb_window.cells")).unwrap();
    assert_eq!(source.crs(), &Crs::wgs84());
    let runtime = runtime();
    let windows = [
        (0.0, 0.0, 12.0, 12.0),
        (31.0, 41.0, 33.5, 52.5),
        (200.0, 0.0, 210.0, 10.0),
    ];
    for (min_x, min_y, max_x, max_y) in windows {
        let bbox = Bbox::new(min_x, min_y, max_x, max_y);
        let touched: Vec<u64> = (0..CELLS_PER_SIDE * CELLS_PER_SIDE)
            .filter(|i| {
                let x = (i % CELLS_PER_SIDE) as f64 * CELL_STRIDE;
                let y = (i / CELLS_PER_SIDE) as f64 * CELL_STRIDE;
                x + CELL_SIDE >= min_x && x <= max_x && y + CELL_SIDE >= min_y && y <= max_y
            })
            .map(|i| i as u64 + 1)
            .collect();
        let before = source.rows_read();
        let request = WindowReq {
            bbox,
            resolution: 0.01,
            time: None,
        };
        let chunk = runtime
            .block_on(source.read(&request))
            .unwrap()
            .into_vector()
            .unwrap();
        assert_eq!(
            source.rows_read() - before,
            touched.len() as u64,
            "{bbox:?}"
        );
        assert!(
            chunk
                .features
                .iter()
                .all(|feature| touched.contains(&feature.id)),
            "{bbox:?}"
        );
    }
}

#[test]
fn every_row_arrives_with_its_primary_key_as_id_and_its_columns_as_properties() {
    let Some(connection) = test_database("geoplumb_rows", &cells_setup()) else {
        return;
    };
    let source = PostgisSrc::open(&table_layer(&connection, "geoplumb_rows.cells")).unwrap();
    let chunk = pull_whole(&runtime(), Box::new(source));
    assert_eq!(chunk.features.len(), CELLS_PER_SIDE * CELLS_PER_SIDE);
    for (index, feature) in chunk.features.iter().enumerate() {
        assert_eq!(feature.id, index as u64 + 1);
        let weight = match index % 5 {
            0 => Value::Null,
            _ => json!(index as f64 * 0.25),
        };
        let wanted = HashMap::from([
            ("name".to_string(), json!(format!("cell {index}"))),
            ("weight".to_string(), weight),
        ]);
        assert_eq!(feature.properties, wanted, "feature {}", feature.id);
    }
}

#[test]
fn property_values_and_field_types_follow_gdal_s_reading_of_each_postgres_type() {
    let setup = "CREATE TABLE typed (
            ogc_fid int8, small int2, whole int4, big int8, single float4, double float8,
            money numeric(12, 2), count numeric(9, 0), plain numeric, label varchar(10),
            flag bool, day date, document jsonb, numbers int4[], geom geometry(Point, 4326));
         INSERT INTO typed VALUES
            (1, 3, 40000, 5000000000, 0.1, 0.1, 3.25, 7, 1.5, 'one', true, '2024-06-01',
             '{\"a\": [1, 2]}', '{1, 2}', ST_Point(1, 2, 4326)),
            (2, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL,
             ST_Point(3, 4, 4326));";
    let Some(connection) = test_database("geoplumb_typed", setup) else {
        return;
    };
    let source = PostgisSrc::open(&table_layer(&connection, "geoplumb_typed.typed")).unwrap();
    assert_eq!(
        source.ogr_field_types(),
        [
            ("small", "Integer(Int16)"),
            ("whole", "Integer"),
            ("big", "Integer64"),
            ("single", "Real(Float32)"),
            ("double", "Real"),
            ("money", "Real"),
            ("count", "Integer"),
            ("plain", "Real"),
            ("label", "String"),
            ("flag", "Integer(Boolean)"),
            ("day", "Date"),
            ("document", "String(JSON)"),
            ("numbers", "IntegerList"),
        ]
    );
    let chunk = pull_whole(&runtime(), Box::new(source));
    let filled = &chunk.features[0].properties;
    let wanted = json!({
        "small": 3, "whole": 40000, "big": 5000000000_i64, "single": 0.1, "double": 0.1,
        "money": 3.25, "count": 7, "plain": 1.5, "label": "one", "flag": true,
        "day": "2024-06-01", "document": {"a": [1, 2]}, "numbers": [1, 2]
    });
    assert_eq!(
        &Value::Object(filled.clone().into_iter().collect()),
        &wanted
    );
    let empty = &chunk.features[1].properties;
    assert_eq!(empty.len(), 13);
    assert!(empty.values().all(Value::is_null), "{empty:?}");
}

#[test]
fn a_sql_query_takes_its_ids_from_an_ogc_fid_column() {
    let Some(connection) = test_database("geoplumb_sql", &cells_setup()) else {
        return;
    };
    let layer = PostgisLayer {
        query: FeatureQuery::Sql(
            "SELECT id * 10 AS ogc_fid, name, geom FROM geoplumb_sql.cells WHERE weight IS NULL"
                .into(),
        ),
        ..table_layer(&connection, "unused")
    };
    let source = PostgisSrc::open(&layer).unwrap();
    assert_eq!(source.ogr_field_types(), [("name", "String")]);
    let chunk = pull_whole(&runtime(), Box::new(source));
    let ids: Vec<u64> = chunk.features.iter().map(|feature| feature.id).collect();
    let wanted: Vec<u64> = (0..CELLS_PER_SIDE * CELLS_PER_SIDE)
        .filter(|index| index.is_multiple_of(5))
        .map(|index| (index as u64 + 1) * 10)
        .collect();
    assert_eq!(ids, wanted);
}

#[test]
fn open_refuses_a_table_without_ids_and_a_srid_without_a_crs() {
    let setup = "CREATE TABLE keyless (name text, geom geometry(Point, 4326));
         INSERT INTO keyless VALUES ('a', ST_Point(1, 2, 4326));
         CREATE TABLE local (id serial PRIMARY KEY, geom geometry(Point, 0));
         INSERT INTO local (geom) VALUES (ST_Point(1, 2)), (ST_Point(5, 6));";
    let Some(connection) = test_database("geoplumb_refused", setup) else {
        return;
    };
    let error = |layer: &PostgisLayer| match PostgisSrc::open(layer) {
        Ok(_) => panic!("{:?} opened", layer.query),
        Err(e) => e.to_string(),
    };
    let keyless = error(&table_layer(&connection, "geoplumb_refused.keyless"));
    assert!(keyless.contains("ogc_fid"), "{keyless}");
    let local = error(&table_layer(&connection, "geoplumb_refused.local"));
    assert!(local.contains("pass a crs"), "{local}");
    let named = PostgisLayer {
        crs: Some(Crs::from_epsg(32632).unwrap()),
        ..table_layer(&connection, "geoplumb_refused.local")
    };
    assert_eq!(
        PostgisSrc::open(&named).unwrap().crs(),
        &Crs::from_epsg(32632).unwrap()
    );
}

#[test]
fn a_source_dropped_on_a_tokio_worker_thread_closes_its_connections() {
    let Some(connection) = test_database("geoplumb_drop", &cells_setup()) else {
        return;
    };
    let source = PostgisSrc::open(&table_layer(&connection, "geoplumb_drop.cells")).unwrap();
    let request = whole_extent(&source);
    let features = runtime().block_on(async move {
        let chunk = source.read(&request).await.unwrap().into_vector().unwrap();
        drop(source);
        chunk.dissolve().features.len()
    });
    assert_eq!(features, CELLS_PER_SIDE * CELLS_PER_SIDE);
}

fn tiles_setup(bands: &str) -> String {
    format!(
        "CREATE TABLE dem (rid serial PRIMARY KEY, rast raster);
         WITH grid AS (
             SELECT y,
                    array_agg(CASE WHEN (x + y) % 5 = 0 THEN -9999 ELSE y * 100 + x END::float8
                              ORDER BY x) AS row_cells,
                    array_agg(CASE WHEN (x + y) % 5 = 0 THEN 0 ELSE y * 100 + x END::float8
                              ORDER BY x) AS row_positive_cells
             FROM generate_series(0, 6) AS y, generate_series(0, 9) AS x GROUP BY y),
         cell_arrays AS (SELECT array_agg(row_cells ORDER BY y) AS cells,
                                array_agg(row_positive_cells ORDER BY y) AS positive_cells
                         FROM grid),
         base AS (SELECT ST_MakeEmptyRaster(10, 7, 7.0, 47.0, 0.25, -0.25, 0, 0, 4326) AS empty)
         INSERT INTO dem (rast)
         SELECT ST_Tile({bands}, 4, 4) FROM base, cell_arrays;
         DELETE FROM dem WHERE ST_UpperLeftX(rast) = 8.0 AND ST_UpperLeftY(rast) = 46.0;
         CREATE INDEX ON dem USING gist (ST_ConvexHull(rast));"
    )
}

fn cell_value(column: usize, row: usize) -> Option<f64> {
    let deleted = (4..8).contains(&column) && row >= 4;
    let nodata = (column + row).is_multiple_of(5);
    (!deleted && !nodata).then_some((row * 100 + column) as f64)
}

fn read_tiles(source: &PostgisRasterSrc) -> geoplumb::RasterChunk {
    let request = whole_extent(source);
    runtime()
        .block_on(source.read(&request))
        .unwrap()
        .into_raster()
        .unwrap()
}

#[test]
fn tiles_read_as_one_raster_with_the_band_nodata_where_no_tile_is() {
    let bands = "ST_SetValues(ST_AddBand(empty, '16BSI'::text, 0, -9999), 1, 1, 1, cells)";
    let Some(connection) = test_database("geoplumb_tiles", &tiles_setup(bands)) else {
        return;
    };
    let source = PostgisRasterSrc::open(
        &connection,
        "geoplumb_tiles.dem",
        None,
        ValueKind::Continuous,
    )
    .unwrap();
    assert_eq!(source.extent(), Some(Bbox::new(7.0, 45.25, 9.5, 47.0)));
    assert_eq!(source.grid().base_resolution, 0.25);
    let chunk = read_tiles(&source);
    assert_eq!(chunk.crs, Crs::wgs84());
    let TypedBand::I16 { samples, nodata } = chunk.bands.band(0).unwrap() else {
        panic!("a 16BSI band reads as Int16");
    };
    assert_eq!(*nodata, Some(-9999));
    let wanted: Vec<i16> = (0..7)
        .flat_map(|row| {
            (0..10).map(move |column| cell_value(column, row).unwrap_or(-9999.0) as i16)
        })
        .collect();
    assert_eq!(samples.values(), wanted);
}

#[test]
fn a_band_without_nodata_fills_missing_tiles_with_zero_and_float_nodata_reads_as_nan() {
    let bands = "ST_SetValues(ST_SetValues(ST_AddBand(ST_AddBand(empty, '16BUI'::text, 0, NULL), \
                 '32BF'::text, 0, -9999), 1, 1, 1, positive_cells), 2, 1, 1, cells)";
    let Some(connection) = test_database("geoplumb_bands", &tiles_setup(bands)) else {
        return;
    };
    let source = PostgisRasterSrc::open(
        &connection,
        "geoplumb_bands.dem",
        None,
        ValueKind::Continuous,
    )
    .unwrap();
    let chunk = read_tiles(&source);
    let TypedBand::U16 { samples, nodata } = chunk.bands.band(0).unwrap() else {
        panic!("a 16BUI band reads as UInt16");
    };
    assert_eq!(*nodata, None);
    let wanted: Vec<u16> = (0..7)
        .flat_map(|row| (0..10).map(move |column| cell_value(column, row).unwrap_or(0.0) as u16))
        .collect();
    assert_eq!(samples.values(), wanted);
    let TypedBand::F32(heights) = chunk.bands.band(1).unwrap() else {
        panic!("a 32BF band reads as Float32");
    };
    for row in 0..7 {
        for column in 0..10 {
            let value = heights.values()[row * 10 + column];
            match cell_value(column, row) {
                Some(wanted) => assert_eq!(f64::from(value), wanted, "{column}, {row}"),
                None => assert!(value.is_nan(), "{column}, {row} reads {value}"),
            }
        }
    }
}

fn written_feature(id: u64, x: f64, properties: Value) -> VectorFeature {
    VectorFeature {
        id,
        geometry: FeatureGeometry::Point(Point::new(x, 5_200_000.0)),
        properties: serde_json::from_value(properties).unwrap(),
    }
}

#[test]
fn a_written_table_reads_back_with_ids_types_and_every_character_of_its_text() {
    let Some(connection) = test_database("geoplumb_written", "") else {
        return;
    };
    let utm = Crs::from_epsg(32632).unwrap();
    let text = "O'Brien\t\\N \"quoted\"\r\n; DROP TABLE x; --";
    let features = [
        written_feature(
            0,
            500_000.0,
            json!({"Na-me": text, "whole": 3, "big": 5_000_000_000_i64, "real": 0.1, "flag": true,
                   "list": [1, 2], "a\"b": "quote"}),
        ),
        written_feature(5_000_000_000, 500_100.0, json!({"Na-me": null, "real": 2})),
    ];
    let layer = "geoplumb_written.My-Sites";
    write_postgis_table(&connection, layer, &features, &utm).unwrap();

    let source = PostgisSrc::open(&table_layer(&connection, "geoplumb_written.my_sites")).unwrap();
    assert_eq!(source.crs(), &utm);
    assert_eq!(
        source.ogr_field_types(),
        [
            ("na_me", "String"),
            ("a\"b", "String"),
            ("big", "Integer64"),
            ("flag", "Integer(Boolean)"),
            ("list", "String(JSON)"),
            ("real", "Real"),
            ("whole", "Integer"),
        ]
    );
    let chunk = pull_whole(&runtime(), Box::new(source));
    let ids: Vec<u64> = chunk.features.iter().map(|feature| feature.id).collect();
    assert_eq!(ids, [0, 5_000_000_000]);
    assert_eq!(chunk.features[0].geometry, features[0].geometry);
    let properties = &chunk.features[0].properties;
    assert_eq!(properties["na_me"], json!(text));
    assert_eq!(properties["a\"b"], json!("quote"));
    assert_eq!(properties["big"], json!(5_000_000_000_i64));
    assert_eq!(properties["list"], json!([1, 2]));
    assert_eq!(chunk.features[1].properties["real"], json!(2.0));
    assert_eq!(chunk.features[1].properties["na_me"], Value::Null);
}

#[test]
fn a_failed_write_leaves_the_database_as_it_was() {
    let setup = "CREATE TABLE sites (id serial PRIMARY KEY, geom geometry(Point, 4326));
         INSERT INTO sites (geom) VALUES (ST_Point(1, 2, 4326)), (ST_Point(3, 4, 4326));";
    let Some(connection) = test_database("geoplumb_failed", setup) else {
        return;
    };
    let wgs84 = Crs::wgs84();
    let write = |layer: &str, features: &[VectorFeature]| {
        write_postgis_table(&connection, layer, features, &wgs84)
            .unwrap_err()
            .to_string()
    };
    let exists = write(
        "geoplumb_failed.sites",
        &[written_feature(0, 1.0, json!({}))],
    );
    assert!(exists.contains("already exists"), "{exists}");
    let sites = PostgisSrc::open(&table_layer(&connection, "geoplumb_failed.sites")).unwrap();
    assert_eq!(sites.features_count().unwrap(), 2);

    // postgres text has no NUL, so the copy fails after the table is created
    let nul = write(
        "geoplumb_failed.fresh",
        &[written_feature(0, 1.0, json!({"a": "x\0y"}))],
    );
    assert!(nul.contains("0x00"), "{nul}");
    let fresh = PostgisSrc::open(&table_layer(&connection, "geoplumb_failed.fresh"))
        .err()
        .expect("the table is rolled back")
        .to_string();
    assert!(fresh.contains("does not exist"), "{fresh}");

    let schema = "geoplumb_failed";
    let long = write(
        &format!("{schema}.{}", "t".repeat(64)),
        &[written_feature(0, 1.0, json!({}))],
    );
    assert!(long.contains("is 64 bytes"), "{long}");
    write_postgis_table(
        &connection,
        &format!("{schema}.{}", "t".repeat(63)),
        &[written_feature(0, 1.0, json!({}))],
        &wgs84,
    )
    .unwrap();

    for (properties, problem) in [
        (json!({"Name": 1, "name": 2}), "both named name"),
        (json!({"ogc_fid": 1}), "both named ogc_fid"),
    ] {
        let error = write(
            "geoplumb_failed.fresh",
            &[written_feature(0, 1.0, properties)],
        );
        assert!(error.contains(problem), "{error}");
    }
}

#[test]
fn a_crs_postgis_lacks_gets_a_new_srid_that_a_second_table_shares() {
    let Some(connection) = test_database("geoplumb_srid", "") else {
        return;
    };
    let local = Crs::parse("+proj=laea +lat_0=51.5 +lon_0=10.5 +datum=WGS84 +units=m").unwrap();
    let srid_of = |table: &str| {
        let layer = format!("geoplumb_srid.{table}");
        let features = [
            written_feature(1, 0.0, json!({})),
            written_feature(2, 1000.0, json!({})),
        ];
        write_postgis_table(&connection, &layer, &features, &local).unwrap();
        let source = PostgisSrc::open(&table_layer(&connection, &layer)).unwrap();
        assert_eq!(source.crs().epsg(), None);
        let mut config = postgres::Config::from_str(&connection).unwrap();
        if let Ok(password) = std::env::var("PGPASSWORD") {
            config.password(password);
        }
        let mut client = config.connect(postgres::NoTls).unwrap();
        let row = client
            .query_one(
                "SELECT Find_SRID('geoplumb_srid', $1, 'wkb_geometry')",
                &[&table],
            )
            .unwrap();
        row.get::<_, i32>(0)
    };
    let first = srid_of("first");
    assert!(first > 0);
    assert_eq!(srid_of("second"), first);
}
