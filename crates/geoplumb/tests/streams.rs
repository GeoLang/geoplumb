use geoplumb::caps::ValueKind;
use geoplumb::elements::{
    RaindropEnd, RaindropPath, RaindropSettings, RasterSrc, StreamBasins, StreamLines,
    StreamSettings,
};
use geoplumb::{Bbox, Crs, Engine, Graph, Transform, VectorFeature, WindowReq};
use serde_json::json;
use terrano_core::{BandedRaster, Raster};
use topoi_core::Coord;
use topoi_core::geojson::FeatureGeometry;

const SIDE: usize = 300;
const CELL: f64 = 10.0;
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;

fn region() -> Bbox {
    let side = SIDE as f64 * CELL;
    Bbox::new(WEST, NORTH - side, WEST + side, NORTH)
}

fn center(column: usize, row: usize) -> Coord {
    Coord::new(
        WEST + (column as f64 + 0.5) * CELL,
        NORTH - (row as f64 + 0.5) * CELL,
    )
}

fn settings(cells: f64) -> StreamSettings {
    StreamSettings {
        crs: Crs::from_epsg(32632).unwrap(),
        region: region(),
        stream_square_metres: cells * CELL * CELL,
    }
}

async fn features(
    element: Box<dyn Transform>,
    height: impl Fn(usize, usize) -> f64,
) -> geoplumb::Result<Vec<VectorFeature>> {
    features_in(32632, element, height).await
}

async fn features_in(
    epsg: u32,
    element: Box<dyn Transform>,
    height: impl Fn(usize, usize) -> f64,
) -> geoplumb::Result<Vec<VectorFeature>> {
    let heights = (0..SIDE * SIDE).map(|index| height(index % SIDE, index / SIDE));
    let raster = Raster::from_vec(SIDE, SIDE, heights.collect(), CELL, f64::NAN).unwrap();
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(RasterSrc::new(
        BandedRaster::new(vec![raster]).unwrap(),
        WEST,
        NORTH,
        Crs::from_epsg(epsg).unwrap(),
        ValueKind::Continuous,
    )));
    let node = graph.add_transform(input, element);
    let engine = Engine::new(graph, 64 << 20)?;
    let whole = WindowReq {
        bbox: region(),
        resolution: CELL,
        time: None,
    };
    let pulled = engine.pull(node, whole).await?.into_vector()?;
    Ok(pulled.dissolve().features)
}

// a channel in column 150 falls 0.5 m a cell to the south, a second one in row 100 falls to it from the west,
// and the sides rise 2 m a cell
fn forked_valley(column: usize, row: usize) -> f64 {
    let main = 0.5 * (299 - row) as f64 + 2.0 * column.abs_diff(150) as f64;
    if column >= 150 {
        return main;
    }
    let side = 0.5 * (150 - column + 199) as f64 + 2.0 * row.abs_diff(100) as f64;
    main.min(side)
}

// the first cell of the main channel has 250 cells and its second 499, on the side channel they have 190 and 380
const SMALLEST_CATCHMENT: f64 = 350.0;

fn number(feature: &VectorFeature, name: &str) -> f64 {
    feature.properties[name].as_f64().unwrap()
}

fn ends(feature: &VectorFeature) -> [Coord; 2] {
    let FeatureGeometry::LineString(line) = &feature.geometry else {
        panic!("{:?}", feature.geometry);
    };
    [line.coords()[0], *line.coords().last().unwrap()]
}

fn assert_close(value: f64, expected: f64) {
    assert!((value - expected).abs() < 1e-6, "{value}, not {expected}");
}

fn assert_ends(feature: &VectorFeature, expected: [Coord; 2]) {
    for (end, expected) in ends(feature).iter().zip(expected) {
        assert_close(end.x, expected.x);
        assert_close(end.y, expected.y);
    }
}

#[tokio::test]
async fn two_streams_and_the_one_they_make_are_three_lines() {
    let element = Box::new(StreamLines::new(settings(SMALLEST_CATCHMENT)));
    let pieces = features(element, forked_valley).await.unwrap();
    let [main, side, lower] = pieces.as_slice() else {
        panic!("{pieces:?}");
    };
    // the way to the diagonal cell is the steepest for the last cell of the side channel
    let junction = center(150, 101);
    assert_ends(main, [center(150, 1), junction]);
    assert_ends(side, [center(1, 100), junction]);
    assert_ends(lower, [junction, center(150, 299)]);
    let lengths = [1000.0, 1480.0 + 200f64.sqrt(), 1980.0];
    let falls = [50.0, 75.0, 99.0];
    for ((piece, length), fall) in pieces.iter().zip(lengths).zip(falls) {
        assert_close(number(piece, "length_metres"), length);
        assert_close(number(piece, "fall_metres"), fall);
        assert_close(number(piece, "slope"), fall / length);
        assert_eq!(piece.properties["piece"], json!(piece.id));
    }
    for piece in [main, side] {
        assert_eq!(piece.properties["flows_into"], json!(lower.id));
        assert_eq!(piece.properties["strahler_order"], 1);
    }
    assert_eq!(lower.properties["flows_into"], json!(null));
    assert_eq!(lower.properties["strahler_order"], 2);
    assert_eq!(lower.properties["shreve_order"], 2);
    let horton = [main, side].map(|piece| number(piece, "horton_order"));
    assert_eq!(horton[0] + horton[1], 3.0);
    // the whole raster drains through the last cell
    assert_close(number(lower, "upstream_square_metres"), 9e6);
}

#[tokio::test]
async fn the_basins_have_the_numbers_of_the_lines_and_fill_the_valley() {
    let lines = Box::new(StreamLines::new(settings(SMALLEST_CATCHMENT)));
    let lines = features(lines, forked_valley).await.unwrap();
    let basins = Box::new(StreamBasins::new(settings(SMALLEST_CATCHMENT)));
    let basins = features(basins, forked_valley).await.unwrap();
    assert_eq!(basins.len(), 3);
    for (basin, line) in basins.iter().zip(&lines) {
        assert_eq!(basin.id, line.id);
        for name in ["piece", "flows_into"] {
            assert_eq!(basin.properties[name], line.properties[name]);
        }
    }
    let areas: Vec<f64> = basins
        .iter()
        .map(|basin| number(basin, "square_metres"))
        .collect();
    for (area, line) in areas.iter().zip(&lines[..2]) {
        assert_close(*area, number(line, "upstream_square_metres"));
    }
    assert_close(areas.iter().sum(), 9e6);
}

fn raindrop(column: usize, row: usize, ends_at: RaindropEnd) -> Box<dyn Transform> {
    let StreamSettings { crs, region, .. } = settings(1.0);
    Box::new(RaindropPath::new(RaindropSettings {
        crs,
        region,
        start: center(column, row),
        ends_at,
    }))
}

#[tokio::test]
async fn a_raindrop_runs_down_the_side_and_along_the_channel() {
    let drop = raindrop(250, 50, RaindropEnd::Edge);
    let path = features(drop, forked_valley).await.unwrap();
    assert_ends(&path[0], [center(250, 50), center(150, 299)]);
    assert_close(number(&path[0], "length_metres"), 3490.0);
    assert_close(number(&path[0], "fall_metres"), 324.5);
    assert_eq!(path[0].properties["ends"], "edge");

    let with_a_hole = |column, row| match (column, row) {
        (150, 200) => f64::NAN,
        _ => forked_valley(column, row),
    };
    let drop = raindrop(250, 50, RaindropEnd::Edge);
    let path = features(drop, with_a_hole).await.unwrap();
    assert_ends(&path[0], [center(250, 50), center(150, 199)]);
    assert_eq!(path[0].properties["ends"], "beside_no_height");

    let error = features(raindrop(150, 200, RaindropEnd::Edge), with_a_hole).await;
    assert!(error.unwrap_err().to_string().contains("no height"));
}

#[tokio::test]
async fn a_raindrop_ends_in_the_first_hollow_or_crosses_it() {
    let bowl = |column: usize, row: usize| 2.0 * (column as f64 - 120.0).hypot(row as f64 - 130.0);
    let drop = raindrop(170, 130, RaindropEnd::FirstHollow);
    let path = features(drop, bowl).await.unwrap();
    assert_ends(&path[0], [center(170, 130), center(120, 130)]);
    assert_close(number(&path[0], "fall_metres"), 100.0);
    assert_eq!(path[0].properties["ends"], "hollow");

    let path = features(raindrop(170, 130, RaindropEnd::Edge), bowl).await;
    assert_eq!(path.unwrap()[0].properties["ends"], "edge");

    let from_the_bottom = features(raindrop(120, 130, RaindropEnd::FirstHollow), bowl).await;
    let error = from_the_bottom.unwrap_err().to_string();
    assert!(error.contains("in a hollow"), "{error}");
}

#[tokio::test]
async fn a_crs_in_feet_gives_metres() {
    const NEW_YORK_IN_FEET: u32 = 2263;
    const METRES_PER_FOOT: f64 = 1200.0 / 3937.0;
    let crs = Crs::from_epsg(NEW_YORK_IN_FEET).unwrap();
    let in_feet = StreamSettings {
        crs: crs.clone(),
        stream_square_metres: SMALLEST_CATCHMENT * (CELL * METRES_PER_FOOT).powi(2),
        ..settings(1.0)
    };
    let lines = Box::new(StreamLines::new(in_feet.clone()));
    let lines = features_in(NEW_YORK_IN_FEET, lines, forked_valley).await;
    let lines = lines.unwrap();
    assert_eq!(lines.len(), 3);
    assert_close(number(&lines[2], "length_metres"), 1980.0 * METRES_PER_FOOT);
    assert_close(number(&lines[2], "fall_metres"), 99.0);
    let square_metres = 9e6 * METRES_PER_FOOT.powi(2);
    assert_close(number(&lines[2], "upstream_square_metres"), square_metres);

    let basins = Box::new(StreamBasins::new(in_feet));
    let basins = features_in(NEW_YORK_IN_FEET, basins, forked_valley).await;
    let areas = basins.unwrap();
    let areas = areas.iter().map(|basin| number(basin, "square_metres"));
    assert_close(areas.sum(), square_metres);

    let drop = Box::new(RaindropPath::new(RaindropSettings {
        crs,
        region: region(),
        start: center(250, 50),
        ends_at: RaindropEnd::Edge,
    }));
    let path = features_in(NEW_YORK_IN_FEET, drop, forked_valley).await;
    let length = number(&path.unwrap()[0], "length_metres");
    assert_close(length, 3490.0 * METRES_PER_FOOT);
}

#[test]
fn each_setting_is_in_the_identity() {
    let of_streams = |settings: StreamSettings| {
        let lines = StreamLines::new(settings.clone()).identity();
        [lines, StreamBasins::new(settings).identity()]
    };
    let smaller_region = StreamSettings {
        region: region().expand(-CELL),
        ..settings(1.0)
    };
    let mut identities: Vec<String> = [settings(1.0), settings(2.0), smaller_region]
        .into_iter()
        .flat_map(of_streams)
        .collect();
    for (column, ends_at) in [
        (1, RaindropEnd::Edge),
        (2, RaindropEnd::Edge),
        (1, RaindropEnd::FirstHollow),
    ] {
        identities.push(raindrop(column, 1, ends_at).identity());
    }
    let count = identities.len();
    identities.sort();
    identities.dedup();
    assert_eq!(identities.len(), count);
}

#[tokio::test]
async fn web_mercator_and_a_catchment_of_no_area_are_refused() {
    let in_web_mercator = StreamSettings {
        crs: Crs::web_mercator(),
        ..settings(SMALLEST_CATCHMENT)
    };
    for (settings, reason) in [
        (in_web_mercator, "ground distances"),
        (settings(0.0), "threshold"),
    ] {
        let lines = Box::new(StreamLines::new(settings.clone()));
        let basins = Box::new(StreamBasins::new(settings));
        for element in [lines as Box<dyn Transform>, basins] {
            let error = features(element, forked_valley).await.unwrap_err();
            assert!(error.to_string().contains(reason), "{error}");
        }
    }
    for (crs, start, reason) in [
        (Crs::web_mercator(), center(9, 9), "ground distances"),
        (settings(1.0).crs, center(400, 9), "outside the area"),
    ] {
        let drop = Box::new(RaindropPath::new(RaindropSettings {
            crs,
            region: region(),
            start,
            ends_at: RaindropEnd::Edge,
        }));
        let error = features(drop, forked_valley).await.unwrap_err();
        assert!(error.to_string().contains(reason), "{error}");
    }
}
