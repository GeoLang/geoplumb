use std::fs::File;

use geoplumb::export::{COG_TILE_PX, ExportGrid};
use geoplumb::{Chunk, Crs, WindowReq};
use terrano_core::CogReader;

use super::SolvedChain;
use super::report::ReportValue;
use super::summary::{RasterOpSummary, RunningValues, square_metres_of_a_cell_by_row};

// hills with 0.1 m of noise had a better slope after smoothing with cells of 2 m and a worse one with 3 m
const LARGEST_CELL_METRES: f64 = 2.5;
// lidar terrain with 0.1 m of noise and cells of 0.5 to 2 m had up to 2.4 % of its cells there
const LARGEST_SHARE_AT_THE_LIMIT: f64 = 0.03;

const COARSE_CELLS: &str = "This tool is made for cells up to 2 m, and these are larger. On such cells it often flattens real ground more than it takes noise out. Compare the slope before and after, or use the heights as they were.";
const MANY_AT_THE_LIMIT: &str = "Many heights moved by the full largest change. The noise is larger than that, or real ground was taken off, as in hills with large cells. There a larger change flattens even more.";

pub(super) async fn summary_of_smoothing(
    written: File,
    before: &SolvedChain,
    largest_change: f64,
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<RasterOpSummary, String> {
    // float32 heights of mountains are up to 0.0005 off
    const ROUNDING: f64 = 0.001;
    let row_square_metres = square_metres_of_a_cell_by_row(crs, grid)?;
    let reader = CogReader::open(written).map_err(|e| e.to_string())?;
    let mut heights = RunningValues::NONE;
    let (mut square_metres, mut cells, mut at_the_limit) = (0.0, 0.0, 0.0);
    let starts = |cells: usize| (0..cells).step_by(COG_TILE_PX);
    let tiles = starts(grid.rows).flat_map(|row| starts(grid.cols).map(move |col| (row, col)));
    for (first_row, first_col) in tiles {
        let tile = ExportGrid {
            origin_x: grid.origin_x + first_col as f64 * grid.pixel_size,
            origin_y: grid.origin_y - first_row as f64 * grid.pixel_size,
            pixel_size: grid.pixel_size,
            cols: COG_TILE_PX.min(grid.cols - first_col),
            rows: COG_TILE_PX.min(grid.rows - first_row),
        };
        let request = WindowReq {
            bbox: tile.bbox(),
            resolution: grid.pixel_size,
            time: None,
        };
        let pulled = before.engine.pull(before.node, request).await;
        let pulled = pulled.and_then(Chunk::into_raster);
        let pulled = pulled.map_err(|e| e.to_string())?.crop_to(&request.bbox);
        let band = pulled.bands.band(0).expect("the op reads one band");
        let original = band.to_raster().map_err(|e| e.to_string())?;
        let smoothed = reader
            .read_window_bands(0, first_col, first_row, tile.cols, tile.rows)
            .map_err(|e| e.to_string())?;
        let smoothed = &smoothed.bands()[0];
        for (index, (&height, &original)) in smoothed.data().iter().zip(original.data()).enumerate()
        {
            if smoothed.is_nodata(height) {
                continue;
            }
            heights.add(height);
            square_metres += row_square_metres[first_row + index / tile.cols];
            cells += 1.0;
            if (height - original).abs() > largest_change - ROUNDING {
                at_the_limit += 1.0;
            }
        }
    }
    let summary = heights.summary();
    let mut notes = Vec::new();
    if grid.pixel_size > LARGEST_CELL_METRES {
        notes.push(COARSE_CELLS);
    }
    if at_the_limit > cells * LARGEST_SHARE_AT_THE_LIMIT {
        notes.push(MANY_AT_THE_LIMIT);
    }
    match summary {
        Some(heights) if !notes.is_empty() => Ok(RasterOpSummary::Report {
            values: vec![
                ReportValue::new("Area", square_metres, "m²"),
                ReportValue::new("Size of a cell", grid.pixel_size, "m"),
                ReportValue::new(
                    "Cells that moved by the full largest change",
                    100.0 * at_the_limit / cells,
                    "%",
                ),
                ReportValue::new("Lowest height", heights.lowest, "m"),
                ReportValue::new("Mean height", heights.mean, "m"),
                ReportValue::new("Highest height", heights.highest, "m"),
            ],
            notes,
            shown: None,
        }),
        _ => Ok(RasterOpSummary::Values {
            bands: vec![summary],
            shown: None,
        }),
    }
}
