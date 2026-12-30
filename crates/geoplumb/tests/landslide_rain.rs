use geoplumb::caps::ValueKind;
use geoplumb::elements::{LandslideRain, RasterSrc};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId, Result, Transform, WindowReq};
use terrano_core::{BandedRaster, HillsideSoil, Raster};

const SIDE: usize = 21;
const US_SURVEY_FOOT: f64 = 1200.0 / 3937.0;
const SOIL: HillsideSoil = HillsideSoil {
    depth_metres: 1.0,
    kilograms_per_cubic_metre: 1600.0,
    friction_angle_degrees: 45.0,
    cohesion_pascals: 0.0,
    conductivity_metres_per_day: 65.0,
};

const GAP: (usize, usize) = (3, 4);

// a slope of 50 percent to the south in cells of 30 m, level in the rows down to 6 and with a gap there,
// and with a foot that falls 120 percent
fn hillside(row: usize, column: usize) -> f64 {
    let steps = |first: f64| (row as f64 - first).max(0.0);
    match (row, column) {
        GAP => f64::NAN,
        _ => 1000.0 - 15.0 * steps(6.0) - 21.0 * steps(15.0),
    }
}

fn engine(epsg: u32, cell: f64, soil: HillsideSoil) -> Result<(Engine, NodeId)> {
    engine_over(hillside, epsg, cell, soil)
}

fn engine_over(
    height: impl Fn(usize, usize) -> f64,
    epsg: u32,
    cell: f64,
    soil: HillsideSoil,
) -> Result<(Engine, NodeId)> {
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
    let element = LandslideRain::new(crs, extent, soil);
    let node = graph.add_transform(input, Box::new(element));
    Ok((Engine::new(graph, 64 << 20)?, node))
}

// the rain and the state of the cells in some rows and columns
async fn pulled(
    (engine, node): &(Engine, NodeId),
    cell: f64,
    rows: std::ops::Range<usize>,
    columns: std::ops::Range<usize>,
) -> [Vec<f64>; 2] {
    let window = WindowReq {
        bbox: Bbox::new(
            columns.start as f64 * cell,
            (SIDE - rows.end) as f64 * cell,
            columns.end as f64 * cell,
            (SIDE - rows.start) as f64 * cell,
        ),
        resolution: cell,
        time: None,
    };
    let Chunk::Raster(output) = engine.pull(*node, window).await.unwrap() else {
        panic!("the rain is a raster");
    };
    [0, 1].map(|band| {
        let band = output.bands.band(band).unwrap().to_raster().unwrap();
        band.data().to_vec()
    })
}

#[tokio::test]
async fn a_crs_in_feet_gives_the_rain_of_the_same_slope_in_metres() {
    let mut rains = Vec::new();
    for (epsg, cell) in [(32632, 30.0), (2263, 30.0 / US_SURVEY_FOOT)] {
        let hillside = engine(epsg, cell, SOIL).unwrap();
        let [rain, _] = pulled(&hillside, cell, 10..11, 14..15).await;
        rains.push(rain[0]);
    }
    assert!(rains[0] > 1.0, "{rains:?}");
    assert!((rains[0] - rains[1]).abs() < 0.01, "{rains:?}");
}

#[tokio::test]
async fn a_gap_and_a_slope_that_never_slides_have_different_states() {
    let hillside = engine(32632, 30.0, SOIL).unwrap();
    let [rain, state] = pulled(&hillside, 30.0, 0..SIDE, 0..SIDE).await;
    let at = |row: usize, column: usize| (rain[row * SIDE + column], state[row * SIDE + column]);
    let (gap_rain, gap_state) = at(GAP.0, GAP.1);
    assert!(gap_rain.is_nan() && gap_state.is_nan());
    let (level_rain, level_state) = at(3, 14);
    assert!(level_rain.is_nan());
    assert_eq!(level_state, 3.0);
    let (slope_rain, slope_state) = at(10, 14);
    assert!(slope_rain > 0.0);
    assert_eq!(slope_state, 2.0);
    assert_eq!(at(18, 14), (0.0, 1.0));
}

#[tokio::test]
async fn a_window_has_the_cells_of_the_whole_region_in_both_bands() {
    let whole = engine(32632, 30.0, SOIL).unwrap();
    let whole = pulled(&whole, 30.0, 0..SIDE, 0..SIDE).await;
    let tiled = engine(32632, 30.0, SOIL).unwrap();
    for (rows, columns) in [(2..9, 1..12), (9..21, 8..21)] {
        let tile = pulled(&tiled, 30.0, rows.clone(), columns.clone()).await;
        let cells = rows.flat_map(|row| columns.clone().map(move |column| row * SIDE + column));
        for (index, cell) in cells.enumerate() {
            for band in 0..2 {
                // nodata is NaN, which equals nothing
                assert_eq!(tile[band][index].to_bits(), whole[band][cell].to_bits());
            }
        }
    }
}

#[tokio::test]
async fn water_goes_through_a_wall_and_the_slopes_are_those_of_the_ground() {
    let valley =
        |row: usize, column: usize| 1000.0 - 15.0 * row as f64 + 2.0 * column.abs_diff(10) as f64;
    // its crest falls to the east, where the water crosses when it cannot go through
    let walled = |row, column| match row {
        10 => 930.0 - 0.1 * column as f64,
        _ => valley(row, column),
    };
    let rain_at_13 = async |engine: &(Engine, NodeId)| {
        let [rain, _] = pulled(engine, 30.0, 13..14, 10..11).await;
        rain[0]
    };
    let open = rain_at_13(&engine_over(valley, 32632, 30.0, SOIL).unwrap()).await;
    let closed = rain_at_13(&engine_over(walled, 32632, 30.0, SOIL).unwrap()).await;
    // the same water comes down the valley, now through one cell
    assert!(closed > 0.3 * open && closed <= open, "{open} {closed}");

    // the foot of the wall falls 180 percent, and 139 percent where the wall is cut for the water
    let slides_dry_at_160_percent = HillsideSoil {
        friction_angle_degrees: 58.0,
        ..SOIL
    };
    let engine = engine_over(walled, 32632, 30.0, slides_dry_at_160_percent).unwrap();
    let [_, state] = pulled(&engine, 30.0, 11..12, 10..11).await;
    assert_eq!(state, [1.0]);
}

#[test]
fn ground_without_distances_and_impossible_soils_are_refused() {
    for (epsg, soil, reason) in [
        (4326, SOIL, "projected crs"),
        (3857, SOIL, "web mercator"),
        (
            32632,
            HillsideSoil {
                depth_metres: 0.0,
                ..SOIL
            },
            "soil depth",
        ),
        (
            32632,
            HillsideSoil {
                conductivity_metres_per_day: 0.0,
                ..SOIL
            },
            "conductivity",
        ),
        (
            32632,
            HillsideSoil {
                kilograms_per_cubic_metre: 1.6,
                ..SOIL
            },
            "heavier than water",
        ),
        (
            32632,
            HillsideSoil {
                friction_angle_degrees: 90.0,
                ..SOIL
            },
            "friction angle",
        ),
        (
            32632,
            HillsideSoil {
                cohesion_pascals: -1.0,
                ..SOIL
            },
            "cohesion",
        ),
    ] {
        let error = engine(epsg, 30.0, soil).err().unwrap();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

#[test]
fn the_cache_key_differs_by_soil_and_region() {
    let crs = Crs::from_epsg(32632).unwrap();
    let identity = |east, soil| {
        LandslideRain::new(crs.clone(), Bbox::new(0.0, 0.0, east, 300.0), soil).identity()
    };
    let deeper = HillsideSoil {
        depth_metres: 2.0,
        ..SOIL
    };
    assert_ne!(identity(600.0, SOIL), identity(600.0, deeper));
    assert_ne!(identity(600.0, SOIL), identity(900.0, SOIL));
}
