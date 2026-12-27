use geoplumb::caps::ValueKind;
use geoplumb::elements::{FloodDepth, RasterSrc};
use geoplumb::{Bbox, Crs, Engine, Error, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, Raster};
use topoi_core::Coord;

const SIDE: usize = 8;
const CELL: f64 = 30.0;
const WEST: f64 = 380_000.0;
const NORTH: f64 = 5_170_000.0;
const WALL_COLUMN: usize = 4;
const HOLE: (usize, usize) = (6, 1);

fn ground(row: usize, column: usize) -> f64 {
    if (row, column) == HOLE {
        f64::NAN
    } else if column == WALL_COLUMN {
        50.0
    } else {
        10.0 + column as f64
    }
}

fn center(row: usize, column: usize) -> Coord {
    Coord::new(
        WEST + (column as f64 + 0.5) * CELL,
        NORTH - (row as f64 + 0.5) * CELL,
    )
}

fn cells_bbox(row: usize, column: usize, side: usize) -> Bbox {
    Bbox::new(
        WEST + column as f64 * CELL,
        NORTH - (row + side) as f64 * CELL,
        WEST + (column + side) as f64 * CELL,
        NORTH - row as f64 * CELL,
    )
}

fn walled_ground(element: FloodDepth) -> geoplumb::Result<(Engine, NodeId)> {
    let heights = (0..SIDE * SIDE)
        .map(|index| ground(index / SIDE, index % SIDE))
        .collect();
    let dem = Raster::from_vec(SIDE, SIDE, heights, CELL, f64::NAN).unwrap();
    let source = RasterSrc::new(
        BandedRaster::new(vec![dem]).unwrap(),
        WEST,
        NORTH,
        Crs::from_epsg(32632).unwrap(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, Box::new(element));
    Ok((Engine::new(graph, 64 << 20)?, node))
}

async fn depths(engine: &Engine, node: NodeId, bbox: Bbox) -> geoplumb::Result<Vec<f64>> {
    depths_at(engine, node, bbox, CELL).await
}

async fn depths_at(
    engine: &Engine,
    node: NodeId,
    bbox: Bbox,
    resolution: f64,
) -> geoplumb::Result<Vec<f64>> {
    let request = WindowReq {
        bbox,
        resolution,
        time: None,
    };
    let chunk = engine.pull(node, request).await?.into_raster()?;
    Ok(chunk
        .bands
        .band(0)
        .unwrap()
        .to_raster()?
        .into_owned()
        .into_data())
}

fn expected(water_level: f64, columns: usize) -> impl Fn(usize, usize) -> f64 {
    move |row, column| {
        if (row, column) == HOLE || column >= columns {
            f64::NAN
        } else {
            water_level - ground(row, column)
        }
    }
}

#[tokio::test]
async fn a_wall_holds_the_water_until_the_level_is_above_it_pulled_whole_or_in_parts() {
    for (water_level, wet_columns) in [(20.0, WALL_COLUMN), (60.0, SIDE)] {
        let element = FloodDepth::new(water_level, vec![center(3, 0)], None);
        let (engine, node) = walled_ground(element).unwrap();
        let expected = expected(water_level, wet_columns);
        let quarter = SIDE / 2;
        for (first_row, first_column, side) in [
            (0, 0, SIDE),
            (0, 0, quarter),
            (0, quarter, quarter),
            (quarter, 0, quarter),
            (quarter, quarter, quarter),
        ] {
            let window = cells_bbox(first_row, first_column, side);
            let pulled = depths(&engine, node, window).await.unwrap();
            assert_eq!(pulled.len(), side * side);
            for (index, depth) in pulled.iter().enumerate() {
                let (row, column) = (first_row + index / side, first_column + index % side);
                let want = expected(row, column);
                assert!(
                    *depth == want || (depth.is_nan() && want.is_nan()),
                    "level {water_level}, row {row}, column {column}: got {depth}, want {want}"
                );
            }
        }
    }
}

#[tokio::test]
async fn a_point_on_the_far_side_floods_its_own_side_inside_the_region() {
    let region = cells_bbox(0, 0, 7);
    let points = vec![center(3, 0), center(0, 6)];
    let (engine, node) = walled_ground(FloodDepth::new(20.0, points, Some(region))).unwrap();
    let pulled = depths(&engine, node, cells_bbox(0, 0, SIDE)).await.unwrap();
    for row in 0..SIDE {
        for column in 0..SIDE {
            let wet = row < 7 && column < 7 && column != WALL_COLUMN && (row, column) != HOLE;
            assert_eq!(
                pulled[row * SIDE + column].is_finite(),
                wet,
                "row {row}, column {column}"
            );
        }
    }
}

#[tokio::test]
async fn a_point_on_the_wall_or_on_nodata_fails_the_pull_by_its_coordinates() {
    for ((row, column), ground_there) in [((3, WALL_COLUMN), Some(50.0)), (HOLE, None)] {
        let dry = center(row, column);
        let element = FloodDepth::new(50.0, vec![center(0, 0), dry], None);
        let (engine, node) = walled_ground(element).unwrap();
        let error = depths(&engine, node, cells_bbox(0, 0, 2))
            .await
            .expect_err("a dry starting point gave a flood");
        assert!(
            error.to_string().contains(&format!("{}, {}", dry.x, dry.y)),
            "{error}"
        );
        assert!(
            matches!(error, Error::DryStartingPoint { ground, .. } if ground == ground_there),
            "{error}"
        );
    }
}

#[tokio::test]
async fn a_point_whose_zoomed_out_cell_is_above_the_water_floods_nothing_there() {
    // the cell twice as wide takes in the wall beside the point
    let beside_the_wall = center(3, WALL_COLUMN + 1);
    let element = FloodDepth::new(20.0, vec![beside_the_wall], None);
    let (engine, node) = walled_ground(element).unwrap();
    let whole = cells_bbox(0, 0, SIDE);
    let coarse = depths_at(&engine, node, whole, 2.0 * CELL).await.unwrap();
    assert_eq!(coarse.len(), SIDE * SIDE / 4);
    assert!(coarse.iter().all(|depth| depth.is_nan()), "{coarse:?}");
    let fine = depths(&engine, node, whole).await.unwrap();
    let wet = fine.iter().filter(|depth| depth.is_finite()).count();
    assert_eq!(wet, SIDE * (SIDE - WALL_COLUMN - 1));
}

#[test]
fn a_flood_without_a_point_in_its_region_or_a_finite_level_is_refused() {
    let region = Some(cells_bbox(0, 0, 4));
    let cases = [
        (20.0, vec![], "at least one starting point"),
        (20.0, vec![center(2, 6)], "outside the region"),
        (f64::NAN, vec![center(0, 0)], "finite water level"),
    ];
    for (water_level, points, named) in cases {
        let error = walled_ground(FloodDepth::new(water_level, points, region))
            .err()
            .unwrap_or_else(|| panic!("no error for {named}"));
        assert!(error.to_string().contains(named), "{error}");
    }
}
