use std::collections::HashSet;

use geoplumb::caps::ValueKind;
use geoplumb::elements::{
    Curvature, CurvatureBand, RasterSrc, TerrainPosition, TerrainPositionBands,
};
use geoplumb::{Bbox, Crs, DirtyArea, Engine, Graph, NodeId, Transform, WindowReq};
use terrano_core::{
    BandedRaster, CellBlock, CellSpacing, Raster, WindowReach, fitted_profile_curvature,
    fitted_tangential_curvature, height_percentile, largest_deviation, slope_position,
};

const SIDE: usize = 600;
const PIXEL: f64 = 10.0;
const WHOLE: CellBlock = CellBlock {
    columns: 0..SIDE,
    rows: 0..SIDE,
};
const POSITIONS: [TerrainPosition; 3] = [
    TerrainPosition::SlopePosition {
        distance_metres: 210.0,
        flatness_degrees: 5.0,
    },
    TerrainPosition::LargestDeviation {
        smallest_distance_metres: 30.0,
        largest_distance_metres: 1500.0,
    },
    TerrainPosition::HeightPercentile {
        distance_metres: 210.0,
    },
];

fn hills(column: usize, row: usize) -> f64 {
    if (300..310).contains(&column) && (250..262).contains(&row) {
        return f64::NAN;
    }
    let (x, y) = (column as f64, row as f64);
    let height = 40.0 * (x / 23.0).sin() * (y / 31.0).cos() + 6.0 * (x / 5.0 + y / 7.0).sin();
    2900.0
        + if column < 300 {
            height.max(-20.0)
        } else {
            height
        }
}

fn dem(pixel: f64) -> Raster {
    let cells = (0..SIDE * SIDE)
        .map(|index| hills(index % SIDE, index / SIDE))
        .collect();
    Raster::from_vec(SIDE, SIDE, cells, pixel, f64::NAN).unwrap()
}

fn engine_of(
    position: TerrainPosition,
    placement: (u32, f64, f64, f64),
) -> geoplumb::Result<(Engine, NodeId)> {
    engine_with(Box::new(TerrainPositionBands::new(position)?), placement)
}

fn hills_at((epsg, pixel, left, top): (u32, f64, f64, f64)) -> Box<RasterSrc> {
    let bands = BandedRaster::new(vec![dem(pixel)]).unwrap();
    let crs = Crs::from_epsg(epsg).unwrap();
    let source = RasterSrc::new(bands, left, top, crs, ValueKind::Continuous);
    Box::new(source)
}

fn engine_with(
    element: Box<dyn Transform>,
    placement: (u32, f64, f64, f64),
) -> geoplumb::Result<(Engine, NodeId)> {
    let mut graph = Graph::new();
    let input = graph.add_source(hills_at(placement));
    let node = graph.add_transform(input, element);
    Ok((Engine::new(graph, 256 << 20)?, node))
}

type Fitted =
    fn(&Raster, CellSpacing, WindowReach, &CellBlock) -> Result<Raster, terrano_core::Error>;

const UTM: (u32, f64, f64, f64) = (32632, PIXEL, 400_000.0, 5_200_000.0);

async fn bands(engine: &Engine, node: NodeId, bbox: Bbox, resolution: f64) -> Vec<Vec<f64>> {
    let request = WindowReq {
        bbox,
        resolution,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let bands = &chunk.raster().unwrap().bands;
    (0..bands.band_count())
        .map(|index| {
            let raster = bands.band(index).unwrap().to_raster().unwrap();
            let value = |&value: &f64| match raster.is_nodata(value) {
                true => f64::NAN,
                false => value,
            };
            raster.data().iter().map(value).collect()
        })
        .collect()
}

fn of_the_whole_raster(position: TerrainPosition, spacing: CellSpacing) -> Vec<Vec<f64>> {
    let dem = dem(PIXEL);
    let reaching = |rows: usize| WindowReach {
        columns: (rows as f64 * spacing.y / spacing.x).round() as usize,
        rows,
    };
    let kept = |raster: Raster| {
        let value = |&value: &f64| if value == 0.0 { f64::NAN } else { value };
        raster.data().iter().map(value).collect()
    };
    match position {
        TerrainPosition::SlopePosition {
            flatness_degrees, ..
        } => {
            let window = reaching(21);
            let positions = slope_position(&dem, spacing, window, flatness_degrees, &WHOLE);
            vec![kept(positions.unwrap())]
        }
        TerrainPosition::LargestDeviation { .. } => {
            // each reach is a tenth or one cell larger than the one before
            let reaches = [
                3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 22, 24, 26, 28,
                30, 33, 36, 39, 42, 46, 50, 55, 60, 66, 72, 79, 86, 94, 103, 113, 124, 136, 149,
                150,
            ];
            let windows = reaches.map(reaching);
            let found = largest_deviation(&dem, &windows, &WHOLE).unwrap();
            let metres = found
                .reached_rows
                .data()
                .iter()
                .map(|rows| rows * spacing.y);
            vec![found.deviation.data().to_vec(), metres.collect()]
        }
        TerrainPosition::HeightPercentile { .. } => {
            let percentiles = height_percentile(&dem, reaching(21), &WHOLE);
            vec![percentiles.into_data()]
        }
    }
}

fn largest_difference(ours: &[f64], theirs: &[f64]) -> f64 {
    assert_eq!(ours.len(), theirs.len());
    let differences = ours.iter().zip(theirs).map(|(a, b)| {
        assert_eq!(a.is_nan(), b.is_nan());
        if a.is_nan() { 0.0 } else { (a - b).abs() }
    });
    differences.fold(0.0, f64::max)
}

#[tokio::test]
async fn chunks_equal_one_run_over_the_whole_raster_in_metres_and_in_degrees() {
    let degree = 6_378_137.0 * std::f64::consts::PI / 180.0;
    let pixel_degrees = PIXEL / degree;
    let centre_latitude = 60.0 - SIDE as f64 * pixel_degrees / 2.0;
    let narrow = CellSpacing {
        x: PIXEL * centre_latitude.to_radians().cos(),
        y: PIXEL,
    };
    let even = CellSpacing { x: PIXEL, y: PIXEL };
    for (placement, spacing) in [(UTM, even), ((4326, pixel_degrees, 7.0, 60.0), narrow)] {
        for position in POSITIONS {
            let (engine, node) = engine_of(position, placement).unwrap();
            let (_, pixel, left, top) = placement;
            let side = SIDE as f64 * pixel;
            let extent = Bbox::new(left, top - side, left + side, top);
            let chunked = bands(&engine, node, extent, pixel).await;
            let whole = of_the_whole_raster(position, spacing);
            assert_eq!(chunked.len(), whole.len());
            for (chunked, whole) in chunked.iter().zip(&whole) {
                let difference = largest_difference(chunked, whole);
                assert!(difference < 1e-9, "{position:?}: {difference}");
            }
        }
    }
}

#[tokio::test]
async fn chunks_of_a_fitted_curvature_equal_one_run_over_the_whole_raster() {
    let spacing = CellSpacing { x: PIXEL, y: PIXEL };
    let window = WindowReach {
        columns: 12,
        rows: 12,
    };
    let side = SIDE as f64 * PIXEL;
    let (_, _, left, top) = UTM;
    let extent = Bbox::new(left, top - side, left + side, top);
    let profile: Fitted = fitted_profile_curvature;
    for (curvature, fitted) in [
        (Curvature::Profile, profile),
        (Curvature::Tangential, fitted_tangential_curvature),
    ] {
        let element = CurvatureBand::new(curvature).within_distance(120.0);
        let (engine, node) = engine_with(Box::new(element), UTM).unwrap();
        let chunked = bands(&engine, node, extent, PIXEL).await;
        let whole = fitted(&dem(PIXEL), spacing, window, &WHOLE).unwrap();
        assert_eq!(largest_difference(&chunked[0], whole.data()), 0.0);
        assert!(whole.data().iter().any(|value| value.abs() > 1e-4));
    }
}

#[tokio::test]
async fn a_zoomed_out_level_finds_the_same_sizes_in_metres() {
    let position = TerrainPosition::LargestDeviation {
        smallest_distance_metres: 30.0,
        largest_distance_metres: 800.0,
    };
    let (engine, node) = engine_of(position, UTM).unwrap();
    let extent = Bbox::new(403_200.0, 5_194_400.0, 405_600.0, 5_196_800.0);
    let fine = bands(&engine, node, extent, PIXEL).await;
    let coarse = bands(&engine, node, extent, 4.0 * PIXEL).await;
    let mean = |values: &[f64]| values.iter().sum::<f64>() / values.len() as f64;
    let (fine_metres, coarse_metres) = (mean(&fine[1]), mean(&coarse[1]));
    assert!(
        (fine_metres / coarse_metres - 1.0).abs() < 0.1,
        "{fine_metres} and {coarse_metres}"
    );
}

#[tokio::test]
async fn distances_are_refused_that_no_window_can_have() {
    let reversed = TerrainPosition::LargestDeviation {
        smallest_distance_metres: 300.0,
        largest_distance_metres: 100.0,
    };
    let within_a_cell = TerrainPosition::HeightPercentile {
        distance_metres: 4.0,
    };
    let steep = TerrainPosition::SlopePosition {
        distance_metres: 100.0,
        flatness_degrees: 95.0,
    };
    for (position, reason) in [
        (reversed, "300 to 100 m"),
        (within_a_cell, "of 4 m"),
        (steep, "flatness"),
    ] {
        let error = engine_of(position, UTM).err().unwrap().to_string();
        assert!(error.contains(reason), "{error}");
    }
    let far = TerrainPosition::HeightPercentile {
        distance_metres: 11_000.0,
    };
    let (engine, node) = engine_of(far, UTM).unwrap();
    let request = WindowReq {
        bbox: Bbox::new(400_000.0, 5_197_440.0, 402_560.0, 5_200_000.0),
        resolution: PIXEL,
        time: None,
    };
    let error = engine.pull(node, request).await.err().unwrap().to_string();
    assert!(
        error.contains("height_percentile distance_metres = 11000 is over 1000 cells"),
        "{error}"
    );
}

fn bends_within(metres: f64) -> Box<dyn Transform> {
    Box::new(CurvatureBand::new(Curvature::Profile).within_distance(metres))
}

fn position_bands(position: TerrainPosition) -> Box<dyn Transform> {
    Box::new(TerrainPositionBands::new(position).unwrap())
}

#[test]
fn a_changed_dem_drops_the_results_as_far_away_as_the_windows_reach() {
    let farthest_of_a_range = TerrainPosition::LargestDeviation {
        smallest_distance_metres: 30.0,
        largest_distance_metres: 210.0,
    };
    for element in [bends_within(210.0), position_bands(farthest_of_a_range)] {
        let mut graph = Graph::new();
        let source = graph.add_source(hills_at(UTM));
        graph.add_transform(source, element);
        let engine = Engine::new(graph, 64 << 20).unwrap();
        let mut events = engine.subscribe();
        let changed = Bbox::new(402_000.0, 5_197_000.0, 402_010.0, 5_197_010.0);
        engine.invalidate(source, changed);
        assert_eq!(events.try_recv().unwrap().node, source);
        let DirtyArea::Bbox(dirty) = events.try_recv().unwrap().area else {
            panic!("a local op drops an area");
        };
        let expected = changed.expand(210.0);
        for (edge, expected) in [
            (dirty.min_x, expected.min_x),
            (dirty.min_y, expected.min_y),
            (dirty.max_x, expected.max_x),
            (dirty.max_y, expected.max_y),
        ] {
            assert!((edge - expected).abs() < 1e-3, "{edge} {expected}");
        }
    }
}

#[test]
fn every_setting_gives_the_chunks_of_the_disk_cache_another_name() {
    let places = |distance_metres, flatness_degrees| {
        position_bands(TerrainPosition::SlopePosition {
            distance_metres,
            flatness_degrees,
        })
    };
    let sizes = |smallest_distance_metres, largest_distance_metres| {
        position_bands(TerrainPosition::LargestDeviation {
            smallest_distance_metres,
            largest_distance_metres,
        })
    };
    let percent =
        |distance_metres| position_bands(TerrainPosition::HeightPercentile { distance_metres });
    let elements = [
        places(200.0, 5.0),
        places(300.0, 5.0),
        places(200.0, 6.0),
        sizes(50.0, 200.0),
        sizes(60.0, 200.0),
        sizes(50.0, 300.0),
        percent(200.0),
        percent(300.0),
        bends_within(200.0),
        bends_within(300.0),
        Box::new(CurvatureBand::new(Curvature::Profile)),
    ];
    let count = elements.len();
    let identities: HashSet<u64> = elements
        .into_iter()
        .map(|element| engine_with(element, UTM).unwrap().0.graph_identity())
        .collect();
    assert_eq!(identities.len(), count);
}

#[tokio::test]
async fn a_distance_of_one_cell_reaches_the_next_one_when_the_cell_size_is_rounded() {
    let (epsg, _, left, top) = UTM;
    let cell = 30.000_000_000_004;
    let near = || {
        position_bands(TerrainPosition::HeightPercentile {
            distance_metres: 30.0,
        })
    };
    for element in [near(), bends_within(30.0)] {
        let (engine, node) = engine_with(element, (epsg, cell, left, top)).unwrap();
        let side = 100.0 * cell;
        let extent = Bbox::new(left, top - side, left + side, top);
        let values = bands(&engine, node, extent, cell).await;
        assert!(values[0].iter().any(|value| value.abs() > 0.0));
    }
}
