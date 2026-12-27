use geoplumb::caps::ValueKind;
use geoplumb::elements::{Geomorphon, RasterSrc, Reproject};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, CellSpacing, Raster, geomorphon};

const SIDE: usize = 600;
const PIXEL: f64 = 10.0;
const LEFT: f64 = 400_000.0;
const TOP: f64 = 5_200_000.0;

fn raster(pixel: f64, elevation: fn(usize, usize) -> f64) -> Raster {
    let cells = (0..SIDE * SIDE)
        .map(|index| elevation(index % SIDE, index / SIDE))
        .collect();
    Raster::from_vec(SIDE, SIDE, cells, pixel, f64::NAN).unwrap()
}

fn source(raster: Raster, left: f64, top: f64, crs: Crs) -> Box<RasterSrc> {
    let bands = BandedRaster::new(vec![raster]).unwrap();
    Box::new(RasterSrc::new(bands, left, top, crs, ValueKind::Continuous))
}

fn utm(elevation: fn(usize, usize) -> f64) -> Box<RasterSrc> {
    let crs = Crs::from_epsg(32632).unwrap();
    source(raster(PIXEL, elevation), LEFT, TOP, crs)
}

fn hills(col: usize, row: usize) -> f64 {
    if (300..310).contains(&col) && (250..262).contains(&row) {
        return f64::NAN;
    }
    let (x, y) = (col as f64, row as f64);
    let height = 40.0 * (x / 23.0).sin() * (y / 31.0).cos() + 6.0 * (x / 5.0 + y / 7.0).sin();
    let has_lakes = col < 300;
    if has_lakes { height.max(-20.0) } else { height }
}

// the crest lies in the middle of cells 300 to 303, one cell of the level four times coarser
fn ridge(col: usize, _row: usize) -> f64 {
    -(col as f64 - 301.5).abs()
}

async fn values(engine: &Engine, node: NodeId, bbox: Bbox, resolution: f64) -> Vec<f64> {
    let request = WindowReq {
        bbox,
        resolution,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let band = chunk.raster().unwrap().bands.band(0).unwrap();
    let raster = band.to_raster().unwrap();
    let code = |&value: &f64| if raster.is_nodata(value) { 0.0 } else { value };
    raster.data().iter().map(code).collect()
}

fn square(left: f64, top: f64, side: f64) -> Bbox {
    Bbox::new(left, top - side, left + side, top)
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
    for (epsg, pixel, left, top, spacing) in [
        (32632, PIXEL, LEFT, TOP, even),
        (4326, pixel_degrees, 7.0, 60.0, narrow),
    ] {
        let whole = geomorphon(&raster(pixel, hills), spacing, 215.0, 1.0).unwrap();
        for code in 1..=10 {
            assert!(whole.data().contains(&f64::from(code)), "no cell of {code}");
        }
        let mut graph = Graph::new();
        let input = source(
            raster(pixel, hills),
            left,
            top,
            Crs::from_epsg(epsg).unwrap(),
        );
        let input = graph.add_source(input);
        let landforms = Geomorphon::new(215.0, 1.0).unwrap();
        let node = graph.add_transform(input, Box::new(landforms));
        let engine = Engine::new(graph, 64 << 20).unwrap();
        let extent = square(left, top, SIDE as f64 * pixel);
        let chunked = values(&engine, node, extent, pixel).await;
        let differing = whole.data().iter().zip(&chunked).filter(|(a, b)| a != b);
        assert_eq!(differing.count(), 0, "EPSG:{epsg}");
    }
}

#[tokio::test]
async fn a_level_with_cells_wider_than_the_search_reads_the_nearest_cells() {
    let mut graph = Graph::new();
    let input = graph.add_source(utm(ridge));
    let node = graph.add_transform(input, Box::new(Geomorphon::new(35.0, 1.0).unwrap()));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let extent = square(LEFT, TOP, SIDE as f64 * PIXEL);
    let coarse = values(&engine, node, extent, 4.0 * PIXEL).await;
    let middle_row = &coarse[75 * 150..76 * 150];
    assert_eq!(middle_row[74..77], [6.0, 3.0, 6.0]);
}

#[tokio::test]
async fn no_zoom_blends_two_classes_into_a_third() {
    let mut graph = Graph::new();
    let input = graph.add_source(utm(ridge));
    let landforms = graph.add_transform(input, Box::new(Geomorphon::new(35.0, 1.0).unwrap()));
    let node = graph.add_transform(landforms, Box::new(Reproject::new(Crs::web_mercator())));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let extent = engine.extent(node).unwrap();
    for resolution in [7.0, 20.0, 60.0, 130.0] {
        let codes = values(&engine, node, extent, resolution).await;
        assert!(codes.contains(&3.0) && codes.contains(&6.0));
        let blended = codes.iter().find(|code| ![0.0, 3.0, 6.0].contains(code));
        assert_eq!(blended, None, "at {resolution} m");
    }
}

#[test]
fn a_search_within_one_cell_is_refused() {
    let mut graph = Graph::new();
    let input = graph.add_source(utm(ridge));
    graph.add_transform(input, Box::new(Geomorphon::new(PIXEL, 1.0).unwrap()));
    let error = Engine::new(graph, 64 << 20).err().unwrap().to_string();
    assert!(error.contains("search of 10 m"), "{error}");
}
