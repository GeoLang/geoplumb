use geoplumb::caps::ValueKind;
use geoplumb::elements::{
    BlockedCrossings, BlockedCrossingsSettings, CarveLines, NumberedLine, RasterSrc, WideLine,
};
use geoplumb::{Bbox, Crs, Engine, Graph, Transform, VectorFeature, WindowReq};
use terrano_core::{BandedRaster, Raster};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString};

const ROWS: usize = 40;
const COLUMNS: usize = 60;
const CELL: f64 = 10.0;
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;
const BRIDGE_COLUMN: usize = 40;

// a valley that falls 1 m a cell to the east, with a road 5 m over the stream and one with an opening for it
fn ground(row: usize, column: usize) -> f64 {
    let valley = 200.0 - column as f64 + 3.0 * row.abs_diff(20) as f64;
    match column {
        19..=21 => valley.max(185.0),
        BRIDGE_COLUMN if row != 20 => valley.max(165.0),
        _ => valley,
    }
}

fn line(corners: [(f64, f64); 2]) -> LineString {
    let corner = |(column, row): (f64, f64)| Coord::new(WEST + column * CELL, NORTH - row * CELL);
    LineString::new(corners.map(corner).to_vec())
}

fn settings(least_height: f64) -> BlockedCrossingsSettings {
    let road = |number: f64, column: f64| NumberedLine {
        line: line([(column, 5.0), (column, 35.0)]),
        number,
    };
    BlockedCrossingsSettings {
        crs: Crs::from_epsg(32632).unwrap(),
        region: extent(),
        roads: vec![road(8.0, 40.5), road(7.0, 20.5), road(9.0, 50.5)],
        streams: vec![NumberedLine {
            line: line([(59.5, 20.5), (0.5, 20.5)]),
            number: 3.0,
        }],
        // the road is 30 m wide here, and two cells beside the crossing are read too
        road_width_metres: 10.0,
        least_height,
    }
}

fn extent() -> Bbox {
    let (width, height) = (COLUMNS as f64 * CELL, ROWS as f64 * CELL);
    Bbox::new(WEST, NORTH - height, WEST + width, NORTH)
}

async fn found(culverts: Vec<WideLine>, settings: BlockedCrossingsSettings) -> Vec<VectorFeature> {
    let heights = (0..ROWS * COLUMNS)
        .map(|index| ground(index / COLUMNS, index % COLUMNS))
        .collect();
    let dem = Raster::from_vec(COLUMNS, ROWS, heights, CELL, f64::NAN).unwrap();
    let mut graph = Graph::new();
    let mut node = graph.add_source(Box::new(RasterSrc::new(
        BandedRaster::new(vec![dem]).unwrap(),
        WEST,
        NORTH,
        settings.crs.clone(),
        ValueKind::Continuous,
    )));
    if !culverts.is_empty() {
        let carved = CarveLines::new(settings.crs.clone(), extent(), culverts, 0.0);
        node = graph.add_transform(node, Box::new(carved));
    }
    let node = graph.add_transform(node, Box::new(BlockedCrossings::new(settings)));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let request = WindowReq {
        bbox: extent(),
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    chunk.into_vector().unwrap().features
}

#[tokio::test]
async fn only_the_road_that_dams_the_stream_is_a_point_until_its_culvert_is_carved() {
    let blocked = found(vec![], settings(0.5)).await;
    assert_eq!(blocked.len(), 1);
    let FeatureGeometry::Point(at) = &blocked[0].geometry else {
        panic!("{:?}", blocked[0].geometry);
    };
    assert!((at.0.x - (WEST + 20.5 * CELL)).abs() < 1e-6);
    assert!((at.0.y - (NORTH - 20.5 * CELL)).abs() < 1e-6);
    let number = |name: &str| blocked[0].properties[name].as_f64().unwrap();
    assert_eq!((number("road"), number("stream")), (7.0, 3.0));
    // the crest is at 185 and the ground before it at 182
    assert!((number("dam_metres") - 3.0).abs() < 1e-9);

    assert!(found(vec![], settings(3.5)).await.is_empty());
    let culvert = WideLine {
        line: line([(17.5, 20.5), (23.5, 20.5)]),
        width_metres: 1.0,
    };
    assert!(found(vec![culvert], settings(0.5)).await.is_empty());
}

#[tokio::test]
async fn a_dam_past_the_area_is_no_point() {
    // the area ends inside the embankment, before the middle of its road
    let west_of_the_road = Bbox {
        max_x: WEST + 20.0 * CELL,
        ..extent()
    };
    let mut settings = BlockedCrossingsSettings {
        region: west_of_the_road,
        ..settings(0.5)
    };
    settings.roads.push(NumberedLine {
        line: line([(5.5, 5.0), (5.5, 35.0)]),
        number: 6.0,
    });
    assert!(found(vec![], settings).await.is_empty());
}

#[test]
fn roads_and_streams_have_their_own_cached_result() {
    let of = |settings: BlockedCrossingsSettings| BlockedCrossings::new(settings).identity();
    let mut swapped = settings(0.5);
    std::mem::swap(&mut swapped.roads, &mut swapped.streams);
    let mut renumbered = settings(0.5);
    renumbered.roads[0].number = 5.0;
    let identities = [
        of(settings(0.5)),
        of(settings(0.6)),
        of(swapped),
        of(renumbered),
    ];
    for (index, one) in identities.iter().enumerate() {
        assert!(!identities[index + 1..].contains(one), "{one}");
    }
}
