use geoplumb::caps::ValueKind;
use geoplumb::elements::{RasterSrc, SmoothTerrain, SmoothingStrength};
use geoplumb::window::DirtyArea;
use geoplumb::{Bbox, Crs, Engine, Graph, Transform, WindowReq};
use terrano_core::{BandedRaster, CellSpacing, Raster, smooth_terrain};

const SIDE: usize = 600;
const PIXEL: f64 = 2.0;

fn noisy_hills(pixel: f64) -> Raster {
    let height = |index: usize| {
        let (col, row) = (index % SIDE, index / SIDE);
        // chunks are 256 cells a side
        if (250..262).contains(&col) && (300..310).contains(&row) {
            return f64::NAN;
        }
        let (x, y) = (col as f64, row as f64);
        let noise = 0.3 * (x * 12.9898 + y * 78.233).sin();
        500.0 + 8.0 * (x / 23.0).sin() * (y / 31.0).cos() + noise
    };
    let cells = (0..SIDE * SIDE).map(height).collect();
    Raster::from_vec(SIDE, SIDE, cells, pixel, f64::NAN).unwrap()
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
        (32632, PIXEL, 400_000.0, 5_200_000.0, even),
        (4326, pixel_degrees, 7.0, 60.0, narrow),
    ] {
        let dem = noisy_hills(pixel);
        let whole = smooth_terrain(&dem, spacing, 20.0, 0.5).unwrap();
        let changed = |(before, after): (&f64, &f64)| (before - after).abs() > 0.01;
        let cells = dem.data().iter().zip(whole.data());
        assert!(cells.filter(|pair| changed(*pair)).count() > SIDE * SIDE / 2);

        let bands = BandedRaster::new(vec![dem]).unwrap();
        let crs = Crs::from_epsg(epsg).unwrap();
        let mut graph = Graph::new();
        let input = RasterSrc::new(bands, left, top, crs, ValueKind::Continuous);
        let input = graph.add_source(Box::new(input));
        let element = SmoothTerrain::new(SmoothingStrength::Medium, 0.5).unwrap();
        let node = graph.add_transform(input, Box::new(element));
        let engine = Engine::new(graph, 64 << 20).unwrap();
        let side = SIDE as f64 * pixel;
        let request = WindowReq {
            bbox: Bbox::new(left, top - side, left + side, top),
            resolution: pixel,
            time: None,
        };
        let chunk = engine.pull(node, request).await.unwrap();
        let band = chunk.raster().unwrap().bands.band(0).unwrap();
        let chunked = band.to_raster().unwrap();
        for (index, (whole, chunked)) in whole.data().iter().zip(chunked.data()).enumerate() {
            let same = *whole as f32 == *chunked as f32 || whole.is_nan() && chunked.is_nan();
            let (col, row) = (index % SIDE, index / SIDE);
            assert!(same, "EPSG:{epsg} {col} {row}: {whole} and {chunked}");
        }
    }
}

#[test]
fn a_changed_cell_spreads_11_cells_and_each_setting_has_its_identity() {
    let element = |strength, change| SmoothTerrain::new(strength, change).unwrap();
    let medium = element(SmoothingStrength::Medium, 0.5);
    let DirtyArea::Bbox(spread) = medium.spread(&Bbox::new(100.0, 200.0, 102.0, 202.0), 2.0) else {
        panic!("the change of a cell has an end");
    };
    assert_eq!(spread, Bbox::new(78.0, 178.0, 124.0, 224.0));
    let identity = medium.identity();
    assert_ne!(identity, element(SmoothingStrength::Light, 0.5).identity());
    assert_ne!(identity, element(SmoothingStrength::Medium, 0.6).identity());
}
