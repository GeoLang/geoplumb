use geoplumb::{Bbox, RasterChunk, WindowReq};

pub const PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/odd_overview_fixture/odd_overviews.tif"
);

const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;
const COARSE: f64 = 0.008;

// gdalwarp -r near -tr 0.008 0.008 -te 7.0 46.952 7.04 47.0 over the fixture, which reads its 5 by 6 overview
const GDALWARP_COLUMNS: [[f64; 5]; 6] = [[0.0, 8.0, 17.0, 25.0, 0.0]; 6];
const GDALWARP_ROWS: [[f64; 5]; 6] = [
    [0.0, 0.0, 0.0, 0.0, 0.0],
    [8.0, 8.0, 8.0, 8.0, 0.0],
    [16.0, 16.0, 16.0, 16.0, 0.0],
    [23.0, 23.0, 23.0, 23.0, 0.0],
    [29.0, 29.0, 29.0, 29.0, 0.0],
    [37.0, 37.0, 37.0, 37.0, 0.0],
];

pub const FIRST_CELLS: [(usize, usize); 2] = [(0, 0), (2, 3)];

pub fn request(first_column: usize, first_row: usize) -> WindowReq {
    WindowReq {
        bbox: Bbox {
            min_x: ORIGIN_X + first_column as f64 * COARSE,
            max_x: ORIGIN_X + 5.0 * COARSE,
            max_y: ORIGIN_Y - first_row as f64 * COARSE,
            min_y: ORIGIN_Y - 6.0 * COARSE,
        },
        resolution: COARSE,
        time: None,
    }
}

pub fn assert_matches_gdalwarp(chunk: &RasterChunk, first_column: usize, first_row: usize) {
    let columns = chunk.bands.band(0).unwrap().to_raster().unwrap();
    let rows = chunk.bands.band(1).unwrap().to_raster().unwrap();
    for row in first_row..6 {
        for column in first_column..5 {
            let at = (row - first_row) * (5 - first_column) + column - first_column;
            let place =
                format!("column {column} row {row} of a window from {first_column}, {first_row}");
            assert_eq!(
                columns.data()[at],
                GDALWARP_COLUMNS[row][column],
                "band 1 at {place}"
            );
            assert_eq!(
                rows.data()[at],
                GDALWARP_ROWS[row][column],
                "band 2 at {place}"
            );
        }
    }
}
