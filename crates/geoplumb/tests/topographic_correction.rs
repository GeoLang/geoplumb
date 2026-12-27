use geoplumb::caps::ValueKind;
use geoplumb::elements::{ClassBand, RasterSrc, SunIncidence, SunIncidenceBand};
use geoplumb::topographic_correction::{BandFit, TopographicFit, fit_topographic_correction};
use geoplumb::window::DirtyArea;
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, Raster, SunPosition};

// wider than one 256 px chunk
const SIDE: usize = 300;
const CELL: f64 = 10.0;
const DEM_CELL: f64 = 20.0;
const DEM_MARGIN: usize = 5;
const WEST: f64 = 498_500.0;
const NORTH: f64 = 5_150_000.0;
const SUN: SunPosition = SunPosition {
    zenith_degrees: 70.0,
    azimuth_degrees: 180.0,
};

// five strips of 60 rows: 30, 17 and 10 degrees up toward the south, level, and 30 degrees down toward the south
const STRIP: usize = 60;
const LEVEL_STRIP: usize = 3;
const FIRST_CORRECTED_ROW: usize = 2 * STRIP;

fn degrees_to_the_sun(row: usize) -> f64 {
    [100.0, 87.0, 80.0, 70.0, 40.0][row / STRIP]
}

fn height(metres_south: f64) -> f64 {
    let strip = STRIP as f64 * CELL;
    let rises = [30.0f64, 17.0, 10.0, 0.0, -30.0];
    let from_first_strip = metres_south.min(0.0) * rises[0].to_radians().tan();
    let climbed: f64 = rises
        .iter()
        .enumerate()
        .map(|(index, degrees)| {
            let last = index + 1 == rises.len();
            let within = metres_south - index as f64 * strip;
            within.clamp(0.0, if last { f64::MAX } else { strip }) * degrees.to_radians().tan()
        })
        .sum();
    3000.0 + from_first_strip + climbed
}

fn source(
    side: usize,
    cell: f64,
    margin: usize,
    value_kind: ValueKind,
    bands: Vec<Vec<f64>>,
) -> Box<RasterSrc> {
    let bands = bands
        .into_iter()
        .map(|values| Raster::from_vec(side, side, values, cell, f64::NAN).unwrap())
        .collect();
    let outside = margin as f64 * cell;
    Box::new(RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        WEST - outside,
        NORTH + outside,
        Crs::from_epsg(32632).unwrap(),
        value_kind,
    ))
}

fn dem() -> Box<RasterSrc> {
    let side = SIDE / 2 + 2 * DEM_MARGIN;
    let heights = (0..side * side)
        .map(|index| height(((index / side) as f64 + 0.5 - DEM_MARGIN as f64) * DEM_CELL))
        .collect();
    source(
        side,
        DEM_CELL,
        DEM_MARGIN,
        ValueKind::Continuous,
        vec![heights],
    )
}

fn on_a_bend(row: usize) -> bool {
    (1..5).any(|strip| row.abs_diff(strip * STRIP) < 6)
}

// a line over the cosine of the angle to the sun, with other values on ground that the sun does not reach or only grazes
fn shaded(row: usize, column: usize, at_no_direct_light: f64, rise: f64) -> f64 {
    let cosine = degrees_to_the_sun(row).to_radians().cos();
    if on_a_bend(row) {
        f64::NAN
    } else if row < FIRST_CORRECTED_ROW {
        (column % 7) as f64
    } else {
        at_no_direct_light + rise * cosine
    }
}

fn shaded_band(at_no_direct_light: f64, rise: f64) -> Vec<f64> {
    (0..SIDE * SIDE)
        .map(|index| shaded(index / SIDE, index % SIDE, at_no_direct_light, rise))
        .collect()
}

fn lit_image(bands: Vec<Vec<f64>>) -> (Graph, NodeId) {
    let mut graph = Graph::new();
    let band_count = bands.len() as u16;
    let image = graph.add_source(source(SIDE, CELL, 0, ValueKind::Continuous, bands));
    let dem = graph.add_source(dem());
    let incidence = graph.add_transform(dem, Box::new(SunIncidence::new(SUN)));
    let node = graph.add_fanin(
        &[image, incidence],
        Box::new(SunIncidenceBand::new(band_count)),
    );
    (graph, node)
}

fn whole_image() -> Bbox {
    let side = SIDE as f64 * CELL;
    Bbox::new(WEST, NORTH - side, WEST + side, NORTH)
}

async fn fitted(
    (graph, node): (Graph, NodeId),
    bands: u16,
    region: Bbox,
) -> geoplumb::Result<TopographicFit> {
    let engine = Engine::new(graph, 64 << 20).unwrap();
    fit_topographic_correction(&engine, node, bands, region, SUN).await
}

fn assert_constant(band: &Result<BandFit, String>, expected: f64) {
    let band = band.as_ref().unwrap();
    assert!((band.c - expected).abs() < 2e-3 * expected, "{}", band.c);
    assert!(band.correlation > 0.999, "{}", band.correlation);
}

async fn corrected(
    (mut graph, node): (Graph, NodeId),
    fit: TopographicFit,
    bbox: Bbox,
) -> Vec<Vec<f64>> {
    let node = graph.add_transform(node, Box::new(fit.correction));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let request = WindowReq {
        bbox,
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let bands = &chunk.raster().unwrap().bands;
    bands
        .bands()
        .iter()
        .map(|band| band.to_raster().unwrap().data().to_vec())
        .collect()
}

#[tokio::test]
async fn a_slope_and_level_ground_of_one_cover_get_the_same_value() {
    let image = || lit_image(vec![shaded_band(0.1, 0.4), shaded_band(0.3, 0.1)]);
    let fit = fitted(image(), 2, whole_image()).await.unwrap();
    assert_eq!(fit.covers.len(), 1);
    for (band, expected) in fit.covers[0].bands.iter().zip([0.25, 3.0]) {
        assert_constant(band, expected);
    }

    let corrected = corrected(image(), fit, whole_image()).await;
    assert_eq!(corrected.len(), 2);
    let zenith_cosine = SUN.zenith_degrees.to_radians().cos();
    for (band, on_level_ground) in corrected
        .iter()
        .zip([0.1 + 0.4 * zenith_cosine, 0.3 + 0.1 * zenith_cosine])
    {
        for (index, &value) in band.iter().enumerate() {
            let row = index / SIDE;
            if on_a_bend(row) || row < FIRST_CORRECTED_ROW {
                assert!(value.is_nan(), "row {row}: {value}");
            } else {
                let difference = (value - on_level_ground).abs();
                assert!(difference < 1e-3 * on_level_ground, "row {row}: {value}");
            }
        }
    }
}

const FOREST: f64 = 10.0;
const GRASS: f64 = 30.0;
const GLACIER: f64 = 70.0;
const CLASS_CELL: f64 = 20.0;

// columns of the image, the last class cells are nodata
fn class_at(column: usize) -> f64 {
    match column {
        ..140 => FOREST,
        140..296 => GRASS,
        296..298 => GLACIER,
        _ => f64::NAN,
    }
}

fn image_of_two_covers() -> (Graph, NodeId) {
    let bands = [
        [(0.1, 0.4), (0.1, 0.1)],
        // the first line is 0 at a cosine of 0.2
        [(-0.1, 0.5), (0.3, 0.1)],
    ]
    .map(|[forest, grass]| {
        (0..SIDE * SIDE)
            .map(|index| {
                let (row, column) = (index / SIDE, index % SIDE);
                let (at_no_direct_light, rise) = if class_at(column) == FOREST {
                    forest
                } else {
                    grass
                };
                shaded(row, column, at_no_direct_light, rise)
            })
            .collect()
    });
    let (mut graph, node) = lit_image(bands.into());
    let side = SIDE / 2;
    let classes = (0..side * side)
        .map(|index| class_at(index % side * 2))
        .collect();
    let classes = graph.add_source(source(
        side,
        CLASS_CELL,
        0,
        ValueKind::Categorical,
        vec![classes],
    ));
    let node = graph.add_fanin(&[node, classes], Box::new(ClassBand::new(3)));
    (graph, node)
}

#[tokio::test]
async fn every_class_is_corrected_by_its_line_and_keeps_only_level_ground_without_one() {
    let fit = fitted(image_of_two_covers(), 2, whole_image())
        .await
        .unwrap();
    let classes: Vec<_> = fit.covers.iter().map(|cover| cover.class).collect();
    assert_eq!(classes, [Some(10), Some(30), Some(70)]);
    let [forest, grass, glacier] = &fit.covers[..] else {
        unreachable!()
    };
    assert_constant(&forest.bands[0], 0.25);
    assert_constant(&grass.bands[0], 1.0);
    assert_constant(&grass.bands[1], 3.0);
    for (band, expected) in [
        (&forest.bands[1], "falls to 0"),
        (&glacier.bands[0], "a line takes 500"),
        (&glacier.bands[1], "a line takes 500"),
    ] {
        let reason = band.as_ref().err().expect(expected);
        assert!(reason.contains(expected), "{reason}");
    }

    let zenith_cosine = SUN.zenith_degrees.to_radians().cos();
    let [forest_second, grass_first, grass_second] = [
        -0.1 + 0.5 * zenith_cosine,
        0.1 + 0.1 * zenith_cosine,
        0.3 + 0.1 * zenith_cosine,
    ];
    let whole = corrected(image_of_two_covers(), fit, whole_image()).await;
    for (index, (&first, &second)) in whole[0].iter().zip(&whole[1]).enumerate() {
        let (row, column) = (index / SIDE, index % SIDE);
        let expected = match class_at(column) {
            _ if on_a_bend(row) || row < FIRST_CORRECTED_ROW => [None, None],
            FOREST => [
                Some(0.1 + 0.4 * zenith_cosine),
                (row / STRIP == LEVEL_STRIP).then_some(forest_second),
            ],
            class if class == GRASS || row / STRIP == LEVEL_STRIP => {
                [Some(grass_first), Some(grass_second)]
            }
            _ => [None, None],
        };
        for (value, expected) in [first, second].into_iter().zip(expected) {
            match expected {
                None => assert!(value.is_nan(), "row {row}, column {column}: {value}"),
                Some(expected) => assert!(
                    (value - expected).abs() < 1e-3 * expected,
                    "row {row}, column {column}: {value} {expected}"
                ),
            }
        }
    }

    // a window over the border of the covers and of two chunks
    let window = Bbox::new(WEST + 1370.0, NORTH - 2950.0, WEST + 2610.0, NORTH - 2410.0);
    let fit = fitted(image_of_two_covers(), 2, whole_image())
        .await
        .unwrap();
    let part = corrected(image_of_two_covers(), fit, window).await;
    for (part, whole) in part.iter().zip(&whole) {
        let cut = whole
            .chunks(SIDE)
            .skip(241)
            .take(54)
            .flat_map(|row| &row[137..261]);
        assert_eq!(part.len(), 54 * 124);
        assert!(
            part.iter()
                .zip(cut)
                .all(|(a, b)| a.to_bits() == b.to_bits())
        );
    }
}

#[tokio::test]
async fn a_band_without_a_line_in_any_class_is_refused() {
    let (mut graph, node) = lit_image(vec![shaded_band(0.1, 0.4), shaded_band(0.5, -0.4)]);
    let classes = vec![FOREST; SIDE * SIDE];
    let classes = graph.add_source(source(SIDE, CELL, 0, ValueKind::Categorical, vec![classes]));
    let node = graph.add_fanin(&[node, classes], Box::new(ClassBand::new(3)));
    let error = fitted((graph, node), 2, whole_image()).await.err().unwrap();
    let error = error.to_string();
    assert!(error.contains("band 2 cannot be corrected"), "{error}");
    assert!(error.contains("class 10: it is not brighter"), "{error}");
}

#[test]
fn a_continuous_raster_is_refused_as_classes() {
    let (mut graph, node) = lit_image(vec![shaded_band(0.1, 0.4)]);
    let heights = graph.add_source(dem());
    graph.add_fanin(&[node, heights], Box::new(ClassBand::new(2)));
    let error = Engine::new(graph, 64 << 20).err().unwrap().to_string();
    assert!(error.contains("categorical"), "{error}");
}

#[tokio::test]
async fn a_region_with_nothing_to_fit_is_refused() {
    let strip = STRIP as f64 * CELL;
    let level_ground = Bbox {
        min_y: NORTH - 3.9 * strip,
        max_y: NORTH - 3.1 * strip,
        ..whole_image()
    };
    let one_slope = Bbox {
        min_y: NORTH - 2.8 * strip,
        max_y: NORTH - 2.2 * strip,
        ..whole_image()
    };
    let off_the_image = Bbox::new(WEST - 9000.0, NORTH - 3000.0, WEST - 6000.0, NORTH);
    for (band, region, expected) in [
        (
            shaded_band(0.5, -0.4),
            whole_image(),
            "corrected for the terrain already",
        ),
        (shaded_band(-0.06, 1.0), whole_image(), "falls to 0"),
        (
            shaded_band(0.1, 0.4),
            level_ground,
            "0 pixels are on slopes",
        ),
        (shaded_band(0.1, 0.4), one_slope, "the same angle"),
        (
            shaded_band(0.1, 0.4),
            off_the_image,
            "0 have a value in every band",
        ),
    ] {
        let error = fitted(lit_image(vec![band]), 1, region)
            .await
            .err()
            .expect(expected);
        assert!(error.to_string().contains(expected), "{error}");
    }
    let fit = fitted(lit_image(vec![shaded_band(-0.04, 1.0)]), 1, whole_image());
    assert!(fit.await.is_ok());
    let error = fitted(image_of_two_covers(), 2, level_ground)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("class 10: 0 pixels"), "{error}");
}

#[tokio::test]
async fn a_line_that_is_below_0_on_level_ground_is_refused() {
    let (graph, node) = lit_image(vec![shaded_band(-0.04, 1.0)]);
    let engine = Engine::new(graph, 64 << 20).unwrap();
    // the cosine of 88 degrees is 0.035
    let low_sun = SunPosition {
        zenith_degrees: 88.0,
        ..SUN
    };
    let error = fit_topographic_correction(&engine, node, 1, whole_image(), low_sun)
        .await
        .err()
        .unwrap();
    assert!(error.to_string().contains("the sun is so low"), "{error}");
}

#[tokio::test]
async fn slopes_of_a_class_outside_the_fitted_region_have_no_value() {
    let grass_only = Bbox {
        min_x: WEST + 1420.0,
        max_x: WEST + 2940.0,
        ..whole_image()
    };
    let fit = fitted(image_of_two_covers(), 2, grass_only).await.unwrap();
    assert_eq!(fit.covers.len(), 1);
    let bands = corrected(image_of_two_covers(), fit, whole_image()).await;
    for (index, value) in bands[0].iter().enumerate() {
        let (row, column) = (index / SIDE, index % SIDE);
        if class_at(column) == FOREST && !on_a_bend(row) {
            let is_level = row / STRIP == LEVEL_STRIP;
            assert_eq!(value.is_finite(), is_level, "row {row}, column {column}");
        }
    }
}

// the sun stands 20 degrees high in the south, so a wall of 2500 m in row 500 shades 6869 m, 343 rows, north of it
const WALL_SIDE: usize = 600;

fn wall() -> Box<RasterSrc> {
    let heights = (0..WALL_SIDE * WALL_SIDE)
        .map(|index| {
            if index / WALL_SIDE == 500 {
                2500.0
            } else {
                0.0
            }
        })
        .collect();
    source(WALL_SIDE, DEM_CELL, 0, ValueKind::Continuous, vec![heights])
}

#[tokio::test]
async fn a_mountain_past_the_next_chunk_shades_the_window() {
    let mut graph = Graph::new();
    let dem = graph.add_source(wall());
    let incidence = graph.add_transform(dem, Box::new(SunIncidence::new(SUN)));
    let image = vec![1.0; WALL_SIDE * WALL_SIDE];
    let image = graph.add_source(source(
        WALL_SIDE,
        DEM_CELL,
        0,
        ValueKind::Continuous,
        vec![image],
    ));
    let lit_image = graph.add_fanin(&[image, incidence], Box::new(SunIncidenceBand::new(1)));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let zenith_cosine = SUN.zenith_degrees.to_radians().cos();
    for (row, shadow, light_on_level_ground) in [(165, 1.0, 0.0), (150, 0.0, zenith_cosine)] {
        let top = NORTH - row as f64 * DEM_CELL;
        let west = WEST + 300.0 * DEM_CELL;
        let request = WindowReq {
            bbox: Bbox::new(west, top - DEM_CELL, west + DEM_CELL, top),
            resolution: DEM_CELL,
            time: None,
        };
        for (node, expected) in [(incidence, shadow), (lit_image, light_on_level_ground)] {
            let chunk = engine.pull(node, request).await.unwrap();
            let band = chunk.raster().unwrap().bands.band(1).unwrap().to_raster();
            let found = band.unwrap().data()[0];
            assert!((found - expected).abs() < 1e-6, "row {row}: {found}");
        }
    }
}

#[tokio::test]
async fn level_ground_without_a_class_keeps_its_value_outside_shadows() {
    let fit = fitted(image_of_two_covers(), 2, whole_image())
        .await
        .unwrap();
    let mut graph = Graph::new();
    let wall_sized = |value_kind, value: f64, bands: usize| {
        let band = vec![value; WALL_SIDE * WALL_SIDE];
        source(WALL_SIDE, DEM_CELL, 0, value_kind, vec![band; bands])
    };
    let image = graph.add_source(wall_sized(ValueKind::Continuous, 0.25, 2));
    let classes = graph.add_source(wall_sized(ValueKind::Categorical, f64::NAN, 1));
    let dem = graph.add_source(wall());
    let incidence = graph.add_transform(dem, Box::new(SunIncidence::new(SUN)));
    let lit_image = graph.add_fanin(&[image, incidence], Box::new(SunIncidenceBand::new(2)));
    let node = graph.add_fanin(&[lit_image, classes], Box::new(ClassBand::new(3)));
    let node = graph.add_transform(node, Box::new(fit.correction));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    for (row, expected) in [(165, None), (150, Some(0.25))] {
        let top = NORTH - row as f64 * DEM_CELL;
        let west = WEST + 300.0 * DEM_CELL;
        let request = WindowReq {
            bbox: Bbox::new(west, top - DEM_CELL, west + DEM_CELL, top),
            resolution: DEM_CELL,
            time: None,
        };
        let chunk = engine.pull(node, request).await.unwrap();
        for band in chunk.raster().unwrap().bands.bands() {
            let value = band.to_raster().unwrap().data()[0];
            assert_eq!(value.is_finite().then_some(value), expected, "row {row}");
        }
    }
}

#[tokio::test]
async fn a_changed_mountain_drops_the_tiles_its_shadow_falls_on() {
    let mut graph = Graph::new();
    let dem = graph.add_source(wall());
    let incidence = graph.add_transform(dem, Box::new(SunIncidence::new(SUN)));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let mut events = engine.subscribe();
    let top = NORTH - 500.0 * DEM_CELL;
    let mountain = Bbox::new(WEST + 6000.0, top - DEM_CELL, WEST + 6020.0, top);
    engine.invalidate(dem, mountain);
    let area = loop {
        let event = events.recv().await.unwrap();
        if event.node == incidence {
            break event.area;
        }
    };
    let DirtyArea::Bbox(area) = area else {
        panic!("{area:?}")
    };
    assert!(area.max_y > top + 6869.0, "{area:?}");
    assert!(area.min_y > mountain.min_y - 10.0 * DEM_CELL, "{area:?}");
}
