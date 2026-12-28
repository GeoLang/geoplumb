use geoplumb::accuracy::{ClassMeasures, ClassPair, ConfusionMatrix, confusion_matrix};
use geoplumb::caps::ValueKind;
use geoplumb::elements::RasterSrc;
use geoplumb::labels::{Label, labels_from_features};
use geoplumb::{Crs, Engine, Graph};
use terrano_core::{BandedRaster, Raster};
use topoi_core::geojson::read_geojson;

const COLUMNS: usize = 300;
const ROWS: usize = 4;

fn utm_32n() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

// columns 0 to 249 are class 1, 250 to 279 class 2 and the rest class 3, with one nodata pixel in the corner
fn classified() -> RasterSrc {
    let mut classes: Vec<f64> = (0..COLUMNS * ROWS)
        .map(|index| match index % COLUMNS {
            0..250 => 1.0,
            250..280 => 2.0,
            _ => 3.0,
        })
        .collect();
    classes[0] = f64::NAN;
    let band = Raster::from_vec(COLUMNS, ROWS, classes, 1.0, f64::NAN).unwrap();
    RasterSrc::new(
        BandedRaster::new(vec![band]).unwrap(),
        0.0,
        ROWS as f64,
        utm_32n(),
        ValueKind::Categorical,
    )
}

fn rectangle(class: i32, west: usize, east: usize) -> String {
    format!(
        r#"{{"type":"Feature","properties":{{"class":{class}}},"geometry":{{"type":"Polygon","coordinates":[[[{west},2],[{east},2],[{east},4],[{west},4],[{west},2]]]}}}}"#
    )
}

fn labels(features: &[String]) -> Vec<Label> {
    let json = format!(
        r#"{{"type":"FeatureCollection","features":[{}]}}"#,
        features.join(",")
    );
    labels_from_features(
        &read_geojson(&json).unwrap(),
        "class",
        i32::MIN..=i32::MAX,
        &utm_32n(),
        &utm_32n(),
    )
    .unwrap()
}

async fn matrix(features: &[String]) -> geoplumb::Result<ConfusionMatrix> {
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(classified()));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    confusion_matrix(&engine, node, &labels(features), None).await
}

#[tokio::test]
async fn labelled_pixels_are_counted_across_chunks_without_nodata() {
    let point = r#"{"type":"Feature","properties":{"class":0},"geometry":{"type":"Point","coordinates":[299.5,0.5]}}"#;
    let matrix = matrix(&[
        rectangle(1, 0, 260),
        rectangle(2, 260, 290),
        point.to_string(),
    ])
    .await
    .unwrap();
    let pixels = |reference, classified| {
        matrix.pixels(ClassPair {
            reference,
            classified,
        })
    };
    assert_eq!(
        [
            pixels(1, 1),
            pixels(1, 2),
            pixels(2, 2),
            pixels(2, 3),
            pixels(0, 3),
            pixels(2, 1),
        ],
        [499, 20, 40, 20, 1, 0]
    );
    assert_eq!(matrix.pixels_outside_reference_classes(), 21);

    let measures = matrix.measures(&matrix.reference_classes());
    let class = |class, precision, recall, f_score| ClassMeasures {
        class,
        precision,
        recall,
        f_score,
    };
    let recall = 499.0 / 519.0;
    let precision = 40.0 / 60.0;
    assert_eq!(
        measures.per_class,
        [
            class(0, 0.0, 0.0, 0.0),
            class(1, 1.0, recall, 2.0 * recall / (recall + 1.0)),
            class(2, precision, 1.0, 2.0 * precision / (1.0 + precision)),
        ]
    );
    let agreement = 539.0 / 559.0;
    let chance = (519.0 * 499.0 + 40.0 * 60.0) / (559.0 * 559.0);
    assert_eq!(measures.overall_accuracy, agreement);
    assert!((measures.kappa - (agreement - chance) / (1.0 - chance)).abs() < 1e-12);
}

#[tokio::test]
async fn labels_off_the_raster_fail() {
    let error = matrix(&[rectangle(1, 1000, 1010)]).await.unwrap_err();
    assert!(error.to_string().contains("no labelled pixel"), "{error}");
}
