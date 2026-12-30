use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    FirstBandDrawnAs, RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpRun,
    RasterOpSummary, published_ops,
};
use serde_json::{Value, json};
use terrano_core::{CogParams, CogReader, GeoKeyDirectory, Raster, SampleFormat, write_cog};

const SIDE: usize = 300;
const CELL: f64 = 10.0;
const PLENTY: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};

// ridges and valleys run north to south, 100 cells from crest to crest and 300 m high
fn ridges(column: usize) -> f64 {
    1000.0 + 6.0 * (column % 100).abs_diff(50) as f64
}

fn dem(path: &Path) -> Arc<dyn Source> {
    dem_of(path, SIDE, CELL)
}

fn dem_of(path: &Path, side: usize, cell: f64) -> Arc<dyn Source> {
    let heights = (0..side * side).map(|index| ridges(index % side)).collect();
    let raster = Raster::from_vec(side, side, heights, cell, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: 400_000.0,
        origin_y: 5_200_000.0,
        pixel_width: cell,
        pixel_height: cell,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    write_cog(&raster, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
    Arc::new(CogSrc::open_file(path, ValueKind::Continuous, None).unwrap())
}

fn opened(
    source: &Arc<dyn Source>,
    op: Value,
    limits: RasterOpLimits,
) -> Result<RasterOpRun, RasterOpRefusal> {
    let request = RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    };
    RasterOpRun::open(Arc::clone(source), &request, limits)
}

fn bands_of(path: &Path) -> Vec<Raster> {
    let file = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let bands = file.read_window_bands(0, 0, 0, SIDE, SIDE).unwrap();
    bands.bands().to_vec()
}

async fn written(
    source: &Arc<dyn Source>,
    op: Value,
    path: &Path,
) -> (RasterOpSummary, Vec<Raster>) {
    let run = opened(source, op, PLENTY).unwrap_or_else(|refusal| panic!("{refusal}"));
    let summary = run.write(path).await.unwrap();
    (summary, bands_of(path))
}

#[tokio::test]
async fn ridges_have_their_place_and_their_size() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(&directory.path().join("dem.tif"));
    let output = directory.path().join("result.tif");
    let (row, crest, valley) = (150, 100, 150);

    let places = json!({ "kind": "slope_position", "distance_metres": 500 });
    let (summary, bands) = written(&source, places, &output).await;
    assert_eq!(bands[0].get(row, crest), Some(1.0));
    assert_eq!(bands[0].get(row, valley), Some(6.0));
    let RasterOpSummary::Classes { areas, .. } = summary else {
        panic!("{summary:?}");
    };
    let names: Vec<String> = areas.into_iter().filter_map(|area| area.name).collect();
    assert_eq!(
        names,
        [
            "ridge",
            "upper slope",
            "middle slope",
            "lower slope",
            "valley"
        ]
    );

    let sizes = json!({
        "kind": "largest_deviation",
        "smallest_distance_metres": 100,
        "largest_distance_metres": 1400,
    });
    let (summary, bands) = written(&source, sizes, &output).await;
    let RasterOpSummary::Values { shown, .. } = summary else {
        panic!("{summary:?}");
    };
    let shown = shown.unwrap();
    assert_eq!(shown.band_names.len(), bands.len());
    assert_eq!(shown.first_band_drawn_as, FirstBandDrawnAs::FallAndRise);
    let of = |band: usize, column: usize| bands[band].get(row, column).unwrap();
    assert!(of(0, crest) > 1.7 && of(0, valley) < -1.7);
    // the next valley or ridge is 500 m away, and the next place as high or low 1000 m
    for column in [crest, valley] {
        assert!(
            (500.0..1000.0).contains(&of(1, column)),
            "{}",
            of(1, column)
        );
    }

    let percent = json!({ "kind": "height_percentile", "distance_metres": 250 });
    let (_, bands) = written(&source, percent, &output).await;
    assert!(bands[0].get(row, crest).unwrap() > 97.0);
    assert_eq!(bands[0].get(row, valley), Some(0.0));
}

#[tokio::test]
async fn far_windows_take_memory_and_time_and_reversed_distances_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(&directory.path().join("dem.tif"));
    let percentile =
        |distance: f64| json!({ "kind": "height_percentile", "distance_metres": distance });
    let near = opened(&source, percentile(50.0), PLENTY).ok().unwrap();
    let far = opened(&source, percentile(2000.0), PLENTY).ok().unwrap();
    // the cells read around each chunk alone make it twice the time
    assert!(far.estimated_time() > 5 * near.estimated_time());
    let little_memory = RasterOpLimits {
        memory_bytes: 1 << 20,
        ..PLENTY
    };
    let refused = opened(&source, percentile(2000.0), little_memory).err();
    assert!(matches!(refused, Some(RasterOpRefusal::TooLarge { .. })));
    let reversed = json!({
        "kind": "largest_deviation",
        "smallest_distance_metres": 900,
        "largest_distance_metres": 100,
    });
    let refused = opened(&source, reversed, PLENTY).err().unwrap().to_string();
    assert!(refused.contains("900 to 100 m"), "{refused}");
}

#[tokio::test]
async fn a_layer_file_gives_the_values_of_the_request() {
    let directory = tempfile::tempdir().unwrap();
    let dem_path = directory.path().join("dem.tif");
    let source = dem(&dem_path);
    let request = json!({
        "kind": "largest_deviation",
        "smallest_distance_metres": 50,
        "largest_distance_metres": 700,
    });
    let (_, of_request) = written(&source, request, &directory.path().join("request.tif")).await;
    let text = format!(
        "[[layer]]\nname = \"sizes\"\nsource = {{ kind = \"cog\", path = {dem_path:?} }}\n\
         gray = {{ min = -3.0, max = 3.0 }}\n\
         [[layer.op]]\nkind = \"largest_deviation\"\n\
         smallest_distance_metres = 50.0\nlargest_distance_metres = 700.0\n"
    );
    let layers = directory.path().join("layers.toml");
    std::fs::write(&layers, text).unwrap();
    let output = directory.path().join("layer.tif");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "sizes"])
        .args(["-o", output.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let of_layer = bands_of(&output);
    assert_eq!(of_layer.len(), 2);
    for (of_layer, of_request) in of_layer.iter().zip(&of_request) {
        assert_eq!(of_layer.data(), of_request.data());
    }
}

#[tokio::test]
async fn curvature_over_a_distance_finds_the_crest_and_the_valley() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(&directory.path().join("dem.tif"));
    let output = directory.path().join("result.tif");
    let curvature = json!({ "kind": "profile_curvature", "distance_metres": 100 });
    let (_, bands) = written(&source, curvature, &output).await;
    // beside the crest the ground bends down, beside the valley up, and between them it is straight
    let of = |bands: &[Raster], column: usize| bands[0].get(150, column).unwrap();
    assert!(of(&bands, 102) > 1e-4 && of(&bands, 152) < -1e-4);
    assert!(of(&bands, 125).abs() < 1e-6);
    let near = json!({ "kind": "profile_curvature" });
    let (_, near_bands) = written(&source, near, &output).await;
    assert!(of(&near_bands, 105).abs() < 1e-6 && of(&bands, 105) > 1e-4);

    let memory = |op: Value| opened(&source, op, PLENTY).ok().unwrap().memory_bytes();
    let wide = json!({ "kind": "profile_curvature", "distance_metres": 1500 });
    assert!(memory(wide) > memory(json!({ "kind": "profile_curvature" })));
}

#[test]
fn a_search_over_1000_cells_is_refused_before_the_run_with_the_limit_of_the_finest_cells() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem_of(&directory.path().join("dem.tif"), 1100, 5.0);
    let with = |kind: &str, setting: &str, metres: f64| {
        let mut op = json!({ "kind": kind, "smallest_distance_metres": 100 });
        if kind != "largest_deviation" {
            op.as_object_mut()
                .unwrap()
                .remove("smallest_distance_metres");
        }
        op[setting] = json!(metres);
        opened(&source, op, PLENTY)
    };
    for (kind, setting) in [
        ("slope_position", "distance_metres"),
        ("largest_deviation", "largest_distance_metres"),
        ("height_percentile", "distance_metres"),
        ("profile_curvature", "distance_metres"),
        ("tangential_curvature", "distance_metres"),
        ("geomorphon", "search_metres"),
    ] {
        let refused = with(kind, setting, 5200.0).err().unwrap().to_string();
        assert!(refused.contains("fits is 5000 m"), "{kind}: {refused}");
        assert!(with(kind, setting, 4900.0).is_ok(), "{kind}");
    }
}

#[test]
fn ground_is_flat_up_to_5_degrees_when_no_steepness_is_given() {
    let listed = published_ops();
    let entry = listed.iter().find(|op| op["kind"] == "slope_position");
    let flatness = &entry.unwrap()["properties"]["flatness_degrees"];
    assert_eq!(flatness["default"], 5.0);
}

#[tokio::test]
async fn valley_flatness_is_highest_in_the_valley_and_takes_time_for_each_cell() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(&directory.path().join("dem.tif"));
    let floors = json!({ "kind": "valley_flatness" });
    let (_, bands) = written(
        &source,
        floors.clone(),
        &directory.path().join("floors.tif"),
    )
    .await;
    assert!(bands[0].get(150, 150) > bands[0].get(150, 100));
    let large = dem_of(&directory.path().join("large.tif"), 1500, 10.0);
    let run = opened(&large, floors, PLENTY).ok().unwrap();
    // one processor took 0.8 microseconds a cell
    assert!(run.estimated_time() > Duration::from_micros(1500 * 1500));
}
