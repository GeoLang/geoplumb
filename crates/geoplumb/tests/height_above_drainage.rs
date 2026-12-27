use geoplumb::caps::ValueKind;
use geoplumb::elements::{HeightAboveDrainage, RasterSrc};
use geoplumb::{Bbox, Crs, Engine, Graph, WindowReq};
use terrano_core::{BandedRaster, Raster};

const COLUMNS: usize = 9;
const ROWS: usize = 12;
const CHANNEL_COLUMN: usize = 4;
const CELL: f64 = 30.0;
const PIT: (usize, usize) = (5, 1);

fn channel_height(row: usize) -> f64 {
    100.0 + (ROWS - row) as f64
}

fn ground(row: usize, column: usize) -> f64 {
    if (row, column) == PIT {
        channel_height(row) - 7.0
    } else {
        channel_height(row) + 10.0 * column.abs_diff(CHANNEL_COLUMN) as f64
    }
}

#[tokio::test]
async fn heights_count_from_the_stream_cell_the_flow_reaches() {
    let heights = (0..ROWS * COLUMNS)
        .map(|index| ground(index / COLUMNS, index % COLUMNS))
        .collect();
    let dem = Raster::from_vec(COLUMNS, ROWS, heights, CELL, f64::NAN).unwrap();
    let (west, north) = (380_000.0, 5_170_000.0);
    let utm = Crs::from_epsg(32632).unwrap();
    let bbox = Bbox::new(
        west,
        north - ROWS as f64 * CELL,
        west + COLUMNS as f64 * CELL,
        north,
    );
    let source = RasterSrc::new(
        BandedRaster::new(vec![dem]).unwrap(),
        west,
        north,
        utm.clone(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    // the channel gathers nine cells a row, so its third cell is the first over 22.5 cells
    let element = HeightAboveDrainage::new(utm, bbox, 22.5 * CELL * CELL);
    let node = graph.add_transform(input, Box::new(element));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let request = WindowReq {
        bbox,
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let chunk = chunk.into_raster().unwrap();
    let pulled = chunk.bands.band(0).unwrap().to_raster().unwrap();
    for row in 0..ROWS {
        for column in 0..COLUMNS {
            // water in the filled pit leaves over its south east neighbour, and the slope around it drains into it
            let drains_through_pit = (4..=6).contains(&row) && column <= 1;
            let stream_row = if drains_through_pit { 6 } else { row.max(2) };
            assert_eq!(
                pulled.get(row, column).unwrap(),
                ground(row, column) - channel_height(stream_row),
                "row {row}, column {column}"
            );
        }
    }
    assert!(pulled.get(PIT.0, PIT.1).unwrap() < 0.0);
}
