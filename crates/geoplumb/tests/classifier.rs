use geoplumb::classifier::{
    TRAINING_CLASS_CODES, TrainingSamples, accuracy_on_held_out_labels, train_forest,
    training_samples,
};
use geoplumb::elements::{RasterSrc, Reproject};
use geoplumb::labels::{Label, labels_from_features};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, RasterChunk, WindowReq};
use terrano_core::{BandedRaster, Raster};
use topoi_core::geojson::read_geojson;

const SIZE: usize = 64;
const ORIGIN_X: f64 = 500_000.0;
const ORIGIN_Y: f64 = 5_200_000.0;
fn utm_32n() -> Crs {
    Crs::from_epsg(32632).unwrap()
}
const NODATA_PIXEL: (usize, usize) = (5, 5);

fn image() -> RasterSrc {
    // the left half is bright in band 0 and the right half in band 1
    let mut first = Vec::with_capacity(SIZE * SIZE);
    let mut second = Vec::with_capacity(SIZE * SIZE);
    for row in 0..SIZE {
        for column in 0..SIZE {
            let ripple = ((row * 7 + column * 3) % 11) as f64 / 10.0;
            let left = column < SIZE / 2;
            first.push(if left { 10.0 } else { 1.0 } + ripple);
            second.push(if left { 1.0 } else { 10.0 } + ripple);
        }
    }
    first[NODATA_PIXEL.1 * SIZE + NODATA_PIXEL.0] = f64::NAN;
    let bands = vec![
        Raster::from_vec(SIZE, SIZE, first, 1.0, f64::NAN).unwrap(),
        Raster::from_vec(SIZE, SIZE, second, 1.0, f64::NAN).unwrap(),
    ];
    RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        utm_32n(),
        geoplumb::caps::ValueKind::Continuous,
    )
}

fn x(column: f64) -> f64 {
    ORIGIN_X + column
}

fn y(row: f64) -> f64 {
    ORIGIN_Y - row
}

fn square(class: u64, columns: (f64, f64), rows: (f64, f64)) -> String {
    let (west, east) = (x(columns.0), x(columns.1));
    let (north, south) = (y(rows.0), y(rows.1));
    format!(
        r#"{{"type":"Feature","properties":{{"class":{class}}},"geometry":{{"type":"Polygon","coordinates":[[[{west},{south}],[{east},{south}],[{east},{north}],[{west},{north}],[{west},{south}]]]}}}}"#
    )
}

fn point(class: u64, column: f64, row: f64) -> String {
    format!(
        r#"{{"type":"Feature","properties":{{"class":{class}}},"geometry":{{"type":"Point","coordinates":[{},{}]}}}}"#,
        x(column),
        y(row)
    )
}

fn labels(features: &[String]) -> geoplumb::Result<Vec<Label>> {
    let json = format!(
        r#"{{"type":"FeatureCollection","features":[{}]}}"#,
        features.join(",")
    );
    labels_from_features(
        &read_geojson(&json).unwrap(),
        "class",
        TRAINING_CLASS_CODES,
        &utm_32n(),
        &utm_32n(),
    )
}

fn half_labels() -> Vec<Label> {
    // class 1 is a polygon of 18 by 20 pixels on the left, class 2 is five points on the right
    let mut features = vec![square(1, (2.0, 20.0), (30.0, 50.0))];
    for i in 0..5 {
        features.push(point(2, 40.5 + 3.0 * i as f64, 10.5 + 7.0 * i as f64));
    }
    labels(&features).unwrap()
}

fn training_engine() -> (Engine, NodeId) {
    let mut graph = Graph::new();
    let source = graph.add_source(Box::new(image()));
    let node = graph.add_transform(
        source,
        Box::new(Reproject::onto_grid(utm_32n(), 0.0, 0.0, 1.0, None)),
    );
    (Engine::new(graph, 64 << 20).unwrap(), node)
}

async fn samples(
    labels: &[Label],
    max_samples_per_class: usize,
) -> geoplumb::Result<TrainingSamples> {
    let (engine, node) = training_engine();
    training_samples(&engine, node, labels, max_samples_per_class, 7).await
}

fn whole_image() -> Bbox {
    Bbox::new(x(0.0), y(SIZE as f64), x(SIZE as f64), y(0.0))
}

async fn classify(resolution: f64) -> RasterChunk {
    let trained = train_forest(samples(&half_labels(), 5000).await.unwrap(), 20, 7).unwrap();
    let mut graph = Graph::new();
    let source = graph.add_source(Box::new(image()));
    let node = graph.add_transform(source, Box::new(trained.classifier));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let chunk = engine
        .pull(
            node,
            WindowReq {
                bbox: whole_image(),
                resolution,
                time: None,
            },
        )
        .await
        .unwrap();
    chunk.raster().unwrap().clone()
}

#[tokio::test]
async fn the_forest_classifies_each_half_as_its_labels() {
    let classes = classify(1.0).await;
    let band = classes.bands.band(0).unwrap().to_raster().unwrap();
    assert_eq!(band.width(), SIZE);
    for row in 0..SIZE {
        for column in 0..SIZE {
            let value = band.data()[row * SIZE + column];
            if (column, row) == NODATA_PIXEL {
                assert!(band.is_nodata(value), "nodata pixel classified as {value}");
                continue;
            }
            let expected = if column < SIZE / 2 { 1.0 } else { 2.0 };
            assert_eq!(value, expected, "pixel column {column} row {row}");
        }
    }
}

#[tokio::test]
async fn pulls_coarser_than_twice_the_training_resolution_are_nodata() {
    let classes = classify(4.0).await;
    let band = classes.bands.band(0).unwrap().to_raster().unwrap();
    assert!(band.data().iter().all(|value| band.is_nodata(*value)));
}

#[test]
fn an_accuracy_on_held_out_labels_is_not_that_of_the_pixels_beside_them() {
    // each label has a brightness of its own, between two of the other class
    const LABELS: usize = 10;
    const PIXELS: usize = 40;
    let samples = TrainingSamples {
        values: (0..LABELS * PIXELS)
            .map(|pixel| 100.0 * (pixel / PIXELS) as f64 + (pixel % 7) as f64)
            .collect(),
        classes: (0..LABELS * PIXELS)
            .map(|pixel| (pixel / PIXELS % 2) as u8)
            .collect(),
        labels: (0..LABELS * PIXELS).map(|pixel| pixel / PIXELS).collect(),
        bands: 1,
        resolution: 1.0,
    };
    let held_out = accuracy_on_held_out_labels(&samples, 50, 0).unwrap();
    // the first label beside the third and the last beside the eighth
    assert_eq!(held_out.overall, Some(0.2));
    let trained = train_forest(samples, 50, 0).unwrap();
    assert_eq!(trained.out_of_bag.overall, Some(1.0));
}

#[test]
fn a_label_without_another_of_its_class_is_not_held_out() {
    let samples = TrainingSamples {
        values: vec![1.0, 2.0, 1.0, 2.0, 9.0, 8.0],
        classes: vec![3, 3, 3, 3, 5, 5],
        labels: vec![0, 0, 1, 1, 2, 2],
        bands: 1,
        resolution: 1.0,
    };
    let held_out = accuracy_on_held_out_labels(&samples, 20, 0).unwrap();
    let classes: Vec<u8> = held_out.per_class.iter().map(|of| of.class).collect();
    assert_eq!(classes, [3]);
    assert_eq!(held_out.per_class[0].samples, 4);
}

#[tokio::test]
async fn each_class_keeps_at_most_max_samples_per_class() {
    let samples = samples(&half_labels(), 25).await.unwrap();
    let count = |class: u8| samples.classes.iter().filter(|c| **c == class).count();
    assert_eq!(count(1), 25);
    assert_eq!(count(2), 5);
    assert_eq!(samples.values.len(), samples.classes.len() * 2);
}

#[tokio::test]
async fn a_class_with_no_image_pixels_fails_training() {
    let mut features = vec![square(1, (2.0, 20.0), (30.0, 50.0))];
    features.push(point(3, SIZE as f64 + 40.5, 10.5));
    let Err(error) = samples(&labels(&features).unwrap(), 5000).await else {
        panic!("a class outside the image trained");
    };
    let message = error.to_string();
    assert!(
        message.contains("class 3: 1 features, 0 pixels"),
        "{message}"
    );
}

#[test]
fn labels_are_points_or_polygons_with_codes_from_0_to_254() {
    let line = format!(
        r#"{{"type":"Feature","properties":{{"class":1}},"geometry":{{"type":"LineString","coordinates":[[{},{}],[{},{}]]}}}}"#,
        x(1.0),
        y(1.0),
        x(5.0),
        y(5.0)
    );
    let refusals = [
        (line, "points or polygons"),
        (point(255, 1.5, 1.5), "not a class code"),
        (
            point(1, 1.5, 1.5).replace(r#""class":1"#, r#""class":1.5"#),
            "not a class code",
        ),
        (
            point(1, 1.5, 1.5).replace("class", "kind"),
            "has no class property",
        ),
    ];
    for (feature, expected) in refusals {
        let Err(error) = labels(&[feature]) else {
            panic!("a label that should fail was read");
        };
        let message = error.to_string();
        assert!(message.contains(expected), "{message}");
    }
}
