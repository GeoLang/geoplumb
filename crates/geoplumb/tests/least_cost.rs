use std::f64::consts::SQRT_2;

use geoplumb::caps::ValueKind;
use geoplumb::elements::{CumulativeCost, LeastCostPath, LeastCostSearch, RasterSrc, TravelCost};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId, Transform, VectorFeature, WindowReq};
use terrano_core::{BandedRaster, Raster};
use topoi_core::Coord;
use topoi_core::geojson::FeatureGeometry;

const CELL: f64 = 10.0;
const WEST: f64 = 500_000.0;
const NORTH: f64 = 5_100_000.0;
const SIDE: usize = 24;
const WALL_COLUMN: usize = 12;
const GAP_ROW: usize = 20;

fn center(row: usize, column: usize) -> Coord {
    Coord::new(
        WEST + (column as f64 + 0.5) * CELL,
        NORTH - (row as f64 + 0.5) * CELL,
    )
}

fn cells(row0: usize, column0: usize, row1: usize, column1: usize) -> Bbox {
    Bbox::new(
        WEST + column0 as f64 * CELL,
        NORTH - row1 as f64 * CELL,
        WEST + column1 as f64 * CELL,
        NORTH - row0 as f64 * CELL,
    )
}

fn wall_with_a_gap(row: usize, column: usize) -> f64 {
    if column == WALL_COLUMN && row != GAP_ROW {
        f64::NAN
    } else {
        3.0
    }
}

fn search(travel_cost: TravelCost, crs: u32) -> LeastCostSearch {
    LeastCostSearch {
        crs: Crs::from_epsg(crs).unwrap(),
        region: cells(0, 0, SIDE, SIDE),
        starts: vec![center(GAP_ROW, 2)],
        travel_cost,
    }
}

fn engine_over(
    crs: u32,
    value: impl Fn(usize, usize) -> f64,
    element: Box<dyn Transform>,
) -> geoplumb::Result<(Engine, NodeId)> {
    let values = (0..SIDE * SIDE)
        .map(|index| value(index / SIDE, index % SIDE))
        .collect();
    let raster = Raster::from_vec(SIDE, SIDE, values, CELL, f64::NAN).unwrap();
    let mut graph = Graph::new();
    let source = graph.add_source(Box::new(RasterSrc::new(
        BandedRaster::new(vec![raster]).unwrap(),
        WEST,
        NORTH,
        Crs::from_epsg(crs).unwrap(),
        ValueKind::Continuous,
    )));
    let node = graph.add_transform(source, element);
    Ok((Engine::new(graph, 64 << 20)?, node))
}

async fn pull(engine: &Engine, node: NodeId, bbox: Bbox) -> geoplumb::Result<Chunk> {
    let request = WindowReq {
        bbox,
        resolution: CELL,
        time: None,
    };
    engine.pull(node, request).await
}

async fn costs(engine: &Engine, node: NodeId, bbox: Bbox) -> Vec<f64> {
    let chunk = pull(engine, node, bbox).await.unwrap();
    let raster = chunk.into_raster().unwrap();
    raster
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .into_owned()
        .into_data()
}

async fn path(engine: &Engine, node: NodeId, bbox: Bbox) -> Vec<VectorFeature> {
    let chunk = pull(engine, node, bbox).await.unwrap();
    chunk.into_vector().unwrap().features
}

fn close(found: f64, expected: f64) -> bool {
    (found - expected).abs() < 1e-9
}

#[tokio::test]
async fn cost_goes_through_the_gap_of_a_nodata_wall_pulled_whole_or_in_part() {
    let element = CumulativeCost::new(search(TravelCost::PerCrsUnit, 32632));
    let (engine, node) = engine_over(32632, wall_with_a_gap, Box::new(element)).unwrap();
    let whole = costs(&engine, node, cells(0, 0, SIDE, SIDE)).await;
    let at = |row: usize, column: usize| whole[row * SIDE + column];
    assert_eq!(at(GAP_ROW, 2), 0.0);
    assert!(close(at(GAP_ROW, 22), 20.0 * CELL * 3.0));
    assert!(at(0, WALL_COLUMN).is_nan());
    // ten cells to the gap, a diagonal past the end of the wall and nine rows up behind it
    let behind_the_wall = (10.0 + SQRT_2 + 9.0) * CELL * 3.0;
    assert!(close(at(GAP_ROW - 10, WALL_COLUMN + 1), behind_the_wall));

    let part = costs(&engine, node, cells(5, 10, 9, 20)).await;
    let cut: Vec<f64> = (5..9)
        .flat_map(|row| (10..20).map(move |column| at(row, column)))
        .collect();
    assert_eq!(format!("{part:?}"), format!("{cut:?}"));
    let past_the_region = costs(&engine, node, cells(0, SIDE, 4, SIDE + 4)).await;
    assert!(past_the_region.iter().all(|cost| cost.is_nan()));
}

#[tokio::test]
async fn a_path_runs_from_the_start_through_the_gap_to_the_destination() {
    let destination = center(GAP_ROW, 20);
    let element = LeastCostPath::new(search(TravelCost::PerCrsUnit, 32632), destination);
    let (engine, node) = engine_over(32632, wall_with_a_gap, Box::new(element)).unwrap();
    let features = path(&engine, node, cells(0, 0, SIDE, SIDE)).await;
    assert_eq!(features.len(), 1);
    let FeatureGeometry::LineString(line) = &features[0].geometry else {
        panic!("{:?}", features[0].geometry);
    };
    let vertices: Vec<[f64; 2]> = line.coords().iter().map(|at| [at.x, at.y]).collect();
    let expected: Vec<[f64; 2]> = (2..=20)
        .map(|column| center(GAP_ROW, column))
        .map(|at| [at.x, at.y])
        .collect();
    assert_eq!(vertices, expected);
    let total = features[0].properties["cost"].as_f64().unwrap();
    assert!(close(total, 18.0 * CELL * 3.0), "{total}");

    let west_part = path(&engine, node, cells(0, 0, SIDE, 8)).await;
    assert_eq!(west_part[0].properties["cost"].as_f64(), Some(total));
    let clear_of_the_line = path(&engine, node, cells(0, 0, 8, SIDE)).await;
    assert!(clear_of_the_line.is_empty());
}

#[tokio::test]
async fn walking_time_is_in_seconds_over_a_grid_in_feet() {
    const NEW_YORK_LONG_ISLAND_FEET: u32 = 2263;
    let element = CumulativeCost::new(search(TravelCost::WalkingTime, NEW_YORK_LONG_ISLAND_FEET));
    let flat = |_, _| 100.0;
    let (engine, node) = engine_over(NEW_YORK_LONG_ISLAND_FEET, flat, Box::new(element)).unwrap();
    let seconds = costs(&engine, node, cells(0, 0, SIDE, SIDE)).await;
    let metres = 10.0 * CELL * 1200.0 / 3937.0;
    let found = seconds[GAP_ROW * SIDE + 12];
    assert!((found - metres * 0.72).abs() < 1e-6, "{found}");
}

#[tokio::test]
async fn a_destination_behind_a_closed_wall_fails_the_pull() {
    let closed_wall = |_, column| if column == WALL_COLUMN { f64::NAN } else { 1.0 };
    for (destination, reason) in [
        (center(GAP_ROW, 20), "separate the destination"),
        (center(GAP_ROW, WALL_COLUMN), "on a nodata cell"),
    ] {
        let element = LeastCostPath::new(search(TravelCost::PerCrsUnit, 32632), destination);
        let (engine, node) = engine_over(32632, closed_wall, Box::new(element)).unwrap();
        let error = pull(&engine, node, cells(0, 0, SIDE, SIDE))
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn a_search_no_answer_fits_is_refused_before_a_pull() {
    let utm = search(TravelCost::PerCrsUnit, 32632);
    let refused = [
        (
            search(TravelCost::PerCrsUnit, 4326),
            "needs a projected crs",
        ),
        (search(TravelCost::WalkingTime, 3857), "web mercator"),
        (
            LeastCostSearch {
                starts: Vec::new(),
                ..utm.clone()
            },
            "needs a start",
        ),
        (
            LeastCostSearch {
                starts: vec![center(0, SIDE)],
                ..utm.clone()
            },
            "outside the region",
        ),
    ];
    for (search, reason) in refused {
        let crs = search.crs.epsg().unwrap();
        let element = Box::new(CumulativeCost::new(search));
        let error = engine_over(crs, |_, _| 1.0, element)
            .err()
            .expect(reason)
            .to_string();
        assert!(error.contains(reason), "{error}");
    }
}
