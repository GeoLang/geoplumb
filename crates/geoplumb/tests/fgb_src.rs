mod hosted_file;

use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use geoplumb::element::Source;
use geoplumb::elements::vector::geometry_envelope;
use geoplumb::elements::{FlatgeobufSrc, write_flatgeobuf};
use geoplumb::{Bbox, Crs, VectorChunk, VectorFeature, WindowReq};
use hosted_file::{HostedFile, host};
use serde_json::{Value, json};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{
    Coord, LineString, MultiLineString, MultiPoint, MultiPolygon, Point, Polygon, Ring,
};

// 1600 features fill four levels of a packed r-tree of node size 16
const CELLS_PER_SIDE: usize = 40;
const CELL_SIDE: f64 = 2.0;
const CELL_STRIDE: f64 = 10.0;
const LINE_EVERY: usize = 7;
const NULL_WEIGHT_EVERY: usize = 5;
// window edges at 5 past a multiple of the stride fall between cells, so no cell only touches one
const WINDOW_SIDE: f64 = 100.0;
const WINDOW_OFFSET: f64 = 5.0;

fn square(x: f64, y: f64, side: f64) -> Vec<Coord> {
    vec![
        Coord::new(x, y),
        Coord::new(x + side, y),
        Coord::new(x + side, y + side),
        Coord::new(x, y + side),
        Coord::new(x, y),
    ]
}

fn cell(index: usize) -> VectorFeature {
    let x = (index % CELLS_PER_SIDE) as f64 * CELL_STRIDE;
    let y = (index / CELLS_PER_SIDE) as f64 * CELL_STRIDE;
    let geometry = if index.is_multiple_of(LINE_EVERY) {
        FeatureGeometry::LineString(LineString::new(square(x, y, CELL_SIDE)[..3].to_vec()))
    } else {
        FeatureGeometry::Polygon(Polygon::from_coords(&square(x, y, CELL_SIDE)))
    };
    let weight = (!index.is_multiple_of(NULL_WEIGHT_EVERY)).then_some(index as f64 * 0.25);
    VectorFeature {
        id: index as u64,
        geometry,
        properties: HashMap::from([
            ("name".to_string(), json!(format!("cell {index}"))),
            ("weight".to_string(), json!(weight)),
        ]),
    }
}

fn write_file(dir: &Path, features: &[VectorFeature], crs: &Crs) -> PathBuf {
    let path = dir.join("cells.fgb");
    let file = std::fs::File::create(&path).unwrap();
    write_flatgeobuf(file, "cells", features, crs).unwrap();
    path
}

fn touches(geometry: &FeatureGeometry, bbox: &Bbox) -> bool {
    let envelope = geometry_envelope(geometry);
    envelope.max_x >= bbox.min_x
        && envelope.min_x <= bbox.max_x
        && envelope.max_y >= bbox.min_y
        && envelope.min_y <= bbox.max_y
}

async fn read(src: &FlatgeobufSrc, bbox: Bbox, resolution: f64) -> VectorChunk {
    let req = WindowReq {
        bbox,
        resolution,
        time: None,
    };
    src.read(&req).await.unwrap().into_vector().unwrap()
}

fn names(chunk: &VectorChunk) -> Vec<String> {
    let mut names: Vec<String> = chunk
        .features
        .iter()
        .map(|feature| feature.properties["name"].as_str().unwrap().to_string())
        .collect();
    names.sort();
    names.dedup();
    names
}

#[tokio::test]
async fn a_window_read_decodes_only_the_features_its_bbox_touches() {
    let dir = tempfile::tempdir().unwrap();
    let features: Vec<VectorFeature> = (0..CELLS_PER_SIDE * CELLS_PER_SIDE).map(cell).collect();
    let src = FlatgeobufSrc::open_path(
        write_file(dir.path(), &features, &Crs::web_mercator()),
        None,
    )
    .unwrap();
    assert_eq!(src.crs(), &Crs::web_mercator());
    let resolution = src.grid().base_resolution;
    let windows_per_side = (CELLS_PER_SIDE as f64 * CELL_STRIDE / WINDOW_SIDE) as usize + 1;

    for row in 0..windows_per_side {
        for column in 0..windows_per_side {
            let min_x = column as f64 * WINDOW_SIDE - WINDOW_OFFSET;
            let min_y = row as f64 * WINDOW_SIDE - WINDOW_OFFSET;
            let bbox = Bbox::new(min_x, min_y, min_x + WINDOW_SIDE, min_y + WINDOW_SIDE);
            let mut expected: Vec<String> = features
                .iter()
                .filter(|feature| touches(&feature.geometry, &bbox))
                .map(|feature| feature.properties["name"].as_str().unwrap().to_string())
                .collect();
            expected.sort();

            let before = src.features_read();
            let chunk = read(&src, bbox, resolution).await;
            let decoded = src.features_read() - before;

            assert_eq!(decoded, expected.len() as u64, "window {column},{row}");
            assert!(decoded < features.len() as u64 / 4, "window {column},{row}");
            assert_eq!(names(&chunk), expected, "window {column},{row}");
        }
    }

    let before = src.features_read();
    let outside = read(&src, Bbox::new(1e4, 1e4, 2e4, 2e4), resolution).await;
    assert!(outside.features.is_empty());
    assert_eq!(src.features_read(), before);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_url_reads_the_same_window_as_the_local_file() {
    let dir = tempfile::tempdir().unwrap();
    let features: Vec<VectorFeature> = (0..CELLS_PER_SIDE * CELLS_PER_SIDE).map(cell).collect();
    let path = write_file(dir.path(), &features, &Crs::web_mercator());
    let url = host(Arc::new(RwLock::new(HostedFile {
        bytes: std::fs::read(&path).unwrap(),
        etag: "\"cells\"".to_string(),
        honors_if_match: true,
    })))
    .await;
    let remote = tokio::task::spawn_blocking(move || FlatgeobufSrc::open_url(&url, None))
        .await
        .unwrap()
        .unwrap();
    let local = FlatgeobufSrc::open_path(&path, None).unwrap();
    let bbox = Bbox::new(95.0, 195.0, 195.0, 295.0);
    let resolution = local.grid().base_resolution;

    let from_remote = read(&remote, bbox, resolution).await;
    assert_eq!(remote.features_read(), 100);
    let from_local = read(&local, bbox, resolution).await;
    assert_eq!(from_remote.features.len(), from_local.features.len());
    for (remote, local) in from_remote.features.iter().zip(&from_local.features) {
        assert_eq!(remote.id, local.id);
        assert_eq!(remote.geometry, local.geometry);
        assert_eq!(remote.properties, local.properties);
    }
}

fn mixed_features() -> Vec<VectorFeature> {
    let hole = Ring::new(vec![
        Coord::new(1.0, 1.0),
        Coord::new(1.0, 2.0),
        Coord::new(2.0, 2.0),
        Coord::new(1.0, 1.0),
    ]);
    let geometries = vec![
        FeatureGeometry::Point(Point::new(0.5, 0.25)),
        FeatureGeometry::LineString(LineString::new(square(10.0, 0.0, 3.0))),
        FeatureGeometry::Polygon(Polygon::new(Ring::new(square(20.0, 0.0, 4.0)), vec![hole])),
        FeatureGeometry::MultiPoint(MultiPoint::new(vec![
            Point::new(30.0, 1.0),
            Point::new(31.0, 2.0),
        ])),
        FeatureGeometry::MultiLineString(MultiLineString::new(vec![
            LineString::new(square(40.0, 0.0, 1.0)),
            LineString::new(square(42.0, 0.0, 1.0)),
        ])),
        FeatureGeometry::MultiPolygon(MultiPolygon::new(vec![
            Polygon::from_coords(&square(50.0, 0.0, 1.0)),
            Polygon::from_coords(&square(52.0, 0.0, 1.0)),
        ])),
    ];
    geometries
        .into_iter()
        .enumerate()
        .map(|(index, geometry)| {
            let mut properties = HashMap::from([
                ("integer".to_string(), json!(index as i64 - 3)),
                (
                    "wide_integer".to_string(),
                    json!(index as i64 * 1_000_000_000_000),
                ),
                ("real".to_string(), json!(index as f64 + 0.5)),
                ("integer_and_real".to_string(), json!(index)),
                ("flag".to_string(), json!(index % 2 == 0)),
                ("text".to_string(), json!(format!("feature {index}"))),
                ("nothing".to_string(), Value::Null),
            ]);
            if index == 2 {
                properties.insert("integer_and_real".to_string(), json!(2.5));
                properties.remove("text");
            }
            VectorFeature {
                id: index as u64,
                geometry,
                properties,
            }
        })
        .collect()
}

#[tokio::test]
async fn a_mixed_layer_keeps_its_geometries_and_typed_properties() {
    let dir = tempfile::tempdir().unwrap();
    let features = mixed_features();
    let crs = Crs::from_epsg(32632).unwrap();
    let src = FlatgeobufSrc::open_path(write_file(dir.path(), &features, &crs), None).unwrap();
    assert_eq!(src.crs(), &crs);
    assert_eq!(src.layer(), "cells");
    assert_eq!(src.ogr_geometry_type(), "Geometry");
    assert_eq!(src.features_count(), features.len() as u64);
    let field_types: BTreeMap<&str, &str> = src.ogr_field_types().unwrap().into_iter().collect();
    assert_eq!(
        field_types,
        BTreeMap::from([
            ("flag", "Integer(Boolean)"),
            ("integer", "Integer"),
            ("integer_and_real", "Real"),
            ("nothing", "String"),
            ("real", "Real"),
            ("text", "String"),
            ("wide_integer", "Integer64"),
        ])
    );

    let everything = Bbox::new(-1e3, -1e3, 1e3, 1e3);
    let chunk = read(&src, everything, src.grid().base_resolution).await;
    let mut read: Vec<&VectorFeature> = chunk.features.iter().collect();
    read.sort_by_key(|feature| feature.properties["integer"].as_i64());
    assert_eq!(read.len(), features.len());
    for (read, written) in read.iter().zip(&features) {
        assert_eq!(read.geometry, written.geometry);
        let mut expected = written.properties.clone();
        expected.entry("text".to_string()).or_insert(Value::Null);
        let integer_and_real = expected.get_mut("integer_and_real").unwrap();
        *integer_and_real = json!(integer_and_real.as_f64().unwrap());
        assert_eq!(read.properties, expected, "feature {}", written.id);
    }
}
