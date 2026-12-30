use geoplumb::caps::ValueKind;
use geoplumb::elements::{
    CarveLines, CogSrc, DepressionRouting, FlowAccumulation, RasterSrc, WideLine,
};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, Transform, WindowReq};
use terrano_core::{BandedRaster, CogParams, GeoKeyDirectory, Raster, SampleFormat, write_cog};
use topoi_core::{Coord, LineString};

const SIDE: usize = 21;
const CELL: f64 = 10.0;
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;
const STREAM_ROW: usize = 10;
const ROAD_COLUMN: usize = 10;

// a valley that falls 1 m a cell to the east, with a road 25 m above its western end across it
fn ground(row: usize, column: usize) -> f64 {
    match column {
        ROAD_COLUMN => 125.0,
        _ => 100.0 - column as f64 + 2.0 * row.abs_diff(STREAM_ROW) as f64,
    }
}

fn utm_32n() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

fn extent() -> Bbox {
    let side = SIDE as f64 * CELL;
    Bbox::new(WEST, NORTH - side, WEST + side, NORTH)
}

fn line(corners: &[(f64, f64)], width_metres: f64) -> WideLine {
    let corner = |&(column, row): &(f64, f64)| Coord::new(WEST + column * CELL, NORTH - row * CELL);
    WideLine {
        line: LineString::new(corners.iter().map(corner).collect()),
        width_metres,
    }
}

fn culvert() -> WideLine {
    line(&[(12.5, 10.5), (8.5, 10.5)], 1.0)
}

fn dem(graph: &mut Graph) -> NodeId {
    let heights = (0..SIDE * SIDE)
        .map(|index| ground(index / SIDE, index % SIDE))
        .collect();
    let dem = Raster::from_vec(SIDE, SIDE, heights, CELL, f64::NAN).unwrap();
    graph.add_source(Box::new(RasterSrc::new(
        BandedRaster::new(vec![dem]).unwrap(),
        WEST,
        NORTH,
        utm_32n(),
        ValueKind::Continuous,
    )))
}

async fn pulled(graph: Graph, node: NodeId, bbox: Bbox) -> Raster {
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let request = WindowReq {
        bbox,
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let chunk = chunk.into_raster().unwrap();
    chunk
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .into_owned()
}

#[tokio::test]
async fn water_passes_below_a_road_once_its_culvert_is_carved() {
    let square_metres_below_the_road = |lines: Vec<WideLine>| async {
        let mut graph = Graph::new();
        let mut node = dem(&mut graph);
        if !lines.is_empty() {
            let carved = CarveLines::new(utm_32n(), extent(), lines, 0.0);
            node = graph.add_transform(node, Box::new(carved));
        }
        let accumulation =
            FlowAccumulation::new(utm_32n(), extent()).with_depressions(DepressionRouting::Fill);
        let node = graph.add_transform(node, Box::new(accumulation));
        let accumulation = pulled(graph, node, extent()).await;
        accumulation.get(STREAM_ROW, ROAD_COLUMN + 2).unwrap()
    };
    let cell = CELL * CELL;
    // the road's own cells beside the stream drain there without a culvert
    assert!(square_metres_below_the_road(vec![]).await < 60.0 * cell);
    // and nearly all of the 210 cells west of the road with it
    assert!(square_metres_below_the_road(vec![culvert()]).await > 200.0 * cell);
}

#[tokio::test]
async fn only_cells_of_the_line_change_and_the_ground_past_the_raster_stays_empty() {
    let around = extent().expand(3.0 * CELL);
    let mut graph = Graph::new();
    let node = dem(&mut graph);
    let element = CarveLines::new(utm_32n(), around, vec![culvert()], 0.5);
    let node = graph.add_transform(node, Box::new(element));
    let carved = pulled(graph, node, around).await;
    assert_eq!((carved.width(), carved.height()), (SIDE + 6, SIDE + 6));
    for row in 0..SIDE + 6 {
        for column in 0..SIDE + 6 {
            let height = carved.get(row, column).unwrap();
            let is_inside = (3..SIDE + 3).contains(&row) && (3..SIDE + 3).contains(&column);
            if !is_inside {
                assert!(height.is_nan(), "{row} {column}");
                continue;
            }
            let (row, column) = (row - 3, column - 3);
            let expected = match (row, column) {
                // the valley falls 1 m a cell, under the road too
                (STREAM_ROW, 8..=12) => 100.0 - column as f64 - 0.5,
                _ => ground(row, column),
            };
            assert!((height - expected).abs() < 1e-9, "{row} {column}: {height}");
        }
    }
}

#[test]
fn lines_that_cannot_be_carved_are_refused_by_name() {
    let refused = |crs: Crs, line: WideLine, extra_depth: f64| {
        let mut graph = Graph::new();
        let node = dem(&mut graph);
        let element = CarveLines::new(crs, extent(), vec![line], extra_depth);
        graph.add_transform(node, Box::new(element));
        Engine::new(graph, 64 << 20).err().unwrap().to_string()
    };
    let far = line(&[(500.0, 2.5), (520.0, 2.5)], 1.0);
    // its box is over the corner of the area, and the line is not
    let past_the_corner = line(&[(-3.0, 1.0), (1.0, -3.0)], 1.0);
    assert!(refused(utm_32n(), far, 0.0).contains("none of the lines is in the area"));
    assert!(refused(utm_32n(), past_the_corner, 0.0).contains("none of the lines is in the area"));
    assert!(refused(utm_32n(), culvert(), -1.0).contains("the extra depth is -1"));
    assert!(refused(Crs::web_mercator(), culvert(), 0.0).contains("needs ground distances"));
}

#[tokio::test]
async fn bytes_past_the_raster_and_a_crs_in_feet_are_carved_as_they_lie() {
    // cells of 20 us survey feet, and bytes have no number that marks a missing cell
    const FEET: f64 = 20.0;
    let heights = (0..SIDE * SIDE).map(|index| if index / SIDE == 10 { 90.0 } else { 200.0 });
    let dem = Raster::from_vec(SIDE, SIDE, heights.collect(), FEET, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(2263),
        origin_x: 980_000.0,
        origin_y: 200_000.0,
        pixel_width: FEET,
        pixel_height: FEET,
        format: SampleFormat::U8,
        nodata: None,
        ..CogParams::default()
    };
    let mut file = Vec::new();
    write_cog(&dem, &params, &mut file).unwrap();
    let side = SIDE as f64 * FEET;
    let area = Bbox::new(980_000.0, 200_000.0 - side, 980_000.0 + side, 200_000.0);
    let around = area.expand(3.0 * FEET);
    let along_the_row =
        |column: f64| Coord::new(980_000.0 + column * FEET, 200_000.0 - 10.5 * FEET);
    // 30 m are 98.4 feet, so two cells to each side
    let lines = vec![WideLine {
        line: LineString::new(vec![along_the_row(-2.5), along_the_row(23.5)]),
        width_metres: 30.0,
    }];
    let mut graph = Graph::new();
    let source = CogSrc::open(&*file.leak(), ValueKind::Continuous, None).unwrap();
    let node = graph.add_source(Box::new(source));
    let carved = CarveLines::new(Crs::from_epsg(2263).unwrap(), around, lines, 0.0);
    let node = graph.add_transform(node, Box::new(carved));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let request = WindowReq {
        bbox: around,
        resolution: FEET,
        time: None,
    };
    let chunk = engine
        .pull(node, request)
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    let column: Vec<f64> = (0..SIDE + 6)
        .map(|row| band.get(row, 13).unwrap())
        .collect();
    for (row, height) in column.into_iter().enumerate() {
        match row {
            0..3 | 24.. => assert!(height.is_nan(), "{row}: {height}"),
            11..=15 => assert_eq!(height, 90.0, "{row}"),
            _ => assert_eq!(height, 200.0, "{row}"),
        }
    }
}

#[test]
fn each_line_width_and_depth_has_its_own_cached_result() {
    let identity = |lines: Vec<WideLine>, extra_depth: f64| {
        CarveLines::new(utm_32n(), extent(), lines, extra_depth).identity()
    };
    let other_line = line(&[(12.5, 11.5), (8.5, 11.5)], 1.0);
    let wider = WideLine {
        width_metres: 9.0,
        ..culvert()
    };
    let identities = [
        identity(vec![culvert()], 0.0),
        identity(vec![culvert()], 0.5),
        identity(vec![other_line], 0.0),
        identity(vec![wider], 0.0),
    ];
    for (index, one) in identities.iter().enumerate() {
        assert!(!identities[index + 1..].contains(one), "{one}");
    }
}
