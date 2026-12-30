use geoplumb::caps::ValueKind;
use geoplumb::elements::{RasterSrc, ValleyFlatness};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, Raster};

const SIDE: usize = 130;
const CELL_METRES: f64 = 25.0;
const US_SURVEY_FOOT: f64 = 1200.0 / 3937.0;

// a valley that falls to the south between hills
fn valley(column: usize, row: usize) -> f64 {
    let (x, y) = (column as f64, row as f64);
    let past_the_floor = ((x - 60.0).abs() - 12.0).max(0.0);
    400.0 - 0.15 * y + 3.0 * past_the_floor + 0.5 * (x / 3.0).sin() * (y / 4.0).cos()
}

fn engine_over(epsg: u32, cell: f64) -> (Engine, NodeId, Bbox) {
    let heights = (0..SIDE * SIDE)
        .map(|index| valley(index % SIDE, index / SIDE))
        .collect();
    let dem = Raster::from_vec(SIDE, SIDE, heights, cell, f64::NAN).unwrap();
    let (left, bottom, side) = (400_000.0, 200_000.0, SIDE as f64 * cell);
    let extent = Bbox::new(left, bottom, left + side, bottom + side);
    let crs = Crs::from_epsg(epsg).unwrap();
    let bands = BandedRaster::new(vec![dem]).unwrap();
    let source = RasterSrc::new(
        bands,
        left,
        bottom + side,
        crs.clone(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, Box::new(ValleyFlatness::new(crs, extent)));
    (Engine::new(graph, 64 << 20).unwrap(), node, extent)
}

async fn index_in(engine: &Engine, node: NodeId, bbox: Bbox, cell: f64) -> Raster {
    let request = WindowReq {
        bbox,
        resolution: cell,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let band = chunk.raster().unwrap().bands.band(0).unwrap();
    band.to_raster().unwrap().into_owned()
}

#[tokio::test]
async fn a_window_has_the_index_of_the_whole_region_in_every_bit() {
    let (engine, node, extent) = engine_over(32632, CELL_METRES);
    let whole = index_in(&engine, node, extent, CELL_METRES).await;
    let (first_column, first_row, side) = (41, 33, 40);
    let left = extent.min_x + first_column as f64 * CELL_METRES;
    let top = extent.max_y - first_row as f64 * CELL_METRES;
    let side_metres = side as f64 * CELL_METRES;
    let window = Bbox::new(left, top - side_metres, left + side_metres, top);
    let (engine, node, _) = engine_over(32632, CELL_METRES);
    let cut = index_in(&engine, node, window, CELL_METRES).await;
    assert_eq!((cut.width(), cut.height()), (side, side));
    for row in 0..side {
        for column in 0..side {
            let expected = whole.get(row + first_row, column + first_column);
            assert_eq!(cut.get(row, column), expected, "{column} {row}");
        }
    }
    assert!(cut.data().iter().any(|index| *index > 2.5));
}

#[tokio::test]
async fn a_crs_in_feet_gives_the_index_of_the_same_ground_in_metres() {
    let in_crs = async |epsg: u32, cell: f64| {
        let (engine, node, extent) = engine_over(epsg, cell);
        index_in(&engine, node, extent, cell).await
    };
    let metres = in_crs(32632, CELL_METRES).await;
    let feet = in_crs(2263, CELL_METRES / US_SURVEY_FOOT).await;
    for (metres, feet) in metres.data().iter().zip(feet.data()) {
        assert!((metres - feet).abs() < 1e-6, "{metres} {feet}");
    }
}
