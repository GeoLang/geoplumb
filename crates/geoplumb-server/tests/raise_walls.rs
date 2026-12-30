use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::config::Config;
use geoplumb_server::raster_op::{RasterOpLimits, RasterOpRequest, RasterOpRun};
use geoplumb_server::{Layer, router};
use projicio_core::{Coord3d, Transform};
use serde_json::{Value, json};
use terrano_core::{CogParams, CogReader, GeoKeyDirectory, Raster, SampleFormat, write_cog};
use tower::ServiceExt;

const SIDE: usize = 60;
const CELL: f64 = 10.0;
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;
const WALL_COLUMN: usize = 30;

// a plain that falls 0.05 m a cell to the east, with a bank up to 503 m in its northern rows
fn ground(row: usize, column: usize) -> f64 {
    let plain = 500.0 - 0.05 * column as f64;
    plain.max(503.0 - row as f64)
}

fn place(column: f64, row: f64) -> [f64; 2] {
    let to_degrees = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let (x, y) = (WEST + column * CELL, NORTH - row * CELL);
    let place = to_degrees.convert(Coord3d::new(x, y, 0.0)).unwrap();
    [place.x, place.y]
}

fn wall_line() -> Value {
    let column = WALL_COLUMN as f64 + 0.5;
    json!({ "type": "LineString", "coordinates": [place(column, 0.5), place(column, 59.5)] })
}

fn read(file: &Path) -> Vec<f64> {
    let reader = CogReader::open(std::fs::File::open(file).unwrap()).unwrap();
    assert_eq!(reader.levels()[0].width, SIDE);
    let window = reader.read_window_bands(0, 0, 0, SIDE, SIDE).unwrap();
    window.bands()[0].data().to_vec()
}

struct Site {
    directory: tempfile::TempDir,
}

impl Site {
    fn new() -> Site {
        let directory = tempfile::tempdir().unwrap();
        let heights = (0..SIDE * SIDE)
            .map(|index| ground(index / SIDE, index % SIDE))
            .collect();
        let dem = Raster::from_vec(SIDE, SIDE, heights, CELL, f64::NAN).unwrap();
        let params = CogParams {
            geo_keys: GeoKeyDirectory::projected(32632),
            origin_x: WEST,
            origin_y: NORTH,
            pixel_width: CELL,
            pixel_height: CELL,
            format: SampleFormat::F32,
            ..CogParams::default()
        };
        let mut file = std::fs::File::create(directory.path().join("dem.tif")).unwrap();
        write_cog(&dem, &params, &mut file).unwrap();
        Site { directory }
    }

    fn open(&self, top: f64, from: &str, cell: f64) -> Result<RasterOpRun, String> {
        let op = json!({
            "kind": "raise_walls",
            "lines": [{ "value": 1, "geometry": wall_line() }],
            "top_metres": top,
            "top_measured_from": from,
        });
        self.open_op(op, cell)
    }

    fn open_op(&self, op: Value, cell: f64) -> Result<RasterOpRun, String> {
        let dem = self.directory.path().join("dem.tif");
        let dem = CogSrc::open_file(&dem, ValueKind::Continuous, None).unwrap();
        let request = RasterOpRequest {
            op,
            region: None,
            cell_size_metres: Some(cell),
            metres_per_height_unit: None,
        };
        let limits = RasterOpLimits {
            memory_bytes: 8 << 30,
            time: Duration::from_secs(900),
        };
        let dem: Arc<dyn Source> = Arc::new(dem);
        RasterOpRun::open(dem, &request, limits).map_err(|refusal| refusal.to_string())
    }
}

#[tokio::test]
async fn the_published_op_takes_a_height_or_a_level() {
    let site = Site::new();
    let result = site.directory.path().join("result.tif");
    for (top, from) in [(2.0, "ground"), (501.5, "sea_level")] {
        site.open(top, from, CELL)
            .unwrap()
            .write(&result)
            .await
            .unwrap();
        for (index, found) in read(&result).into_iter().enumerate() {
            let (row, column) = (index / SIDE, index % SIDE);
            let ground = ground(row, column);
            let expected = match (column, from) {
                (WALL_COLUMN, "ground") => ground + 2.0,
                (WALL_COLUMN, _) => ground.max(501.5),
                _ => ground,
            };
            assert!((found - expected).abs() < 1e-3, "{from} {row} {column}");
        }
    }
}

#[tokio::test]
async fn a_level_sent_as_a_height_and_the_other_way_round_are_refused() {
    let site = Site::new();
    let level_of_low_ground = site.open(101.0, "ground", CELL).err().unwrap();
    assert!(
        level_of_low_ground.contains("measured from sea_level"),
        "{level_of_low_ground}"
    );
    let error = site.open(501.5, "ground", CELL).err().unwrap();
    assert!(error.contains("at most 100 m, got 501.5"), "{error}");
    let result = site.directory.path().join("result.tif");
    for cell in [CELL, 3.0 * CELL] {
        let run = site.open(2.0, "sea_level", cell).unwrap();
        let error = run.write(&result).await.unwrap_err().to_string();
        assert!(error.contains("at 2 m above sea level"), "{error}");
    }
}

#[tokio::test]
async fn a_wall_has_the_width_of_its_number_or_the_least_width() {
    let site = Site::new();
    let result = site.directory.path().join("result.tif");
    for (number, least_width) in [(30.0, 0.0), (1.0, 30.0)] {
        let op = json!({
            "kind": "raise_walls",
            "lines": [{ "value": number, "geometry": wall_line() }],
            "top_metres": 2.0,
            "top_measured_from": "ground",
            "least_width_metres": least_width,
        });
        let run = site.open_op(op, CELL).unwrap();
        run.write(&result).await.unwrap();
        for (index, found) in read(&result).into_iter().enumerate() {
            let (row, column) = (index / SIDE, index % SIDE);
            let is_wall = column.abs_diff(WALL_COLUMN) <= 1;
            let expected = ground(row, column) + if is_wall { 2.0 } else { 0.0 };
            assert!((found - expected).abs() < 1e-3, "{number} {row} {column}");
        }
    }
}

#[test]
fn a_wall_that_is_too_wide_is_named_by_its_shape() {
    let op = json!({
        "kind": "raise_walls",
        "lines": [{ "value": 600, "geometry": wall_line() }],
        "top_metres": 2.0,
        "top_measured_from": "ground",
    });
    let error = Site::new().open_op(op, CELL).err().unwrap();
    assert!(error.starts_with("shape 1 is 600 m wide"), "{error}");
}

async fn flood_of_a_layer_file(site: &Site, top_metres: f64) -> (StatusCode, Vec<u8>) {
    let directory = site.directory.path();
    let lines = json!({
        "type": "FeatureCollection",
        "features": [{ "type": "Feature", "properties": { "size": 30 }, "geometry": wall_line() }],
    });
    std::fs::write(directory.join("dike.geojson"), lines.to_string()).unwrap();
    let folder = directory.display().to_string().replace('\\', "/");
    let (south, east) = (NORTH - SIDE as f64 * CELL, WEST + SIDE as f64 * CELL);
    let [longitude, latitude] = place(5.5, 30.5);
    let text = format!(
        r#"
[[layer]]
name = "flood"
source = {{ kind = "cog", path = "{folder}/dem.tif" }}
gray = {{ min = 0.0, max = 2.0 }}
work_area = {{ crs = "EPSG:32632", region = [{WEST:?}, {south:?}, {east:?}, {NORTH:?}], resolution = 10.0 }}

[[layer.op]]
kind = "raise_walls"
lines = "{folder}/dike.geojson"
width_property = "size"
top_metres = {top_metres:?}
top_measured_from = "sea_level"

[[layer.op]]
kind = "flood_depth"
water_level = 501.0
starting_points = [[{longitude}, {latitude}]]
"#
    );
    let layers = Layer::build_all(Config::parse(&text).unwrap(), 64 << 20, None, None);
    let app = router(layers.unwrap(), Some(directory.to_path_buf()));
    let uri =
        format!("/export/flood?bbox={WEST},{south},{east},{NORTH}&crs=EPSG:32632&resolution=10");
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 8 << 20).await;
    (status, body.unwrap().to_vec())
}

#[tokio::test]
async fn a_layer_file_floods_the_river_side_of_a_wall_only() {
    let site = Site::new();
    let (status, body) = flood_of_a_layer_file(&site, 501.5).await;
    assert_eq!(status, StatusCode::OK);
    let result = site.directory.path().join("result.tif");
    std::fs::write(&result, body).unwrap();
    for (index, depth) in read(&result).into_iter().enumerate() {
        let (row, column) = (index / SIDE, index % SIDE);
        let water = 501.0 - ground(row, column);
        let expected = match (column + 1 < WALL_COLUMN, water > 0.01) {
            (true, true) => water,
            // the edge of the water
            (true, false) if water > -0.01 => continue,
            _ => 0.0,
        };
        let depth = if depth.is_nan() { 0.0 } else { depth };
        assert!((depth - expected).abs() < 1e-3, "{row} {column}: {depth}");
    }
}

#[tokio::test]
async fn a_wall_under_the_ground_is_an_error_of_the_request() {
    let (status, body) = flood_of_a_layer_file(&Site::new(), 3.0).await;
    let reason = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{reason}");
    assert!(reason.contains("at 3 m above sea level"), "{reason}");
}

#[tokio::test]
async fn a_closed_line_is_a_ring() {
    let site = Site::new();
    let result = site.directory.path().join("result.tif");
    let corners = [
        (40.5, 40.5),
        (50.5, 40.5),
        (50.5, 50.5),
        (40.5, 50.5),
        (40.5, 40.5),
    ];
    let ring = corners.map(|(column, row)| place(column, row));
    let op = json!({
        "kind": "raise_walls",
        "lines": [{ "value": 1, "geometry": { "type": "LineString", "coordinates": ring } }],
        "top_metres": 2.0,
        "top_measured_from": "ground",
    });
    site.open_op(op, CELL)
        .unwrap()
        .write(&result)
        .await
        .unwrap();
    let raised = |row: usize, column: usize| {
        let found = read(&result)[row * SIDE + column];
        found - ground(row, column) > 1.0
    };
    assert!(raised(40, 45) && raised(45, 40) && raised(50, 45) && raised(45, 50));
    assert!(!raised(45, 45));
}
