use geoplumb::export::ExportGrid;

use super::class_shapes::ClassShapes;
use super::cost::{Kernel, LevelCells, MEBIBYTE, processors};
use super::from_examples::{BYTES_FOR_PIECES, MOST_OBJECT_POINTS, OBJECT_TILE_PIXELS};
use super::published::PublishedOp;

// a chunk is burned with every corner of the shapes near it
const NANOSECONDS_PER_CORNER: f64 = 150.0;

pub(super) fn kernel_of_examples_op(op: &PublishedOp, level: &LevelCells) -> Kernel {
    match op {
        // the trees do not grow with the bands
        PublishedOp::LandCover { .. } => level.by_chunks(level.cells * 10_000.0, 90.0),
        PublishedOp::Objects { radius, .. } => {
            let window = (2.0 * f64::from(*radius) + 3.0).powi(2);
            // twice that of mean_shift, since a large difference takes more steps
            const NANOSECONDS_PER_WINDOW_CELL: f64 = 26.0;
            level.by_chunks(
                level.cells
                    * (1000.0 + window * NANOSECONDS_PER_WINDOW_CELL * (1.5 + level.raster_bands)),
                0.0,
            )
        }
        PublishedOp::ClassAccuracy { checks } => {
            let chunks = (level.cells / level.chunk_px.powi(2)).ceil();
            let corners = checks.0.corners() as f64;
            // the check places are read on one processor
            let one_by_one = level.cells * 60.0 + chunks * corners * NANOSECONDS_PER_CORNER;
            level.by_chunks(one_by_one * processors(), 0.0)
        }
        PublishedOp::HeightAccuracy { points, .. } => {
            // the points are read on one processor, and each can be in a chunk of its own
            const NANOSECONDS_PER_POINT: f64 = 30_000.0;
            const NANOSECONDS_PER_CELL_READ: f64 = 60.0;
            let points = points.0.corners() as f64;
            let cells_read = level.cells.min(points * level.chunk_px.powi(2));
            let one_by_one =
                points * NANOSECONDS_PER_POINT + cells_read * NANOSECONDS_PER_CELL_READ;
            level.by_chunks(one_by_one * processors(), 0.0)
        }
        _ => unreachable!("the other ops have no examples"),
    }
}

pub(super) fn nanoseconds_of_training(
    cells: f64,
    raster_bands: f64,
    examples: &ClassShapes,
) -> f64 {
    const FORESTS_OF_30000_CELLS: f64 = 3e9;
    let chunks = (cells / 65_536.0).ceil();
    let bands_tried = raster_bands.sqrt().floor();
    chunks * examples.0.corners() as f64 * NANOSECONDS_PER_CORNER
        + FORESTS_OF_30000_CELLS * bands_tried
}

pub(super) fn bytes_of_examples_op(op: &PublishedOp, grid: &ExportGrid, raster_bands: f64) -> f64 {
    match op {
        // 100 trees of 30000 cells, and the values of the cells
        PublishedOp::LandCover { .. } => (50.0 + raster_bands) * MEBIBYTE,
        // 9000 areas over a map of 7000 x 7000 cells took 180 MiB with all else
        PublishedOp::ClassAccuracy { .. } => 50.0 * MEBIBYTE,
        // 10000 points on 6000 x 6000 cells took 188 MiB with all else
        PublishedOp::HeightAccuracy { .. } => 90.0 * MEBIBYTE,
        PublishedOp::Objects { radius, .. } => {
            // 860000 points of 21000 objects took 360 MiB with all else
            const BYTES_PER_POINT: f64 = 300.0;
            let bytes_per_cell = 16.0 + 11.0 * raster_bands;
            let tile = OBJECT_TILE_PIXELS as f64;
            let cells_with = |margin: f64| {
                let side = |cells: usize| (tile + 2.0 * margin).min(cells as f64);
                side(grid.cols) * side(grid.rows)
            };
            let radius = f64::from(*radius);
            let tiles = (grid.cols as f64 / tile).ceil() * (grid.rows as f64 / tile).ceil();
            // segments reads 8 radii around a tile, then 32, and 100 for one tile at a time
            let reads = tiles.min(processors()) * cells_with(32.0 * radius) * bytes_per_cell
                + cells_with(100.0 * radius + 1.0) * bytes_per_cell;
            // half of the bytes are taken when small pieces are joined, after the last read, and the outlines come later still
            let pieces = BYTES_FOR_PIECES as f64;
            (reads + pieces / 2.0)
                .max(pieces)
                .max(MOST_OBJECT_POINTS * BYTES_PER_POINT + pieces / 4.0)
        }
        _ => 0.0,
    }
}
