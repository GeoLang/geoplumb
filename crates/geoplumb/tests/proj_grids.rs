use std::path::Path;

use geoplumb::caps::ValueKind;
use geoplumb::elements::{RasterSrc, Reproject};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, WindowReq};
use projicio_core::horizontal_shift_grid::register_from_directory;
use terrano_core::{BandedRaster, Raster};

const SIDE: usize = 64;
const CELL: f64 = 0.01;
const WEST: f64 = -100.0;
const NORTH: f64 = 40.0;
const SHIFT_CELLS: f64 = 8.0;

fn ctable2_grid(longitude_shift: f64) -> Vec<u8> {
    let (columns, rows) = (3i32, 3i32);
    let step = 5f64.to_radians();
    let mut bytes = b"CTABLE V2".to_vec();
    bytes.resize(96, 0);
    for number in [
        (WEST - 5.0).to_radians(),
        (NORTH - 5.0).to_radians(),
        step,
        step,
    ] {
        bytes.extend(number.to_le_bytes());
    }
    bytes.extend(columns.to_le_bytes());
    bytes.extend(rows.to_le_bytes());
    bytes.resize(160, 0);
    for _ in 0..columns * rows {
        // CTable2 longitudes count positive to the west
        bytes.extend((-longitude_shift.to_radians() as f32).to_le_bytes());
        bytes.extend(0f32.to_le_bytes());
    }
    bytes
}

fn shifted_graph(from: &str) -> (Graph, NodeId) {
    let cells = (0..SIDE * SIDE).map(|cell| (cell % SIDE) as f64).collect();
    let raster = Raster::from_vec(SIDE, SIDE, cells, CELL, f64::NAN).unwrap();
    let source = RasterSrc::new(
        BandedRaster::new(vec![raster]).unwrap(),
        WEST,
        NORTH,
        Crs::parse(from).unwrap(),
        ValueKind::Categorical,
    );
    let mut graph = Graph::new();
    let source = graph.add_source(Box::new(source));
    let node = graph.add_transform(
        source,
        Box::new(Reproject::onto_grid(Crs::wgs84(), WEST, NORTH, CELL, None)),
    );
    (graph, node)
}

async fn row_of(engine: Engine, node: NodeId) -> Vec<f64> {
    let window = WindowReq {
        bbox: Bbox::new(
            WEST + 20.0 * CELL,
            NORTH - 40.0 * CELL,
            WEST + 40.0 * CELL,
            NORTH - 20.0 * CELL,
        ),
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(node, window).await.unwrap();
    let chunk = chunk.into_raster().unwrap();
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    band.data()[..20].to_vec()
}

async fn mounting_changes_the_cached_tiles(from: &str, grid_file: &str) {
    let cache = tempfile::tempdir().unwrap();
    let grids = tempfile::tempdir().unwrap();
    let cached = async || {
        let (graph, node) = shifted_graph(from);
        let engine = Engine::with_disk_cache(graph, 1 << 20, cache.path(), 1 << 20).unwrap();
        row_of(engine, node).await
    };
    let without_grid = cached().await;
    assert_eq!(cached().await, without_grid);
    let directories = |path: &Path| std::fs::read_dir(path).unwrap().count();
    assert_eq!(directories(cache.path()), 1);

    std::fs::write(
        grids.path().join(grid_file),
        ctable2_grid(SHIFT_CELLS * CELL),
    )
    .unwrap();
    register_from_directory(grids.path(), grid_file).unwrap();
    let with_grid = cached().await;
    let expected: Vec<f64> = without_grid.iter().map(|cell| cell - SHIFT_CELLS).collect();
    assert_eq!(with_grid, expected, "{from}");
    assert_eq!(directories(cache.path()), 2);
}

#[tokio::test]
async fn a_grid_mounted_after_tiles_were_cached_changes_them() {
    mounting_changes_the_cached_tiles("EPSG:4267", "us_noaa_conus.tif").await;
    mounting_changes_the_cached_tiles(
        "+proj=longlat +ellps=WGS84 +nadgrids=@geoplumb_test.ct2 +no_defs",
        "geoplumb_test.ct2",
    )
    .await;
}
