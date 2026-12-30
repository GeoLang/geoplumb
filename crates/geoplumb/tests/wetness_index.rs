use geoplumb::caps::ValueKind;
use geoplumb::elements::{RasterSrc, WetnessIndex};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, Result, Transform, WindowReq};
use terrano_core::{BandedRaster, Raster};

const SIDE: usize = 21;
const US_SURVEY_FOOT: f64 = 1200.0 / 3937.0;

async fn indices(epsg: u32, cell: f64, height: impl Fn(usize, usize) -> f64) -> Result<Vec<f64>> {
    let heights = (0..SIDE * SIDE)
        .map(|index| height(index / SIDE, index % SIDE))
        .collect();
    let dem = Raster::from_vec(SIDE, SIDE, heights, cell, f64::NAN).unwrap();
    let crs = Crs::from_epsg(epsg).unwrap();
    let side = SIDE as f64 * cell;
    let extent = Bbox::new(0.0, 0.0, side, side);
    let bands = BandedRaster::new(vec![dem]).unwrap();
    let source = RasterSrc::new(bands, 0.0, side, crs.clone(), ValueKind::Continuous);
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, Box::new(WetnessIndex::new(crs, extent)));
    let engine = Engine::new(graph, 64 << 20)?;
    let window = WindowReq {
        bbox: extent,
        resolution: cell,
        time: None,
    };
    let Chunk::Raster(output) = engine.pull(node, window).await? else {
        panic!("the wetness index is a raster");
    };
    let band = output.bands.band(0).unwrap().to_raster().unwrap();
    Ok(band.data().to_vec())
}

fn ten_percent_south(row: usize, _column: usize) -> f64 {
    500.0 - 3.0 * row as f64
}

#[tokio::test]
async fn a_crs_in_feet_gives_the_index_of_the_same_slope_in_metres() {
    let middle = 5 * SIDE + SIDE / 2;
    for (epsg, cell) in [(32632, 30.0), (2263, 30.0 / US_SURVEY_FOOT)] {
        let index = indices(epsg, cell, ten_percent_south).await.unwrap()[middle];
        // 180 m of slope, and 9.235 percent as the mean slope to the three lower neighbours
        assert!((index - 7.5751).abs() < 1e-3, "EPSG:{epsg}: {index}");
    }
}

#[tokio::test]
async fn a_valley_stays_wet_below_the_wall_that_closes_it() {
    let valley =
        |row: usize, column: usize| 500.0 - 3.0 * row as f64 + 2.0 * column.abs_diff(10) as f64;
    // its crest falls to the east, where the water crosses when it cannot go through
    let walled = |row, column| match row {
        10 => valley(row, column).max(490.0 - 0.1 * column as f64),
        _ => valley(row, column),
    };
    let open = indices(32632, 30.0, valley).await.unwrap();
    let closed = indices(32632, 30.0, walled).await.unwrap();
    let below_the_wall = 12 * SIDE + 10;
    let (open, closed) = (open[below_the_wall], closed[below_the_wall]);
    // all water of the rows above the wall runs through the one cell that is cut
    assert!(closed > open, "{open} {closed}");
    assert!(closed < open + 1.0, "{open} {closed}");
}

#[tokio::test]
async fn degrees_and_web_mercator_are_refused() {
    for (epsg, reason) in [(4326, "projected crs"), (3857, "web mercator")] {
        let error = indices(epsg, 30.0, ten_percent_south).await.unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn the_cache_key_differs_by_region() {
    let crs = Crs::from_epsg(32632).unwrap();
    let identity =
        |east| WetnessIndex::new(crs.clone(), Bbox::new(0.0, 0.0, east, 300.0)).identity();
    assert_ne!(identity(600.0), identity(900.0));
}
