use geoplumb::caps::ValueKind;
use geoplumb::elements::{LsFactor, RasterSrc};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, Result, Transform, WindowReq};
use terrano_core::{BandedRaster, Raster, breach_depressions, fill_sinks, ls_factor};

const SIDE: usize = 9;
const US_SURVEY_FOOT: f64 = 1200.0 / 3937.0;

async fn plane_factors(epsg: u32, cell: f64, cell_metres: f64, longest: f64) -> Result<Vec<f64>> {
    // 10 percent down to the south, heights in metres whatever the unit of the crs
    let heights = (0..SIDE * SIDE)
        .map(|index| 500.0 - 0.1 * cell_metres * (index / SIDE) as f64)
        .collect();
    let dem = Raster::from_vec(SIDE, SIDE, heights, cell, f64::NAN).unwrap();
    let crs = Crs::from_epsg(epsg).unwrap();
    let (west, north) = (0.0, SIDE as f64 * cell);
    let extent = Bbox::new(west, 0.0, north, north);
    let bands = BandedRaster::new(vec![dem]).unwrap();
    let source = RasterSrc::new(bands, west, north, crs.clone(), ValueKind::Continuous);
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    let element = LsFactor::new(crs, extent, longest);
    let node = graph.add_transform(input, Box::new(element));
    let engine = Engine::new(graph, 64 << 20)?;
    let window = WindowReq {
        bbox: extent,
        resolution: cell,
        time: None,
    };
    let Chunk::Raster(output) = engine.pull(node, window).await? else {
        panic!("ls factor gives a raster");
    };
    Ok(output
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .to_vec())
}

#[tokio::test]
async fn a_crs_in_feet_gives_the_factor_of_the_same_slope_in_metres() {
    let metres = plane_factors(32632, 30.0, 30.0, 304.8).await.unwrap();
    let feet = plane_factors(2263, 30.0 / US_SURVEY_FOOT, 30.0, 304.8)
        .await
        .unwrap();
    // three cells down a 10 percent slope, 90 to 120 m from its top
    let middle = 3 * SIDE + 4;
    assert!((metres[middle] - 3.9804).abs() < 1e-3, "{}", metres[middle]);
    for (index, (metres, feet)) in metres.iter().zip(&feet).enumerate() {
        let both_nodata = metres.is_nan() && feet.is_nan();
        assert!(
            both_nodata || (metres - feet).abs() < 1e-6,
            "cell {index}: {metres} in metres, {feet} in feet"
        );
    }
}

#[tokio::test]
async fn a_crs_without_ground_distances_and_a_bad_longest_slope_are_refused() {
    for (epsg, longest, reason) in [
        (3857, 304.8, "web mercator"),
        (4326, 304.8, "projected crs"),
        (32632, 0.0, "longest slope"),
        (32632, f64::NAN, "longest slope"),
    ] {
        let error = plane_factors(epsg, 30.0, 30.0, longest).await.unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}

fn pit_behind_a_wall() -> Raster {
    // a valley falling south along the middle column, closed by a wall in row 10
    let heights = (0..21 * 21)
        .map(|index| {
            let (row, column): (usize, usize) = (index / 21, index % 21);
            let ground = 500.0 - 3.0 * row as f64 + 2.0 * column.abs_diff(10) as f64;
            if row == 10 { ground.max(480.0) } else { ground }
        })
        .collect();
    Raster::from_vec(21, 21, heights, 30.0, f64::NAN).unwrap()
}

#[tokio::test]
async fn flow_crosses_a_wall_and_the_slopes_are_those_of_the_ground() {
    let dem = pit_behind_a_wall();
    let breached = fill_sinks(&breach_depressions(&dem));
    let expected = ls_factor(&dem, &breached, 1000.0);
    // rows 11 to 15 and columns 8 to 12, from the foot of the wall down
    let window_cells = |factors: &Raster| -> Vec<f64> {
        (0..25)
            .map(|index| factors.get(11 + index / 5, 8 + index % 5).unwrap())
            .collect()
    };
    for other in [
        ls_factor(&dem, &fill_sinks(&dem), 1000.0),
        ls_factor(&breached, &breached, 1000.0),
    ] {
        assert_ne!(window_cells(&other), window_cells(&expected));
    }

    let extent = Bbox::new(0.0, 0.0, 630.0, 630.0);
    let crs = Crs::from_epsg(32632).unwrap();
    let bands = BandedRaster::new(vec![dem]).unwrap();
    let source = RasterSrc::new(bands, 0.0, 630.0, crs.clone(), ValueKind::Continuous);
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, Box::new(LsFactor::new(crs, extent, 1000.0)));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let window = WindowReq {
        bbox: Bbox::new(240.0, 150.0, 390.0, 300.0),
        resolution: 30.0,
        time: None,
    };
    let Chunk::Raster(output) = engine.pull(node, window).await.unwrap() else {
        panic!("ls factor gives a raster");
    };
    let factors = output.bands.band(0).unwrap().to_raster().unwrap();
    assert_eq!(factors.data(), window_cells(&expected));
}

#[test]
fn an_element_is_computed_over_its_region_and_cached_by_its_longest_slope() {
    let region = Bbox::new(0.0, 0.0, 600.0, 300.0);
    let element = |longest| LsFactor::new(Crs::from_epsg(32632).unwrap(), region, longest);
    assert_eq!(element(304.8).region(), Some(region));
    assert_ne!(element(304.8).identity(), element(305.0).identity());
}
