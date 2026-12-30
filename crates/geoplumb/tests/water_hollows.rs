use std::f64::consts::PI;

use geoplumb::caps::ValueKind;
use geoplumb::elements::{CogSrc, HollowDepth, HollowSearch, RasterSrc, WaterHollows};
use geoplumb::{Bbox, Chunk, Crs, Engine, Error, Graph, Transform, VectorFeature, WindowReq};
use terrano_core::{BandedRaster, CogParams, Raster, SampleFormat, write_cog};
use topoi_core::geojson::FeatureGeometry;

const WEST: f64 = 380_000.0;
const NORTH: f64 = 5_170_000.0;
const CELL: f64 = 2.0;
const SIDE: usize = 600;

fn utm_32n() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

fn extent() -> Bbox {
    let side = SIDE as f64 * CELL;
    Bbox::new(WEST, NORTH - side, WEST + side, NORTH)
}

fn search(smallest_cubic_metres: f64) -> HollowSearch {
    HollowSearch {
        crs: utm_32n(),
        region: extent(),
        smallest_cubic_metres,
    }
}

fn engine_over(
    crs: Crs,
    height: impl Fn(usize, usize) -> f64,
    element: Box<dyn Transform>,
) -> Result<(Engine, geoplumb::NodeId), Error> {
    let heights = (0..SIDE * SIDE).map(|index| height(index % SIDE, index / SIDE));
    let dem = Raster::from_vec(SIDE, SIDE, heights.collect(), CELL, f64::NAN).unwrap();
    let dem = BandedRaster::new(vec![dem]).unwrap();
    let mut graph = Graph::new();
    let source = RasterSrc::new(dem, WEST, NORTH, crs, ValueKind::Continuous);
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, element);
    Ok((Engine::new(graph, 256 << 20)?, node))
}

async fn pulled(engine: &Engine, node: geoplumb::NodeId, bbox: Bbox) -> Result<Chunk, Error> {
    let window = WindowReq {
        bbox,
        resolution: CELL,
        time: None,
    };
    engine.pull(node, window).await
}

fn number(feature: &VectorFeature, property: &str) -> f64 {
    feature.properties[property].as_f64().unwrap()
}

const CONE_RADIUS_CELLS: f64 = 100.0;
const CONE_DEPTH: f64 = 10.0;

fn metres_below_the_rim(column: usize, row: usize) -> f64 {
    let from_middle = (column as f64 - 150.0).hypot(row as f64 - 150.0);
    CONE_DEPTH * (1.0 - from_middle / CONE_RADIUS_CELLS).max(0.0)
}

fn cone(column: usize, row: usize) -> f64 {
    500.0 - metres_below_the_rim(column, row)
}

#[tokio::test]
async fn a_cone_holds_a_third_of_its_cylinder() {
    let element = Box::new(WaterHollows::new(search(10.0)));
    let (engine, node) = engine_over(utm_32n(), cone, element).unwrap();
    let chunk = pulled(&engine, node, extent()).await.unwrap();
    let whole = chunk.into_vector().unwrap().dissolve();
    let [hollow, spill] = whole.features.as_slice() else {
        panic!("{:?}", whole.features);
    };
    let square_metres = PI * (CONE_RADIUS_CELLS * CELL).powi(2);
    let cubic_metres = square_metres * CONE_DEPTH / 3.0;
    assert!((number(hollow, "square_metres") / square_metres - 1.0).abs() < 0.005);
    assert!((number(hollow, "cubic_metres") / cubic_metres - 1.0).abs() < 0.001);
    assert!((number(hollow, "mean_depth") / (CONE_DEPTH / 3.0) - 1.0).abs() < 0.005);
    assert_eq!(number(hollow, "greatest_depth"), CONE_DEPTH);
    assert_eq!(number(hollow, "water_level"), 500.0);
    assert_eq!(number(spill, "spill_of_hollow"), 1.0);
}

#[tokio::test]
async fn cells_in_feet_give_square_and_cubic_metres() {
    let feet = Crs::from_epsg(2263).unwrap();
    let search = HollowSearch {
        crs: feet.clone(),
        ..search(10.0)
    };
    let (engine, node) = engine_over(feet, cone, Box::new(WaterHollows::new(search))).unwrap();
    let chunk = pulled(&engine, node, extent()).await.unwrap();
    let hollow = &chunk.vector().unwrap().dissolve().features[0];
    // 200 feet
    let radius_metres = 60.96;
    let cubic_metres = PI * radius_metres * radius_metres * CONE_DEPTH / 3.0;
    assert!((number(hollow, "cubic_metres") / cubic_metres - 1.0).abs() < 0.001);
}

#[test]
fn two_searches_with_other_settings_have_other_identities() {
    let identities = |smallest_cubic_metres: f64| {
        let search = search(smallest_cubic_metres);
        [
            WaterHollows::new(search.clone()).identity(),
            HollowDepth::new(search).identity(),
        ]
    };
    let [outlines, depth] = identities(10.0);
    let [other_outlines, other_depth] = identities(20.0);
    assert_ne!(outlines, other_outlines);
    assert_ne!(depth, other_depth);
    assert_ne!(outlines, depth);
}

#[tokio::test]
async fn depths_pulled_in_tiles_are_those_of_the_whole_and_sum_to_the_volume() {
    let element = Box::new(HollowDepth::new(search(10.0)));
    let (engine, node) = engine_over(utm_32n(), cone, element).unwrap();
    let whole = pulled(&engine, node, extent()).await.unwrap();
    let whole = whole.into_raster().unwrap();
    let depths = whole.bands.band(0).unwrap().to_raster().unwrap();
    let part = Bbox::new(
        WEST + 130.0 * CELL,
        NORTH - 180.0 * CELL,
        WEST + 170.0 * CELL,
        NORTH - 120.0 * CELL,
    );
    let tile = pulled(&engine, node, part).await.unwrap();
    let tile = tile.into_raster().unwrap();
    let tile = tile.bands.band(0).unwrap().to_raster().unwrap();
    assert_eq!((tile.width(), tile.height()), (40, 60));
    for (index, depth) in tile.data().iter().enumerate() {
        let (column, row) = (130 + index % 40, 120 + index / 40);
        assert_eq!(*depth, depths.get(row, column).unwrap());
        assert!((depth - metres_below_the_rim(column, row)).abs() < 1e-4);
    }
    assert!(depths.get(10, 10).unwrap().is_nan());
    let wet = depths.data().iter().filter(|depth| depth.is_finite());
    let cubic_metres = wet.sum::<f64>() * CELL * CELL;
    let of_cone = PI * (CONE_RADIUS_CELLS * CELL).powi(2) * CONE_DEPTH / 3.0;
    assert!((cubic_metres / of_cone - 1.0).abs() < 0.001);
}

#[tokio::test]
async fn ground_below_sea_level_ends_at_the_edge_of_a_raster_without_nodata() {
    const SIDE: usize = 40;
    let heights = (0..SIDE * SIDE).map(|index| match (index % SIDE, index / SIDE) {
        (10..20, 10..20) => -8.0,
        _ => -5.0,
    });
    let dem = Raster::from_vec(SIDE, SIDE, heights.collect(), CELL, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: utm_32n().geo_keys().unwrap().unwrap(),
        origin_x: WEST,
        origin_y: NORTH,
        pixel_width: CELL,
        pixel_height: CELL,
        format: SampleFormat::I16,
        nodata: None,
        ..CogParams::default()
    };
    let mut file = Vec::new();
    write_cog(&dem, &params, &mut file).unwrap();
    let source = CogSrc::open(&*file.leak(), ValueKind::Continuous, None).unwrap();
    let side = SIDE as f64 * CELL;
    let around = Bbox::new(WEST, NORTH - side, WEST + side, NORTH).expand(10.0 * CELL);
    let search = HollowSearch {
        region: around,
        ..search(10.0)
    };
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, Box::new(WaterHollows::new(search)));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let whole = pulled(&engine, node, around).await.unwrap();
    let whole = whole.into_vector().unwrap().dissolve();
    // the hollow and its spill point
    assert_eq!(whole.features.len(), 2);
    let cubic_metres = number(&whole.features[0], "cubic_metres");
    assert!((cubic_metres / (100.0 * CELL * CELL * 3.0) - 1.0).abs() < 1e-9);
}

#[tokio::test]
async fn too_many_hollows_are_refused_and_the_volume_that_fits_is_named() {
    // 89401 pits with 4 corners and 4 cubic metres for each metre of depth, the first 66976 are the shallow ones
    for (shallow, deep, fitting) in [(1.0, 5.0, 10.0), (5.0, 50.0, 100.0)] {
        let pits = |column: usize, row: usize| match (column % 2, row % 2) {
            (1, 1) if row < 448 => 500.0 - shallow,
            (1, 1) => 500.0 - deep,
            _ => 500.0,
        };
        let hollows_from = async |smallest_cubic_metres: f64| {
            let element = Box::new(WaterHollows::new(search(smallest_cubic_metres)));
            let (engine, node) = engine_over(utm_32n(), pits, element).unwrap();
            pulled(&engine, node, extent()).await
        };
        let error = hollows_from(0.0).await.unwrap_err().to_string();
        assert!(error.contains("357604 points"), "{error}");
        let advice = format!("raise the smallest hollow that counts to {fitting} m³");
        assert!(error.contains(&advice), "{error}");
        let chunk = hollows_from(fitting).await.unwrap();
        let hollows = chunk.vector().unwrap().features.iter();
        let hollows = hollows.filter(|feature| feature.properties.contains_key("cubic_metres"));
        assert_eq!(hollows.count(), 89401 - 66976);
    }
}

#[tokio::test]
async fn of_more_than_1000_gaps_all_are_counted_and_the_one_in_a_pit_has_a_point() {
    // 1200 gaps on level ground before a pit with a gap
    let heights = |column: usize, row: usize| match (column, row) {
        (505, 505) => f64::NAN,
        (504, 506) => 494.0,
        (500..510, 500..510) => 495.0,
        (10..130, 10..100) if column % 3 == 1 && row % 3 == 1 => f64::NAN,
        _ => 500.0,
    };
    let element = Box::new(WaterHollows::new(search(10.0)));
    let (engine, node) = engine_over(utm_32n(), heights, element).unwrap();
    let chunk = pulled(&engine, node, extent()).await.unwrap();
    let gaps = &chunk.vector().unwrap().features;
    assert_eq!(gaps.len(), 1000);
    let in_pit = &gaps[0];
    assert_eq!(number(in_pit, "gaps_in_all"), 1201.0);
    assert_eq!(number(in_pit, "gaps_in_hollows"), 1.0);
    let cubic_metres = (98.0 * 5.0 + 2.0 * 6.0) * CELL * CELL;
    assert!((number(in_pit, "cubic_metres_when_closed") / cubic_metres - 1.0).abs() < 1e-9);
    let FeatureGeometry::Point(place) = &in_pit.geometry else {
        panic!("{in_pit:?}");
    };
    assert_eq!(
        (place.0.x, place.0.y),
        (WEST + 504.5 * CELL, NORTH - 506.5 * CELL)
    );
}

#[test]
fn a_crs_without_ground_distances_and_a_volume_below_zero_are_refused() {
    let refusal = |search: HollowSearch| {
        let element = Box::new(WaterHollows::new(search));
        match engine_over(utm_32n(), cone, element) {
            Ok(_) => panic!("not refused"),
            Err(error) => error.to_string(),
        }
    };
    let in_crs = |crs: Crs| HollowSearch {
        crs,
        ..search(10.0)
    };
    assert!(refusal(in_crs(Crs::wgs84())).contains("needs a projected crs"));
    assert!(refusal(in_crs(Crs::web_mercator())).contains("needs ground distances"));
    assert!(refusal(search(-1.0)).contains("not a volume"));
}
