#![cfg(feature = "geoparquet")]

mod hosted_file;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, RwLock};

use geoplumb::element::Source;
use geoplumb::elements::{GeoparquetSrc, PropertyType, write_geoparquet};
use geoplumb::{Bbox, Chunk, Crs, VectorFeature, WindowReq};
use hosted_file::{HostedFile, host};
use serde_json::{Value, json};
use topoi_core::Coord;
use topoi_core::geojson::FeatureGeometry;

// write_geoparquet starts a row group every 65536 rows, as gdal does
const ROW_GROUP_ROWS: u64 = 65536;
const POINTS: u64 = 2 * ROW_GROUP_ROWS + 100;

fn point_row(id: u64) -> VectorFeature {
    VectorFeature {
        id,
        geometry: FeatureGeometry::Point(topoi_core::Point(Coord::new(id as f64, 0.0))),
        properties: HashMap::from([("row".to_string(), json!(id))]),
    }
}

fn write_points(path: &Path) {
    let features: Vec<VectorFeature> = (0..POINTS).map(point_row).collect();
    write_geoparquet(path, &features, &Crs::web_mercator()).unwrap();
}

fn window_in_second_row_group(source: &GeoparquetSrc) -> WindowReq {
    WindowReq {
        bbox: Bbox::new(69999.5, -1.0, 70010.5, 1.0),
        resolution: source.grid().base_resolution,
        time: None,
    }
}

async fn pull(source: &GeoparquetSrc, req: &WindowReq) -> Vec<VectorFeature> {
    match source.read(req).await.unwrap() {
        Chunk::Vector(chunk) => chunk.features,
        _ => panic!("a geoparquet source reads vector chunks"),
    }
}

fn assert_second_row_group_window(features: &[VectorFeature]) {
    let ids: Vec<u64> = features.iter().map(|feature| feature.id).collect();
    assert_eq!(ids, (70000..=70010).collect::<Vec<_>>());
    for feature in features {
        assert_eq!(feature.properties["row"], json!(feature.id));
        assert_eq!(
            feature.geometry,
            FeatureGeometry::Point(topoi_core::Point(Coord::new(feature.id as f64, 0.0)))
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_window_reads_only_the_row_groups_it_touches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("points.parquet");
    write_points(&path);
    let source = GeoparquetSrc::open_path(&path, None).unwrap();
    assert_eq!(source.crs(), &Crs::web_mercator());

    let features = pull(&source, &window_in_second_row_group(&source)).await;
    assert_second_row_group_window(&features);
    assert_eq!(source.row_groups_read(), 1);

    let past_the_points = WindowReq {
        bbox: Bbox::new(POINTS as f64 + 10.0, -1.0, POINTS as f64 + 20.0, 1.0),
        ..window_in_second_row_group(&source)
    };
    assert!(pull(&source, &past_the_points).await.is_empty());
    assert_eq!(source.row_groups_read(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_url_window_fetches_only_the_row_groups_it_touches() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("points.parquet");
    write_points(&path);
    let url = host(Arc::new(RwLock::new(HostedFile {
        bytes: std::fs::read(&path).unwrap(),
        etag: "\"points\"".to_string(),
        honors_if_match: true,
    })))
    .await;
    let source = tokio::task::spawn_blocking(move || GeoparquetSrc::open_url(&url, None))
        .await
        .unwrap()
        .unwrap();

    let features = pull(&source, &window_in_second_row_group(&source)).await;
    assert_second_row_group_window(&features);
    assert_eq!(source.row_groups_read(), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn properties_keep_their_values_and_ogr_types() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("typed.parquet");
    let utm = Crs::from_epsg(32632).unwrap();
    let properties = |values: [Value; 6]| {
        ["small", "large", "real", "flag", "name", "nothing"]
            .into_iter()
            .map(String::from)
            .zip(values)
            .collect::<HashMap<_, _>>()
    };
    let features = vec![
        VectorFeature {
            id: 0,
            geometry: FeatureGeometry::Point(topoi_core::Point(Coord::new(500000.0, 5000000.0))),
            properties: properties([
                json!(7),
                json!(1_i64 << 40),
                json!(2),
                json!(true),
                json!("north"),
                Value::Null,
            ]),
        },
        VectorFeature {
            id: 1,
            geometry: FeatureGeometry::Point(topoi_core::Point(Coord::new(501000.0, 5001000.0))),
            properties: properties([
                Value::Null,
                json!(3),
                json!(0.25),
                json!(false),
                json!("south"),
                Value::Null,
            ]),
        },
    ];
    write_geoparquet(&path, &features, &utm).unwrap();

    let source = GeoparquetSrc::open_path(&path, None).unwrap();
    assert_eq!(source.crs(), &utm);
    let types: HashMap<&str, PropertyType> = source
        .property_types()
        .iter()
        .map(|(name, kind)| (name.as_str(), *kind))
        .collect();
    assert_eq!(
        types,
        HashMap::from([
            ("small", PropertyType::Integer),
            ("large", PropertyType::Integer64),
            ("real", PropertyType::Real),
            ("flag", PropertyType::Boolean),
            ("name", PropertyType::String),
            ("nothing", PropertyType::String),
        ])
    );
    let everything = WindowReq {
        bbox: source.extent().unwrap().expand(1.0),
        resolution: source.grid().base_resolution,
        time: None,
    };
    let read = pull(&source, &everything).await;
    assert_eq!(read.len(), 2);
    for (read, written) in read.iter().zip(&features) {
        assert_eq!(read.geometry, written.geometry);
        let mut expected = written.properties.clone();
        // a real column reads its integers back as floats
        if let Some(real) = expected.get_mut("real") {
            *real = json!(real.as_f64().unwrap());
        }
        assert_eq!(read.properties, expected);
    }
}
