use geoplumb::elements::{LasSrc, Spline};
use geoplumb::random::splitmix64;
use geoplumb::{Bbox, Crs, Engine, Error, Graph, NodeId, RasterChunk, WindowReq};
use nubis_core::{Point3, PointCloud, SplineSettings};

const SIDE: f64 = 1000.0;
const RESOLUTION: f64 = 4.0;

fn projected() -> Crs {
    Crs::from_epsg(32632).unwrap()
}

// spots on cell centers of the 4 m grid whose north-west corner is the first point
fn rough_ground() -> Vec<Point3> {
    let center = |seed: u64| (splitmix64(seed) % 250) as f64 * RESOLUTION + 0.5 * RESOLUTION;
    let corners = [(0.0, SIDE), (SIDE, 0.0)];
    let scattered: Vec<(f64, f64)> = (0..900)
        .map(|index| (center(2 * index), center(2 * index + 1)))
        .collect();
    corners
        .into_iter()
        .chain(scattered)
        .map(|(x, y)| Point3::new(x, y, 100.0 * (x / 40.0).sin() * (y / 55.0).cos()))
        .collect()
}

fn spline_graph(points: Vec<Point3>, crs: Crs) -> (Graph, NodeId) {
    let mut graph = Graph::new();
    let source = LasSrc::new(PointCloud::from_points(points), crs).unwrap();
    let las = graph.add_source(Box::new(source));
    let settings = SplineSettings::new(40.0, 0.0).unwrap();
    let element = Spline::new(settings, Some(RESOLUTION)).unwrap();
    let spline = graph.add_transform(las, Box::new(element));
    (graph, spline)
}

async fn pulled(engine: &Engine, node: NodeId, bbox: Bbox, resolution: f64) -> RasterChunk {
    let request = WindowReq {
        bbox,
        resolution,
        time: None,
    };
    engine
        .pull(node, request)
        .await
        .unwrap()
        .into_raster()
        .unwrap()
}

fn cells(chunk: &RasterChunk) -> Vec<f64> {
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    band.data().to_vec()
}

#[tokio::test]
async fn a_spline_passes_through_its_points_in_every_window() {
    let points = rough_ground();
    let (graph, spline) = spline_graph(points.clone(), projected());
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let everything = Bbox::new(0.0, 0.0, SIDE, SIDE);
    let whole = cells(&pulled(&engine, spline, everything, RESOLUTION).await);
    assert_eq!(whole.len(), 250 * 250);
    for point in &points[2..] {
        let column = (point.x / RESOLUTION) as usize;
        let row = ((SIDE - point.y) / RESOLUTION) as usize;
        let value = whole[row * 250 + column];
        assert!((value - point.z).abs() < 1e-3, "{value} not {}", point.z);
    }

    // a second engine has no cached surface, so this window is its first pull
    let (graph, spline) = spline_graph(points, projected());
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let window = Bbox::new(200.0, 300.0, 600.0, 500.0);
    let part = cells(&pulled(&engine, spline, window, RESOLUTION).await);
    let expected: Vec<f64> = (125..175)
        .flat_map(|row| whole[row * 250 + 50..row * 250 + 150].to_vec())
        .collect();
    assert_eq!(part, expected);
}

#[tokio::test]
async fn a_coarse_level_samples_the_same_surface() {
    let (graph, spline) = spline_graph(rough_ground(), projected());
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let window = Bbox::new(256.0, 232.0, 768.0, 744.0);
    let fine = cells(&pulled(&engine, spline, window, RESOLUTION).await);
    // LasSrc thins these points, 33 m apart, at 128 m
    let coarse = cells(&pulled(&engine, spline, window, 32.0 * RESOLUTION).await);
    assert_eq!((fine.len(), coarse.len()), (128 * 128, 4 * 4));
    for (index, value) in coarse.iter().enumerate() {
        let (row, column) = (index / 4 * 32 + 16, index % 4 * 32 + 16);
        let around = [(0, 0), (0, 1), (1, 0), (1, 1)]
            .map(|(up, left)| fine[(row - up) * 128 + column - left]);
        let expected = around.iter().sum::<f64>() / 4.0;
        // the corner of four 4 m cells differs from their mean by up to 0.3 on waves of 250 m and 100 m amplitude
        assert!((value - expected).abs() < 0.5, "{value} not {expected}");
    }
}

#[tokio::test]
async fn points_on_a_north_south_line_give_one_column() {
    let line = (0..=10)
        .map(|index| f64::from(index) * 100.0)
        .map(|y| Point3::new(50.0, y, 7.0))
        .collect();
    let (graph, spline) = spline_graph(line, projected());
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let beside = Bbox::new(50.0, 0.0, 58.0, SIDE);
    let values = cells(&pulled(&engine, spline, beside, RESOLUTION).await);
    for row in values.chunks(2) {
        assert!((row[0] - 7.0).abs() < 1e-9, "{}", row[0]);
        assert!(row[1].is_nan(), "{}", row[1]);
    }
}

#[test]
fn a_spline_over_degrees_is_refused() {
    let (graph, _) = spline_graph(rough_ground(), Crs::wgs84());
    match Engine::new(graph, 64 << 20) {
        Err(Error::InvalidGraph(message)) => assert!(message.contains("projected"), "{message}"),
        Err(other) => panic!("{other}"),
        Ok(_) => panic!("a spline over longitudes and latitudes was built"),
    }
}
