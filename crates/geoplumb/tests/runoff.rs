use geoplumb::bands::RasterBands;
use geoplumb::caps::ValueKind;
use geoplumb::chunk::RasterChunk;
use geoplumb::element::Transform;
use geoplumb::elements::{RasterSrc, Runoff};
use geoplumb::{Bbox, Chunk, Crs, Engine, Error, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, Raster, Storm};

const WEST: f64 = 980_000.0;
const NORTH: f64 = 200_000.0;
const SIDE: usize = 60;
const SLOPE: f64 = 0.02;

fn storm() -> Storm {
    Storm {
        rainfall_metres_per_second: 1e-5,
        infiltration_metres_per_second: 0.0,
        duration_seconds: 7200.0,
        manning_roughness: 0.05,
    }
}

fn region(cell: f64) -> Bbox {
    let side = SIDE as f64 * cell;
    Bbox::new(WEST, NORTH - side, WEST + side, NORTH)
}

fn plane_falling_east(cell: f64, cell_metres: f64) -> Raster {
    let ground = (0..SIDE * SIDE)
        .map(|index| 100.0 - SLOPE * cell_metres * (index % SIDE) as f64)
        .collect();
    Raster::from_vec(SIDE, SIDE, ground, cell, f64::NAN).unwrap()
}

fn engine_over_a_plane_falling_east(
    crs: Crs,
    cell: f64,
    cell_metres: f64,
    storm: Storm,
) -> geoplumb::Result<(Engine, NodeId)> {
    let bands = BandedRaster::new(vec![plane_falling_east(cell, cell_metres)]).unwrap();
    let mut graph = Graph::new();
    let source = RasterSrc::new(bands, WEST, NORTH, crs.clone(), ValueKind::Continuous);
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, Box::new(Runoff::new(crs, region(cell), storm)));
    Ok((Engine::new(graph, 64 << 20)?, node))
}

async fn runoff_bands(engine: &Engine, node: NodeId, cell: f64, bbox: Bbox) -> [Raster; 3] {
    let request = WindowReq {
        bbox,
        resolution: cell,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let bands = &chunk.raster().unwrap().bands;
    assert_eq!(bands.band_count(), 3);
    [0, 1, 2].map(|band| bands.band(band).unwrap().to_raster().unwrap().into_owned())
}

#[tokio::test]
async fn the_bands_match_the_kinematic_wave_in_metres_and_in_feet() {
    let feet = 1200.0 / 3937.0;
    // epsg 2263 is new york long island in us survey feet
    for (code, cell, cell_metres) in [(32618, 10.0, 10.0), (2263, 30.0, 30.0 * feet)] {
        let crs = Crs::from_epsg(code).unwrap();
        let (engine, node) =
            engine_over_a_plane_falling_east(crs, cell, cell_metres, storm()).unwrap();
        let [depth, discharge, discharge_per_metre] =
            runoff_bands(&engine, node, cell, region(cell)).await;
        for column in [10, 30, 50] {
            let to_centre = (column as f64 + 0.5) * cell_metres;
            let expected_depth = (1e-5 * to_centre * 0.05 / SLOPE.sqrt()).powf(0.6);
            let to_east_side = (column + 1) as f64 * cell_metres;
            let expected_discharge = 1e-5 * to_east_side * cell_metres;
            let got_depth = depth.get(SIDE / 2, column).unwrap();
            let got_discharge = discharge.get(SIDE / 2, column).unwrap();
            let expected_per_metre = 1e-5 * to_centre;
            let got_per_metre = discharge_per_metre.get(SIDE / 2, column).unwrap();
            assert!(
                (got_depth / expected_depth - 1.0).abs() < 0.02,
                "epsg {code} column {column}: depth {got_depth} is not {expected_depth}"
            );
            assert!(
                (got_discharge / expected_discharge - 1.0).abs() < 0.02,
                "epsg {code} column {column}: discharge {got_discharge} is not {expected_discharge}"
            );
            assert!(
                (got_per_metre / expected_per_metre - 1.0).abs() < 0.02,
                "epsg {code} column {column}: discharge per metre {got_per_metre} is not {expected_per_metre}"
            );
        }
    }
}

#[tokio::test]
async fn a_window_of_the_region_equals_the_same_cells_of_the_whole() {
    let crs = Crs::from_epsg(32618).unwrap();
    let build = || engine_over_a_plane_falling_east(crs.clone(), 10.0, 10.0, storm()).unwrap();
    let (engine, node) = build();
    let whole = runoff_bands(&engine, node, 10.0, region(10.0)).await;
    let (engine, node) = build();
    let window = Bbox::new(WEST + 200.0, NORTH - 350.0, WEST + 450.0, NORTH - 100.0);
    let cut = runoff_bands(&engine, node, 10.0, window).await;
    for (whole, cut) in whole.iter().zip(&cut) {
        for row in 0..25 {
            for column in 0..25 {
                assert_eq!(cut.get(row, column), whole.get(row + 10, column + 20));
            }
        }
    }
}

#[test]
fn another_storm_is_another_entry_in_a_shared_cache() {
    let identity = |storm: Storm| {
        let crs = Crs::from_epsg(32618).unwrap();
        let (engine, _) = engine_over_a_plane_falling_east(crs, 10.0, 10.0, storm).unwrap();
        engine.graph_identity()
    };
    let longer = Storm {
        duration_seconds: 7201.0,
        ..storm()
    };
    assert_eq!(identity(storm()), identity(storm()));
    assert_ne!(identity(storm()), identity(longer));
}

#[test]
fn a_tile_is_refused_with_the_longest_storm_that_fits() {
    let crs = Crs::from_epsg(32618).unwrap();
    let window = WindowReq {
        bbox: region(10.0),
        resolution: 10.0,
        time: None,
    };
    let plane = Chunk::Raster(RasterChunk {
        bands: RasterBands::from_rasters(vec![plane_falling_east(10.0, 10.0)]).unwrap(),
        bbox: window.bbox,
        resolution: window.resolution,
        crs: crs.clone(),
    });
    let check = |minutes: f64| {
        let storm = Storm {
            duration_seconds: minutes * 60.0,
            ..storm()
        };
        Runoff::new(crs.clone(), window.bbox, storm).check_tile_run(&window, &plane)
    };
    let error = check(1e6).unwrap_err();
    let Error::RunoffTooLong {
        longest_duration_minutes,
        ..
    } = error
    else {
        panic!("expected RunoffTooLong, got {error}");
    };
    // 3600 cells in steps of 3.5 m at the 0.40 m/s of the wave at the foot of the plane
    assert!((longest_duration_minutes / 8065.0 - 1.0).abs() < 0.05);
    assert!(check(0.999 * longest_duration_minutes).is_ok());
    assert!(check(1.001 * longest_duration_minutes).is_err());
}

#[test]
fn a_storm_or_crs_that_gives_no_depth_is_refused() {
    let utm = Crs::from_epsg(32618).unwrap();
    let dry = Storm {
        rainfall_metres_per_second: 0.0,
        ..storm()
    };
    let cases = [
        (utm.clone(), dry, "rainfall"),
        (Crs::wgs84(), storm(), "projected"),
    ];
    for (crs, storm, reason) in cases {
        let error = engine_over_a_plane_falling_east(crs, 10.0, 10.0, storm)
            .err()
            .expect(reason);
        assert!(error.to_string().contains(reason), "{error}");
    }
}
