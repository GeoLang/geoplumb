use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::config::Config;
use geoplumb_server::raster_op::{RasterOpLimits, RasterOpRequest, RasterOpRun, RasterOpSummary};
use geoplumb_server::{Layer, router};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, GeoKeyDirectory, Raster, SampleFormat, write_cog_bands,
};
use tower::ServiceExt;

const WEST: f64 = 380_000.0;
const NORTH: f64 = 5_170_000.0;
const CELL: f64 = 10.0;
const COLUMNS: usize = 100;
// more rows than one strip of a feature run has
const ROWS: usize = 600;

// level ground at 100 m with a pit of 600 cells 2 m deep across row 512, one that is open to the east at 99 m and
// one of 5 cubic metres
fn height(column: usize, row: usize) -> f64 {
    match (column, row) {
        (20..40, 500..530) => 98.0,
        (94..99, 100..105) => 97.0,
        (99, 102) => 99.0,
        (60, 300) => 99.95,
        _ => 100.0,
    }
}

fn write_dem(path: &Path, height: impl Fn(usize, usize) -> f64) {
    let heights = (0..COLUMNS * ROWS).map(|index| height(index % COLUMNS, index / COLUMNS));
    write_raster(
        path,
        Raster::from_vec(COLUMNS, ROWS, heights.collect(), CELL, f64::NAN).unwrap(),
    );
}

fn write_raster(path: &Path, dem: Raster) {
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: WEST,
        origin_y: NORTH,
        pixel_width: CELL,
        pixel_height: CELL,
        overview_levels: 0,
        format: SampleFormat::F64,
        nodata: None,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![dem]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn opened(dem: &Path, op: Value, cell_size_metres: Option<f64>) -> RasterOpRun {
    let source: Arc<dyn Source> =
        Arc::new(CogSrc::open_file(dem, ValueKind::Continuous, None).unwrap());
    let request = RasterOpRequest {
        op,
        region: None,
        cell_size_metres,
        metres_per_height_unit: None,
    };
    let limits = RasterOpLimits {
        memory_bytes: 4 << 30,
        time: Duration::from_secs(600),
    };
    RasterOpRun::open(source, &request, limits).unwrap_or_else(|refusal| panic!("{refusal}"))
}

async fn run(dem: &Path, op: Value, output: &Path) -> RasterOpSummary {
    opened(dem, op, None).write(output).await.unwrap()
}

fn reported(summary: RasterOpSummary) -> (HashMap<String, f64>, Vec<&'static str>) {
    let RasterOpSummary::Report { values, notes, .. } = summary else {
        panic!("{summary:?}");
    };
    let values = values.into_iter().map(|row| (row.name, row.value));
    (values.collect(), notes)
}

fn features_of(path: &Path) -> Vec<Value> {
    let written: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    written["features"].as_array().unwrap().clone()
}

fn assert_close(value: &Value, expected: f64) {
    let value = value.as_f64().unwrap();
    assert!((value / expected - 1.0).abs() < 1e-9, "{value} {expected}");
}

#[tokio::test]
async fn hollows_have_the_numbers_of_two_box_pits_and_leave_out_a_small_one() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    write_dem(&dem, height);
    let output = directory.path().join("hollows.geojson");
    let summary = run(&dem, json!({ "kind": "water_hollows" }), &output).await;
    let (values, notes) = reported(summary);
    for (name, expected) in [
        ("Hollows", 2.0),
        ("Area under water", 60_000.0 + 2_500.0),
        ("Volume of water", 120_000.0 + 5_000.0),
        ("Greatest depth", 2.0),
        ("Largest hollow, volume", 120_000.0),
        ("Largest hollow, water level", 100.0),
    ] {
        assert!((values[name] / expected - 1.0).abs() < 1e-9, "{values:?}");
    }
    assert!(notes[0].contains("over the edge of the area"), "{notes:?}");
    assert!(!values.contains_key("Gaps in the heights"), "{values:?}");
    assert!(notes.iter().all(|note| !note.contains("gap")), "{notes:?}");

    let features = features_of(&output);
    let [closed, open, _, spill_of_open] = features.as_slice() else {
        panic!("{features:?}");
    };
    // one ring, also where two strips of the run meet
    let polygons = closed["geometry"]["coordinates"].as_array().unwrap();
    assert_eq!(closed["geometry"]["type"], "Polygon", "{closed}");
    assert_eq!(polygons.len(), 1);
    let closed = &closed["properties"];
    assert_close(&closed["square_metres"], 60_000.0);
    assert_close(&closed["cubic_metres"], 120_000.0);
    assert_close(&closed["mean_depth"], 2.0);
    assert_eq!(closed["spills_at_edge"], false);
    let open = &open["properties"];
    assert_close(&open["water_level"], 99.0);
    assert_close(&open["cubic_metres"], 5_000.0);
    assert_eq!(open["spills_at_edge"], true);

    let to_lonlat = projicio_core::Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let notch = projicio_core::Coord3d::new(WEST + 995.0, NORTH - 1025.0, 0.0);
    let notch = to_lonlat.convert(notch).unwrap();
    let place = &spill_of_open["geometry"]["coordinates"];
    assert!(
        (place[0].as_f64().unwrap() - notch.x).abs() < 1e-6,
        "{place}"
    );
    assert!(
        (place[1].as_f64().unwrap() - notch.y).abs() < 1e-6,
        "{place}"
    );
}

#[tokio::test]
async fn a_report_without_hollows_names_the_gap_in_the_floor_of_a_pit() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    write_dem(&dem, |column, row| match (column, row) {
        (24, 505) => f64::NAN,
        (20..30, 500..510) => 95.0,
        _ => 100.0,
    });
    let output = directory.path().join("hollows.geojson");
    let (values, notes) = reported(run(&dem, json!({ "kind": "water_hollows" }), &output).await);
    assert_eq!(values["Hollows"], 0.0);
    assert!(values["Volume of water"].is_sign_positive());
    assert_eq!(values["Gaps in the heights"], 1.0);
    assert_eq!(values["Gaps inside a hollow"], 1.0);
    let when_closed = values["Largest hollow with a gap inside, volume if the gap had ground"];
    assert!((when_closed / 50_000.0 - 1.0).abs() < 1e-9, "{when_closed}");
    assert!(notes[0].contains("No hollow is as large"), "{notes:?}");
    assert!(notes[1].contains("water leaves into them"), "{notes:?}");
    let features = features_of(&output);
    assert_eq!(features.len(), 1);
    assert_eq!(features[0]["geometry"]["type"], "Point");
}

#[tokio::test]
async fn a_gap_in_a_hollow_has_a_note_beside_other_hollows_and_one_on_a_slope_has_another() {
    const HOLLOWS_ARE_MISSING: &str = "so a hollow with a gap inside is missing here or too small";
    const HOLLOWS_CAN_BE_MISSING: &str = "can be missing";
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    let output = directory.path().join("hollows.geojson");
    let run_with_gap = async |gap: (usize, usize)| {
        write_dem(&dem, |column, row| match (column, row) {
            cell if cell == gap => f64::NAN,
            (20..40, 500..530) => 98.0,
            (50..60, 500..510) => 95.0,
            (_, 0..100) => 200.0 - row as f64,
            _ => 100.0,
        });
        reported(run(&dem, json!({ "kind": "water_hollows" }), &output).await)
    };

    let (values, notes) = run_with_gap((55, 505)).await;
    assert_eq!(values["Hollows"], 1.0);
    assert_eq!(values["Gaps inside a hollow"], 1.0);
    assert!(notes.iter().any(|note| note.contains(HOLLOWS_ARE_MISSING)));

    let (values, notes) = run_with_gap((55, 50)).await;
    assert_eq!(values["Hollows"], 2.0);
    assert_eq!(values["Gaps in the heights"], 1.0);
    assert!(!values.contains_key("Gaps inside a hollow"));
    assert!(!notes.iter().any(|note| note.contains(HOLLOWS_ARE_MISSING)));
    let note = notes
        .iter()
        .find(|note| note.contains(HOLLOWS_CAN_BE_MISSING));
    assert!(note.unwrap().contains("Run Fill gaps"), "{notes:?}");
}

#[test]
fn the_memory_of_the_flood_is_in_the_estimate_of_both_ops() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    write_dem(&dem, height);
    let bytes_of_further_cells = |kind: &str| {
        let [fine, coarse] = [CELL, 2.0 * CELL]
            .map(|cell_size| opened(&dem, json!({ "kind": kind }), Some(cell_size)).memory_bytes());
        fine - coarse
    };
    let further_cells = (COLUMNS * ROWS * 3 / 4) as u64;
    assert!(bytes_of_further_cells("hollow_depth") > 60 * further_cells);
    const BYTES_PER_OUTLINE_POINT: u64 = 1600;
    assert!(
        bytes_of_further_cells("water_hollows") > (BYTES_PER_OUTLINE_POINT + 60) * further_cells
    );
}

#[tokio::test]
async fn a_tile_with_too_many_hollows_answers_400() {
    const SIDE: usize = 600;
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    let pits = |index: usize| match (index % SIDE % 2, index / SIDE % 2) {
        (1, 1) => 95.0,
        _ => 100.0,
    };
    let heights = (0..SIDE * SIDE).map(pits).collect();
    write_raster(
        &dem,
        Raster::from_vec(SIDE, SIDE, heights, CELL, f64::NAN).unwrap(),
    );
    let (east, south) = (WEST + SIDE as f64 * CELL, NORTH - SIDE as f64 * CELL);
    let layer = format!(
        "[[layer]]\nname = \"pits\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = [{WEST:?}, {south:?}, {east:?}, {NORTH:?}], resolution = {CELL:?} }}\n\
         [[layer.op]]\nkind = \"water_hollows\"\n",
        dem.display().to_string()
    );
    let layers = Layer::build_all(Config::parse(&layer).unwrap(), 256 << 20, None, None).unwrap();
    let to_mercator = projicio_core::Transform::new("EPSG:32632", "EPSG:3857").unwrap();
    let middle = projicio_core::Coord3d::new((WEST + east) / 2.0, (NORTH + south) / 2.0, 0.0);
    let middle = to_mercator.convert(middle).unwrap();
    const ZOOM: u32 = 15;
    let half_world = std::f64::consts::PI * 6_378_137.0;
    let tile_side = 2.0 * half_world / f64::from(1 << ZOOM);
    let column = ((middle.x + half_world) / tile_side) as u32;
    let row = ((half_world - middle.y) / tile_side) as u32;
    let uri = format!("/tiles/pits/{ZOOM}/{column}/{row}.mvt");
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = router(layers, None).oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let message = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(
        message.contains("points, and 300000 is the most"),
        "{message}"
    );
}

#[tokio::test]
async fn a_report_of_many_small_hollows_has_the_volume_that_keeps_nearly_all_water() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    // 240 pits of 20 cubic metres beside one of 120000 and one of 20000
    write_dem(&dem, |column, row| match (column, row) {
        (20..40, 500..530) | (50..60, 500..510) => 98.0,
        (10..90, 100..124) if column % 4 == 2 && row % 2 == 0 => 99.8,
        _ => 100.0,
    });
    let output = directory.path().join("hollows.geojson");
    let (values, notes) = reported(run(&dem, json!({ "kind": "water_hollows" }), &output).await);
    assert_eq!(values["Hollows"], 242.0);
    // the hollow over 100000 has 83 % of the water
    assert_eq!(values["Hollows of 10000 m³ or more"], 2.0);
    let share = values["Their share of the water"];
    assert!(
        (share - 100.0 * 140_000.0 / 144_800.0).abs() < 1e-6,
        "{share}"
    );
    assert!(notes[0].contains("Raise the smallest hollow"), "{notes:?}");

    write_dem(&dem, |column, row| match (column, row) {
        (10..90, 100..124) if column % 4 == 2 && row % 2 == 0 => 98.0,
        _ => 100.0,
    });
    let (values, _) = reported(run(&dem, json!({ "kind": "water_hollows" }), &output).await);
    assert_eq!(values["Hollows"], 240.0);
    assert!(
        !values.contains_key("Their share of the water"),
        "{values:?}"
    );
}

#[tokio::test]
async fn a_layer_file_gives_the_hollows_and_depths_of_the_ops() {
    let directory = tempfile::tempdir().unwrap();
    let path = |name: &str| directory.path().join(name);
    let dem = path("dem.tif");
    write_dem(&dem, height);
    let (east, south) = (WEST + COLUMNS as f64 * CELL, NORTH - ROWS as f64 * CELL);
    let layer = |kind: &str| {
        format!(
            "[[layer]]\nname = \"{kind}\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
             gray = {{ min = 0.0, max = 2.0 }}\n\
             work_area = {{ crs = \"EPSG:32632\", region = [{WEST:?}, {south:?}, {east:?}, {NORTH:?}], resolution = {CELL:?} }}\n\
             [[layer.op]]\nkind = \"{kind}\"\nsmallest_cubic_metres = 5500.0\n\n",
            dem.display().to_string()
        )
    };
    std::fs::write(
        path("layers.toml"),
        layer("water_hollows") + &layer("hollow_depth"),
    )
    .unwrap();
    for (kind, output) in [
        ("water_hollows", "hollows.geojson"),
        ("hollow_depth", "depth.tif"),
    ] {
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
            .args(["run", path("layers.toml").to_str().unwrap(), kind])
            .args(["--bbox", &format!("{WEST},{south},{east},{NORTH}")])
            .args(["--crs", "EPSG:32632", "--resolution", "10"])
            .args(["-o", path(output).to_str().unwrap()])
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");
    }
    let features = features_of(&path("hollows.geojson"));
    assert_eq!(features.len(), 2);
    assert_close(&features[0]["properties"]["cubic_metres"], 120_000.0);

    let of_op = path("op.tif");
    let op = json!({ "kind": "hollow_depth", "smallest_cubic_metres": 5500 });
    run(&dem, op, &of_op).await;
    for file in [path("depth.tif"), of_op] {
        let reader = CogReader::open(std::fs::File::open(file).unwrap()).unwrap();
        let depths = reader.read_window_bands(0, 0, 0, COLUMNS, ROWS).unwrap();
        for (index, depth) in depths.bands()[0].data().iter().enumerate() {
            let is_wet = height(index % COLUMNS, index / COLUMNS) == 98.0;
            let expected = if is_wet { 2.0 } else { f64::NAN };
            assert!(
                *depth == expected || (depth.is_nan() && !is_wet),
                "cell {index}: {depth}"
            );
        }
    }
}
