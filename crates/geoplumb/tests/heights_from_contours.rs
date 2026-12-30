use geoplumb::elements::{HeightsFromContours, VecSrc};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, Transform, WindowReq};
use serde_json::{Value, json};

const REGION: Bbox = Bbox {
    min_x: 500_000.0,
    min_y: 5_100_000.0,
    max_x: 501_000.0,
    max_y: 5_100_600.0,
};
const CELL: f64 = 10.0;
const COLUMNS: usize = 100;

fn feature(geometry: Value, height: Value) -> Value {
    json!({ "type": "Feature", "properties": { "elev": height }, "geometry": geometry })
}

// ground that rises by 1 m in 5 to the east, with a contour every 20 m that bends 8 m to both sides
fn contour(height: f64) -> Value {
    let x = REGION.min_x + 5.0 * height;
    let bent = (0..=300).map(|step| {
        let along = f64::from(step) * 2.0;
        [x + bend(along), REGION.min_y + along]
    });
    let places: Vec<[f64; 2]> = bent.collect();
    feature(
        json!({ "type": "LineString", "coordinates": places }),
        json!(height),
    )
}

fn bend(along: f64) -> f64 {
    8.0 * (along / 40.0).sin()
}

fn contours() -> Vec<Value> {
    (1..=9)
        .map(|step| contour(20.0 * f64::from(step)))
        .collect()
}

fn graph(features: Vec<Value>, crs: Crs) -> (Graph, NodeId) {
    let collection = json!({ "type": "FeatureCollection", "features": features });
    let mut graph = Graph::new();
    let source = VecSrc::from_geojson(&collection.to_string(), crs.clone()).unwrap();
    let source = source.on_grid(REGION.min_x, REGION.max_y, CELL);
    let source = graph.add_source(Box::new(source));
    let element = HeightsFromContours::new("elev".to_string(), crs, REGION, CELL).unwrap();
    let node = graph.add_transform(source, Box::new(element));
    (graph, node)
}

fn utm() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

async fn pulled(features: Vec<Value>, bbox: Bbox, resolution: f64) -> geoplumb::Result<Vec<f64>> {
    let (graph, node) = graph(features, utm());
    let engine = Engine::new(graph, 16 << 20).unwrap();
    let request = WindowReq {
        bbox,
        resolution,
        time: None,
    };
    let chunk = engine.pull(node, request).await?.into_raster()?;
    let band = chunk.bands.band(0).unwrap().to_raster()?;
    Ok(band.data().to_vec())
}

fn expected(column: usize, row: usize, cell: f64) -> f64 {
    let along = REGION.height() - (row as f64 + 0.5) * cell;
    ((column as f64 + 0.5) * cell - bend(along)) / 5.0
}

#[tokio::test]
async fn heights_follow_the_contours_inside_the_ground_they_enclose() {
    let whole = pulled(contours(), REGION, CELL).await.unwrap();
    assert_eq!(whole.len(), COLUMNS * 60);
    for (cell, height) in whole.iter().enumerate() {
        let (row, column) = (cell / COLUMNS, cell % COLUMNS);
        match column {
            // the first and the last contour are at 100 and 900 m
            0..9 | 91.. => assert!(height.is_nan(), "{height} in column {column}"),
            11..89 => {
                let expected = expected(column, row, CELL);
                assert!((height - expected).abs() < 0.5, "{height} not {expected}");
            }
            _ => {}
        }
    }

    let window = Bbox::new(500_200.0, 5_100_100.0, 500_500.0, 5_100_300.0);
    let part = pulled(contours(), window, CELL).await.unwrap();
    let of_whole: Vec<f64> = (30..50)
        .flat_map(|row| whole[row * COLUMNS + 20..row * COLUMNS + 50].to_vec())
        .collect();
    assert_eq!(part, of_whole);
}

#[tokio::test]
async fn coarse_cells_are_made_from_every_corner_of_the_contours() {
    let coarse = pulled(contours(), REGION, 2.0 * CELL).await.unwrap();
    for (cell, height) in coarse.iter().enumerate() {
        let (row, column) = (cell / 50, cell % 50);
        if (6..44).contains(&column) {
            let expected = expected(column, row, 2.0 * CELL);
            assert!((height - expected).abs() < 0.6, "{height} not {expected}");
        }
    }
}

#[tokio::test]
async fn a_point_with_a_height_lifts_the_ground() {
    let place = json!({ "type": "Point", "coordinates": [500_555.0, 5_100_305.0] });
    let mut features = contours();
    features.push(feature(place, json!(130)));
    let whole = pulled(features, REGION, CELL).await.unwrap();
    let height = whole[29 * COLUMNS + 55];
    assert!((height - 130.0).abs() < 0.5, "{height}");
}

#[tokio::test]
async fn features_without_a_height_and_areas_are_refused() {
    let line = json!({ "type": "LineString", "coordinates": [[500_100.0, 5_100_100.0], [500_200.0, 5_100_100.0]] });
    let mut features = contours();
    features.push(feature(line, Value::Null));
    let refused = pulled(features, REGION, CELL).await.unwrap_err();
    assert!(
        refused.to_string().contains("no number in elev"),
        "{refused}"
    );

    let ring = [
        [500_100.0, 5_100_100.0],
        [500_200.0, 5_100_100.0],
        [500_200.0, 5_100_200.0],
        [500_100.0, 5_100_100.0],
    ];
    let area = json!({ "type": "Polygon", "coordinates": [ring] });
    let refused = pulled(vec![feature(area, json!(5))], REGION, CELL)
        .await
        .unwrap_err();
    assert!(refused.to_string().contains("areas"), "{refused}");
}

#[tokio::test]
async fn contours_that_all_have_one_height_are_refused() {
    let same_height = contours().into_iter().map(|mut contour| {
        contour["properties"]["elev"] = json!(1);
        contour
    });
    let refused = pulled(same_height.collect(), REGION, CELL).await;
    let refused = refused.unwrap_err().to_string();
    assert!(refused.contains("have the height 1,"), "{refused}");
}

#[test]
fn every_setting_is_in_the_identity() {
    let element = |property: &str, region: Bbox, cell: f64| {
        HeightsFromContours::new(property.to_string(), utm(), region, cell).unwrap()
    };
    let larger = REGION.expand(CELL);
    let identities = [
        element("elev", REGION, CELL),
        element("height", REGION, CELL),
        element("elev", larger, CELL),
        element("elev", REGION, 2.0 * CELL),
        element("elev", REGION, CELL).with_margin(500.0),
    ]
    .map(|element| element.identity());
    for (index, identity) in identities.iter().enumerate() {
        assert!(!identities[..index].contains(identity), "{identity}");
    }
}

#[test]
fn heights_over_degrees_are_refused() {
    let (graph, _) = graph(contours(), Crs::wgs84());
    let refused = Engine::new(graph, 16 << 20).err().unwrap();
    assert!(refused.to_string().contains("projected"), "{refused}");
}

#[tokio::test]
async fn contours_just_outside_the_region_count() {
    let across = |height: f64, y: f64| {
        let ends = [[499_975.0, y], [507_025.0, y]];
        feature(
            json!({ "type": "LineString", "coordinates": ends }),
            json!(height),
        )
    };
    let features = vec![
        across(0.0, 5_100_605.0),
        across(30.5, 5_100_300.0),
        across(61.5, 5_099_990.0),
    ];
    let whole = pulled(features, REGION, CELL).await.unwrap();
    for (cell, height) in whole.iter().enumerate() {
        // the first line is one cell above the middle of row 0
        let expected = (cell / COLUMNS) as f64 + 1.0;
        assert!((height - expected).abs() < 0.3, "{height} not {expected}");
    }
}
