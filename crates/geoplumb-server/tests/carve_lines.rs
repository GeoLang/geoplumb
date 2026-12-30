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
const STREAM_ROW: usize = 30;
const PLENTY: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};

// a valley that falls 1 m a cell to the east, with a road three cells wide across it
fn ground(row: usize, column: usize) -> f64 {
    match column {
        29..=31 => 550.0,
        _ => 500.0 - column as f64 + 2.0 * row.abs_diff(STREAM_ROW) as f64,
    }
}

fn carved_ground(row: usize, column: usize) -> f64 {
    match (row, column) {
        // 5 m wide leaves the cells beside the line, and 0.25 m are the extra depth
        (STREAM_ROW, 25..=35) => 500.0 - column as f64 - 0.25,
        _ => ground(row, column),
    }
}

fn write_dem(path: &Path) {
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
    write_cog(&dem, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn culvert() -> Value {
    let to_degrees = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let place = |column: f64| {
        let (x, y) = (WEST + column * CELL, NORTH - 30.5 * CELL);
        let place = to_degrees.convert(Coord3d::new(x, y, 0.0)).unwrap();
        [place.x, place.y]
    };
    json!({ "type": "LineString", "coordinates": [place(25.5), place(35.5)] })
}

fn assert_carved(file: &Path) {
    let reader = CogReader::open(std::fs::File::open(file).unwrap()).unwrap();
    assert_eq!(reader.levels()[0].width, SIDE);
    let window = reader.read_window_bands(0, 0, 0, SIDE, SIDE).unwrap();
    for (index, height) in window.bands()[0].data().iter().enumerate() {
        let (row, column) = (index / SIDE, index % SIDE);
        let expected = carved_ground(row, column);
        assert!(
            (height - expected).abs() < 1e-4,
            "{row} {column}: {height} {expected}"
        );
    }
}

struct Site {
    directory: tempfile::TempDir,
}

impl Site {
    fn new() -> Site {
        let directory = tempfile::tempdir().unwrap();
        write_dem(&directory.path().join("dem.tif"));
        Site { directory }
    }

    fn open(&self, op: Value) -> Result<RasterOpRun, String> {
        let dem = self.directory.path().join("dem.tif");
        let dem = CogSrc::open_file(&dem, ValueKind::Continuous, None).unwrap();
        let request = RasterOpRequest {
            op,
            region: None,
            cell_size_metres: None,
            metres_per_height_unit: None,
        };
        let dem: Arc<dyn Source> = Arc::new(dem);
        RasterOpRun::open(dem, &request, PLENTY).map_err(|refusal| refusal.to_string())
    }
}

fn carve(width: f64, geometry: Value) -> Value {
    json!({
        "kind": "carve_lines",
        "lines": [{ "value": width, "geometry": geometry }],
        "extra_depth_metres": 0.25,
    })
}

#[tokio::test]
async fn the_published_op_cuts_a_culvert_through_a_road() {
    let site = Site::new();
    let result = site.directory.path().join("result.tif");
    let run = site.open(carve(5.0, culvert())).unwrap();
    run.write(&result).await.unwrap();
    assert_carved(&result);
}

#[test]
fn the_width_of_a_line_counts_in_its_time_and_memory() {
    let site = Site::new();
    let [narrow, wide] = [5.0, 95.0].map(|width| site.open(carve(width, culvert())).unwrap());
    assert!(wide.estimated_time() > narrow.estimated_time());
    assert!(wide.memory_bytes() > narrow.memory_bytes());
}

#[test]
fn shapes_that_are_no_lines_in_the_area_are_refused() {
    let site = Site::new();
    let refused = |width: f64, geometry: Value| site.open(carve(width, geometry)).err().unwrap();
    let point = json!({ "type": "Point", "coordinates": [7.7, 46.9] });
    assert!(refused(5.0, point).contains("shape 1 is a point, and the op takes lines"));
    let far = json!({ "type": "LineString", "coordinates": [[7.0, 6.0], [7.1, 6.0]] });
    assert!(refused(5.0, far).contains("none of the lines is in the area"));
    assert!(refused(5000.0, culvert()).contains("5000 m wide"));
}

#[tokio::test]
async fn a_layer_file_cuts_the_lines_of_a_geojson_file() {
    let site = Site::new();
    let directory = site.directory.path();
    let lines = json!({
        "type": "FeatureCollection",
        "features": [{ "type": "Feature", "properties": { "size": 5 }, "geometry": culvert() }],
    });
    std::fs::write(directory.join("culverts.geojson"), lines.to_string()).unwrap();
    let folder = directory.display().to_string().replace('\\', "/");
    let (south, east) = (NORTH - SIDE as f64 * CELL, WEST + SIDE as f64 * CELL);
    let text = |width_property: &str| {
        format!(
            r#"
[[layer]]
name = "repaired"
source = {{ kind = "cog", path = "{folder}/dem.tif" }}
work_area = {{ crs = "EPSG:32632", region = [{WEST:?}, {south:?}, {east:?}, {NORTH:?}], resolution = 10.0 }}

[[layer.op]]
kind = "carve_lines"
lines = "{folder}/culverts.geojson"
width_property = "{width_property}"
extra_depth_metres = 0.25
"#
        )
    };
    let build = |width_property: &str| {
        let config = Config::parse(&text(width_property)).unwrap();
        Layer::build_all(config, 64 << 20, None, None)
    };
    let error = build("span").err().unwrap();
    assert!(error.contains("shape 1 has no number in span"), "{error}");

    let app = router(build("size").unwrap(), Some(directory.to_path_buf()));
    let uri =
        format!("/export/repaired?bbox={WEST},{south},{east},{NORTH}&crs=EPSG:32632&resolution=10");
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = app.oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 8 << 20).await;
    let result = directory.join("result.tif");
    std::fs::write(&result, body.unwrap()).unwrap();
    assert_carved(&result);
}

// the places as columns and rows of the dem
fn line(corners: &[(f64, f64)]) -> Value {
    json!({ "type": "LineString", "coordinates": places(corners) })
}

fn places(corners: &[(f64, f64)]) -> Vec<[f64; 2]> {
    let to_degrees = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let place = |&(column, row): &(f64, f64)| {
        let (x, y) = (WEST + column * CELL, NORTH - row * CELL);
        let place = to_degrees.convert(Coord3d::new(x, y, 0.0)).unwrap();
        [place.x, place.y]
    };
    corners.iter().map(place).collect()
}

#[tokio::test]
async fn every_part_of_a_multilinestring_is_cut_with_the_least_width() {
    let site = Site::new();
    let result = site.directory.path().join("result.tif");
    let [upper, lower] = [10.5, 45.5].map(|row| places(&[(25.5, row), (35.5, row)]));
    let op = json!({
        "kind": "carve_lines",
        "lines": [{
            "value": 1,
            "geometry": { "type": "MultiLineString", "coordinates": [upper, lower] },
        }],
        // the cells beside the line are 10 m from its middle
        "least_width_metres": 24.0,
    });
    site.open(op).unwrap().write(&result).await.unwrap();
    let reader = CogReader::open(std::fs::File::open(&result).unwrap()).unwrap();
    let window = reader.read_window_bands(0, 0, 0, SIDE, SIDE).unwrap();
    let height = |row: usize| window.bands()[0].get(row, 30).unwrap();
    for row in [10, 45] {
        let bed = ground(row, 25) - 5.0;
        for beside in row - 1..=row + 1 {
            assert!(
                (height(beside) - bed).abs() < 1e-3,
                "{beside}: {}",
                height(beside)
            );
        }
        assert_eq!((height(row - 2), height(row + 2)), (550.0, 550.0));
    }
}

#[test]
fn a_line_that_cannot_be_cut_is_named_by_its_shape() {
    let site = Site::new();
    let refused = |value: f64, geometry: Value| {
        let mut op = carve(5.0, culvert());
        let lines = op["lines"].as_array_mut().unwrap();
        lines.push(json!({ "value": value, "geometry": geometry }));
        site.open(op).err().unwrap()
    };
    let ring = line(&[(5.0, 5.0), (9.0, 5.0), (9.0, 9.0), (5.0, 5.0)]);
    let reason = refused(5.0, ring);
    assert!(
        reason.starts_with("shape 2 ends where it starts"),
        "{reason}"
    );
    // the diameter of a pipe in millimetres
    let reason = refused(600.0, culvert());
    assert!(reason.starts_with("shape 2 is 600 m wide"), "{reason}");
    assert!(refused(0.0, culvert()).starts_with("shape 2 is 0 m wide"));
}

fn blocked(roads: Value, streams: Value) -> Value {
    json!({ "kind": "blocked_crossings", "roads": roads, "streams": streams })
}

fn assert_dam(file: &Path, expected: [f64; 2]) {
    let written: Value = serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap();
    let features = written["features"].as_array().unwrap();
    assert_eq!(features.len(), 1, "{features:?}");
    let number = |name: &str| features[0]["properties"][name].as_f64().unwrap();
    assert_eq!((number("road"), number("stream")), (4.0, 6.0));
    // the road is at 550 and the ground before it at 472
    let dam = number("dam_metres");
    assert!((dam - 78.0).abs() < 0.01, "{dam}");
    for axis in 0..2 {
        let found = features[0]["geometry"]["coordinates"][axis]
            .as_f64()
            .unwrap();
        let tolerance = 1e-8 * expected[axis].abs();
        assert!((found - expected[axis]).abs() < tolerance, "{found}");
    }
}

const ROAD: [(f64, f64); 2] = [(30.5, 10.0), (30.5, 50.0)];
const STREAM: [(f64, f64); 2] = [(0.5, 30.5), (59.5, 30.5)];

#[tokio::test]
async fn the_published_op_finds_the_road_that_dams_a_stream() {
    let site = Site::new();
    let result = site.directory.path().join("result.geojson");
    let path_without_a_dam = line(&[(10.5, 10.0), (10.5, 50.0)]);
    let roads = json!([
        { "value": 3, "geometry": path_without_a_dam },
        { "value": 4, "geometry": line(&ROAD) },
    ]);
    let streams = json!([{ "value": 6, "geometry": line(&STREAM) }]);
    let run = site.open(blocked(roads, streams)).unwrap();
    run.write(&result).await.unwrap();
    assert_dam(&result, places(&[(30.5, 30.5)])[0]);
}

#[tokio::test]
async fn a_layer_file_reads_roads_and_streams_from_their_own_files() {
    let site = Site::new();
    let directory = site.directory.path();
    for (name, property, number, corners) in
        [("roads", "code", 4, ROAD), ("streams", "order", 6, STREAM)]
    {
        let feature = json!({
            "type": "Feature", "properties": { property: number }, "geometry": line(&corners),
        });
        let layer = json!({ "type": "FeatureCollection", "features": [feature] });
        std::fs::write(directory.join(format!("{name}.geojson")), layer.to_string()).unwrap();
    }
    let folder = directory.display().to_string().replace('\\', "/");
    let (south, east) = (NORTH - SIDE as f64 * CELL, WEST + SIDE as f64 * CELL);
    let text = format!(
        r#"
[[layer]]
name = "blocked"
source = {{ kind = "cog", path = "{folder}/dem.tif" }}
work_area = {{ crs = "EPSG:32632", region = [{WEST:?}, {south:?}, {east:?}, {NORTH:?}], resolution = 10.0 }}

[[layer.op]]
kind = "blocked_crossings"
roads = "{folder}/roads.geojson"
road_property = "code"
streams = "{folder}/streams.geojson"
stream_property = "order"
"#
    );
    std::fs::write(directory.join("layers.toml"), text).unwrap();
    let result = directory.join("result.geojson");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .arg("run")
        .arg(directory.join("layers.toml"))
        .arg("blocked")
        .arg("--bbox")
        .arg(format!("{WEST},{south},{east},{NORTH}"))
        .args(["--crs", "EPSG:32632", "--resolution", "10", "-o"])
        .arg(&result)
        .output()
        .unwrap();
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    // in the crs of the run
    assert_dam(&result, [WEST + 305.0, NORTH - 305.0]);
}

#[test]
fn every_crossing_of_a_road_counts_in_the_time() {
    let site = Site::new();
    let time = |streams: usize| {
        let row = |stream: usize| 1.0 + 0.02 * stream as f64;
        // the same length of streams, once over the road and once beside it
        let lines = |from: f64| -> Vec<Value> {
            let stream = |of: usize| line(&[(from, row(of)), (from + 4.0, row(of))]);
            let geometries = (0..streams).map(stream);
            geometries
                .map(|of| json!({ "value": 1, "geometry": of }))
                .collect()
        };
        let time = |from: f64| {
            let road = line(&[(30.5, 0.5), (30.5, 59.5)]);
            let mut op = blocked(
                json!([{ "value": 1, "geometry": road }]),
                json!(lines(from)),
            );
            op["road_width_metres"] = json!(500);
            site.open(op).unwrap().estimated_time().as_secs_f64()
        };
        time(28.0) - time(40.0)
    };
    // 57 x 57 cells for each crossing, at 0.06 microseconds
    let expected = 2000.0 * 57.0 * 57.0 * 0.06e-6;
    let found = time(2000);
    assert!((found / expected - 1.0).abs() < 0.05, "{found} {expected}");
}
