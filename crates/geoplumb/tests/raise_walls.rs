use geoplumb::caps::ValueKind;
use geoplumb::elements::{
    CogSrc, DepressionRouting, FloodDepth, FlowAccumulation, RaiseWalls, RasterSrc, Runoff,
    WideLine,
};
use geoplumb::{Bbox, Crs, Engine, Error, Graph, NodeId, Transform, WindowReq};
use terrano_core::{
    BandedRaster, CogParams, Crest, GeoKeyDirectory, Raster, SampleFormat, Storm, write_cog,
};
use topoi_core::{Coord, LineString};

const SIDE: usize = 20;
const CELL: f64 = 10.0;
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;
const GROUND: f64 = 100.0;

// a plain that falls 0.1 m a cell to the south east corner
fn ground(row: usize, column: usize) -> f64 {
    GROUND - 0.1 * (row + column) as f64
}

fn utm_32n() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

fn extent() -> Bbox {
    let side = SIDE as f64 * CELL;
    Bbox::new(WEST, NORTH - side, WEST + side, NORTH)
}

fn line(corners: &[(f64, f64)]) -> WideLine {
    let corner = |&(column, row): &(f64, f64)| Coord::new(WEST + column * CELL, NORTH - row * CELL);
    WideLine {
        line: LineString::new(corners.iter().map(corner).collect()),
        width_metres: 1.0,
    }
}

// from the lower left corner to the upper right one
fn dike() -> Vec<WideLine> {
    vec![line(&[(0.4, 19.4), (19.4, 0.4)])]
}

fn dike_with_a_gap() -> Vec<WideLine> {
    vec![
        line(&[(0.4, 19.4), (8.4, 11.4)]),
        line(&[(11.4, 8.4), (19.4, 0.4)]),
    ]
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

async fn pulled(graph: Graph, node: NodeId, resolution: f64) -> Result<Raster, Error> {
    let engine = Engine::new(graph, 64 << 20)?;
    let request = WindowReq {
        bbox: extent(),
        resolution,
        time: None,
    };
    let chunk = engine.pull(node, request).await?.into_raster()?;
    Ok(chunk.bands.band(0).unwrap().to_raster()?.into_owned())
}

async fn after(lines: Vec<WideLine>, crest: Crest, op: Box<dyn Transform>) -> Raster {
    let mut graph = Graph::new();
    let mut node = dem(&mut graph);
    if !lines.is_empty() {
        let walls = RaiseWalls::new(utm_32n(), extent(), lines, crest);
        node = graph.add_transform(node, Box::new(walls));
    }
    let node = graph.add_transform(node, op);
    pulled(graph, node, CELL).await.unwrap()
}

#[tokio::test]
async fn a_dike_keeps_a_flood_out_and_one_with_a_gap_does_not() {
    let depth_of_the_site = |lines: Vec<WideLine>, crest_level: f64| async move {
        let river = Coord::new(WEST + 5.0, NORTH - 5.0);
        let flood = FloodDepth::new(101.0, vec![river], None);
        let depth = after(lines, Crest::AboveSeaLevel(crest_level), Box::new(flood)).await;
        assert!((depth.get(0, 0).unwrap() - 1.0).abs() < 1e-3);
        depth.get(SIDE - 1, SIDE - 1).unwrap()
    };
    let flooded = 101.0 - ground(SIDE - 1, SIDE - 1);
    let is_flooded = |depth: f64| (depth - flooded).abs() < 1e-3;
    assert!(is_flooded(depth_of_the_site(vec![], 102.0).await));
    assert!(depth_of_the_site(dike(), 102.0).await.is_nan());
    assert!(is_flooded(depth_of_the_site(dike(), 100.5).await));
    assert!(is_flooded(
        depth_of_the_site(dike_with_a_gap(), 102.0).await
    ));
}

#[tokio::test]
async fn runoff_goes_around_a_wall_and_through_its_gap() {
    let site_cells = |lines: Vec<WideLine>| async {
        let flow =
            FlowAccumulation::new(utm_32n(), extent()).with_depressions(DepressionRouting::Fill);
        let area = after(lines, Crest::AboveGround(5.0), Box::new(flow)).await;
        area.get(SIDE - 1, SIDE - 1).unwrap() / (CELL * CELL)
    };
    // 190 cells are below the wall, and it has 20 cells on its line and 19 beside their corners
    assert!(site_cells(dike()).await <= 229.0);
    assert!(site_cells(dike_with_a_gap()).await > 300.0);
}

#[tokio::test]
async fn the_rain_of_a_storm_stands_before_a_wall() {
    let depth_before_the_wall = |lines: Vec<WideLine>| async {
        let storm = Storm {
            rainfall_metres_per_second: 0.05 / 3600.0,
            infiltration_metres_per_second: 0.0,
            duration_seconds: 3600.0,
            manning_roughness: 0.03,
        };
        let runoff = Runoff::new(utm_32n(), extent(), storm);
        let depth = after(lines, Crest::AboveGround(5.0), Box::new(runoff)).await;
        depth.get(8, 9).unwrap()
    };
    let without = depth_before_the_wall(vec![]).await;
    let with = depth_before_the_wall(dike()).await;
    assert!(with > 3.0 * without, "{with} {without}");
}

#[tokio::test]
async fn a_top_under_the_ground_is_an_error_at_the_cells_of_the_dem_only() {
    let walls = |resolution: f64| {
        let mut graph = Graph::new();
        let node = dem(&mut graph);
        let element = RaiseWalls::new(utm_32n(), extent(), dike(), Crest::AboveSeaLevel(3.0));
        let node = graph.add_transform(node, Box::new(element));
        pulled(graph, node, resolution)
    };
    let error = walls(CELL).await.unwrap_err();
    assert!(matches!(error, Error::NoWallAboveGround(_)), "{error}");
    assert!(error.to_string().contains("at 3 m above sea level"));
    assert!(walls(2.0 * CELL).await.is_ok());
}

#[test]
fn walls_that_cannot_be_built_are_refused_by_name() {
    let refused = |crs: Crs, line: WideLine, crest: Crest| {
        let mut graph = Graph::new();
        let node = dem(&mut graph);
        let element = RaiseWalls::new(crs, extent(), vec![line], crest);
        graph.add_transform(node, Box::new(element));
        Engine::new(graph, 64 << 20).err().unwrap().to_string()
    };
    let near = || line(&[(2.5, 2.5), (8.5, 2.5)]);
    let far = line(&[(500.0, 2.5), (520.0, 2.5)]);
    let low = Crest::AboveGround(2.0);
    assert!(refused(utm_32n(), far, low).contains("none of the lines is in the area"));
    assert!(refused(Crs::web_mercator(), near(), low).contains("needs ground distances"));
    for height in [0.0, -2.0, 101.0, f64::NAN] {
        let error = refused(utm_32n(), near(), Crest::AboveGround(height));
        assert!(error.contains("above the ground is above 0"), "{error}");
    }
}

#[test]
fn each_line_width_and_top_has_its_own_cached_result() {
    let identity = |lines: Vec<WideLine>, crest: Crest| {
        RaiseWalls::new(utm_32n(), extent(), lines, crest).identity()
    };
    let wider = |width_metres: f64| {
        vec![WideLine {
            width_metres,
            ..line(&[(0.4, 19.4), (19.4, 0.4)])
        }]
    };
    let identities = [
        identity(dike(), Crest::AboveGround(5.0)),
        identity(dike(), Crest::AboveGround(6.0)),
        identity(dike(), Crest::AboveSeaLevel(5.0)),
        identity(
            vec![line(&[(0.4, 9.4), (9.4, 0.4)])],
            Crest::AboveGround(5.0),
        ),
        identity(wider(30.0), Crest::AboveGround(5.0)),
    ];
    for (index, one) in identities.iter().enumerate() {
        assert!(!identities[index + 1..].contains(one), "{one}");
    }
}

#[tokio::test]
async fn bytes_past_the_raster_are_no_ground_and_a_width_is_in_metres_in_a_crs_in_feet() {
    // cells of 20 us survey feet, and bytes have no number that marks a missing cell
    const FEET: f64 = 20.0;
    const SOUTH_EAST: f64 = SIDE as f64 * FEET;
    let dem = Raster::from_vec(SIDE, SIDE, vec![100.0; SIDE * SIDE], FEET, f64::NAN).unwrap();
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
    let area = Bbox::new(
        980_000.0,
        200_000.0 - SOUTH_EAST,
        980_000.0 + SOUTH_EAST,
        200_000.0,
    );
    let around = area.expand(3.0 * FEET);
    let along_the_row =
        |column: f64| Coord::new(980_000.0 + column * FEET, 200_000.0 - 10.5 * FEET);
    // 30 m are 98.4 feet, so two cells to each side
    let lines = vec![WideLine {
        line: LineString::new(vec![along_the_row(-2.5), along_the_row(22.5)]),
        width_metres: 30.0,
    }];
    let mut graph = Graph::new();
    let source = CogSrc::open(&*file.leak(), ValueKind::Continuous, None).unwrap();
    let node = graph.add_source(Box::new(source));
    let crs = Crs::from_epsg(2263).unwrap();
    let walls = RaiseWalls::new(crs, around, lines, Crest::AboveGround(5.0));
    let node = graph.add_transform(node, Box::new(walls));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let request = WindowReq {
        bbox: around,
        resolution: FEET,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let chunk = chunk.into_raster().unwrap();
    let raised = chunk.bands.band(0).unwrap().to_raster().unwrap();
    // three cells past the raster to each side
    assert!(raised.get(13, 1).unwrap().is_nan());
    for row in 3..SIDE + 3 {
        let expected = if (11..=15).contains(&row) {
            105.0
        } else {
            100.0
        };
        assert_eq!(raised.get(row, 13), Some(expected), "{row}");
    }
}
