use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{RasterOpLimits, RasterOpRequest, RasterOpRun};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, Raster, SampleFormat,
    write_cog_bands,
};

const SIDE: usize = 41;
const CELL: f64 = 30.0;
const PLENTY: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};

// falls to the south
fn write_slope(path: &Path, steepness: f64) {
    write_heights(path, |row, _| 2000.0 - steepness * CELL * row as f64);
}

fn write_heights(path: &Path, height: impl Fn(usize, usize) -> f64) {
    let heights = (0..SIDE * SIDE)
        .map(|index| height(index / SIDE, index % SIDE))
        .collect();
    let raster = Raster::from_vec(SIDE, SIDE, heights, CELL, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: 400_000.0,
        origin_y: 5_200_000.0,
        pixel_width: CELL,
        pixel_height: CELL,
        compression: Compression::Deflate,
        format: SampleFormat::F64,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn bands_of(path: &Path) -> Vec<Raster> {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let (width, height) = (reader.levels()[0].width, reader.levels()[0].height);
    let window = reader.read_window_bands(0, 0, 0, width, height).unwrap();
    window.bands().to_vec()
}

fn first_band(path: &Path) -> Raster {
    bands_of(path).remove(0)
}

// 180 m of slope above the lower side of the cell
fn in_row_5(raster: &Raster) -> f64 {
    raster.get(5, SIDE / 2).unwrap()
}

fn opened(directory: &Path, op: Value, cell_size_metres: Option<f64>) -> RasterOpRun {
    let source: Arc<dyn Source> = Arc::new(
        CogSrc::open_file(&directory.join("dem.tif"), ValueKind::Continuous, None).unwrap(),
    );
    let request = RasterOpRequest {
        op,
        region: None,
        cell_size_metres,
        metres_per_height_unit: None,
    };
    RasterOpRun::open(source, &request, PLENTY)
        .unwrap_or_else(|refusal| panic!("{}: {refusal}", request.op))
}

async fn of_raster_op(directory: &Path, op: Value) -> Raster {
    summarised(directory, op).await;
    first_band(&directory.join("op.tif"))
}

async fn summarised(directory: &Path, op: Value) -> Value {
    let run = opened(directory, op, None);
    serde_json::to_value(run.write(&directory.join("op.tif")).await.unwrap()).unwrap()
}

fn of_layer(directory: &Path, op: &str) -> Raster {
    exported_layer(directory, op, &[]).remove(0)
}

fn exported_layer(directory: &Path, op: &str, grid: &[&str]) -> Vec<Raster> {
    let side = SIDE as f64 * CELL;
    let edges = [400_000.0, 5_200_000.0 - side, 400_000.0 + side, 5_200_000.0];
    let text = format!(
        "[[layer]]\nname = \"slope\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
         gray = {{ min = 0.0, max = 20.0 }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = {CELL:?} }}\n\
         [[layer.op]]\n{op}\n",
        directory.join("dem.tif")
    );
    let layers = directory.join("layers.toml");
    std::fs::write(&layers, text).unwrap();
    let output = directory.join("layer.tif");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "slope"])
        .args(["-o", output.to_str().unwrap()])
        .args(grid)
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    bands_of(&output)
}

#[tokio::test]
async fn a_request_and_a_layer_give_the_wetness_of_a_slope() {
    let directory = tempfile::tempdir().unwrap();
    write_slope(&directory.path().join("dem.tif"), 0.1);
    let op = of_raster_op(directory.path(), json!({ "kind": "wetness_index" })).await;
    let layer = of_layer(directory.path(), "kind = \"wetness_index\"");
    for raster in [op, layer] {
        // ln(180 / 0.09235), 9.235 percent is the mean slope to the three lower neighbours
        let index = in_row_5(&raster);
        assert!((index - 7.5751).abs() < 1e-3, "{index}");
    }
}

#[tokio::test]
async fn a_request_and_a_layer_give_the_rain_that_a_slope_slides_at() {
    let directory = tempfile::tempdir().unwrap();
    write_slope(&directory.path().join("dem.tif"), 0.5);
    let defaults = json!({ "kind": "landslide_rain" });
    let every_setting = json!({
        "kind": "landslide_rain",
        "soil_depth_metres": 2.0,
        "soil_kilograms_per_cubic_metre": 1800.0,
        "friction_angle_degrees": 35.0,
        "cohesion_kilopascals": 3.0,
        "conductivity_metres_per_day": 10.0,
    });
    for (op, setting, expected) in [
        // 0.8 of the soil wet, 26 square metres a day through it when it is soaked: 0.8 * 26 / 180
        (defaults, "", 115.556),
        // tan 35 is 0.70021: 1.8 * (1 - 0.5 / 0.70021) + 3000 / (9810 * 2 * 0.8 * 0.70021) = 0.78763 of the soil wet
        // and 8 square metres a day through it when it is soaked
        (
            every_setting,
            "soil_depth_metres = 2.0\nsoil_kilograms_per_cubic_metre = 1800.0\nfriction_angle_degrees = 35.0\n\
             cohesion_kilopascals = 3.0\nconductivity_metres_per_day = 10.0",
            35.0058,
        ),
    ] {
        let layer = of_layer(
            directory.path(),
            &format!("kind = \"landslide_rain\"\n{setting}"),
        );
        for raster in [of_raster_op(directory.path(), op).await, layer] {
            let rain = in_row_5(&raster);
            assert!((rain - expected).abs() < 0.01, "{rain} is not {expected}");
        }
    }
}

#[tokio::test]
async fn a_stable_slope_and_a_gap_differ_in_the_result_and_in_its_summary() {
    let directory = tempfile::tempdir().unwrap();
    // level in the rows down to 19 with a gap of 9 cells, then 50 percent steep
    write_heights(&directory.path().join("dem.tif"), |row, column| {
        let is_gap = (5..8).contains(&row) && (5..8).contains(&column);
        match is_gap {
            true => f64::NAN,
            false => 2000.0 - 0.5 * CELL * row.saturating_sub(19) as f64,
        }
    });
    let summary = summarised(directory.path(), json!({ "kind": "landslide_rain" })).await;
    let bands = bands_of(&directory.path().join("op.tif"));
    assert_eq!(bands.len(), 2);
    let at = |band: usize, row, column| bands[band].get(row, column).unwrap();
    assert!(at(0, 6, 6).is_nan() && at(1, 6, 6).is_nan());
    assert!(at(0, 6, 20).is_nan() && at(1, 6, 20) == 3.0);
    assert!(at(0, 30, 20) > 0.0 && at(1, 30, 20) == 2.0);

    // the viewer draws the first band and writes these names beside the values of a cell
    assert_eq!(summary["first_band_drawn_as"], "values");
    assert_eq!(summary["band_names"].as_array().unwrap().len(), 2);
    let square_metres = |name: &str| -> f64 {
        let rows = summary["values"].as_array().unwrap();
        let row = rows.iter().find(|row| row["name"] == name);
        row.unwrap_or_else(|| panic!("no {name} in {summary}"))["value"]
            .as_f64()
            .unwrap()
    };
    let counted = |state: f64| {
        let cells = bands[1].data().iter().filter(|cell| **cell == state);
        cells.count() as f64 * CELL * CELL
    };
    for (name, expected) in [
        ("Ground that can slide", counted(2.0)),
        ("1, slides even when dry", 0.0),
        ("2, slides in rain", counted(2.0)),
        ("3, never slides", counted(3.0)),
        // 160 cells of the border, and the gap with the cells around it
        (
            "Not known, no heights around the cell",
            (160.0 + 25.0) * CELL * CELL,
        ),
    ] {
        let found = square_metres(name);
        assert!(
            (found - expected).abs() < 1e-3,
            "{name}: {found} is not {expected}"
        );
    }

    let in_web_mercator = [
        "--bbox",
        "855700,5931500,857300,5933200",
        "--crs",
        "EPSG:3857",
        "--resolution",
        "25",
    ];
    let layer = exported_layer(
        directory.path(),
        "kind = \"landslide_rain\"",
        &in_web_mercator,
    );
    let mut codes: Vec<f64> = layer[1].data().to_vec();
    codes.retain(|code| !code.is_nan());
    codes.sort_by(f64::total_cmp);
    codes.dedup();
    assert_eq!(codes, [2.0, 3.0]);
}

#[test]
fn the_memory_estimate_grows_as_the_measured_memory_does() {
    let directory = tempfile::tempdir().unwrap();
    write_slope(&directory.path().join("dem.tif"), 0.5);
    let memory = |kind: &str, cell_size| {
        opened(directory.path(), json!({ "kind": kind }), Some(cell_size)).memory_bytes() as f64
    };
    let cells = |cell_size: f64| (SIDE as f64 * CELL / cell_size).powi(2);
    // the peak memory of runs on 1 to 4 million cells of the alps rose by this much for each cell more
    for (kind, measured) in [("wetness_index", 50.0), ("landslide_rain", 73.0)] {
        let more = memory(kind, 1.0) - memory(kind, 2.0);
        let per_cell = more / (cells(1.0) - cells(2.0));
        assert!(
            (measured..4.0 * measured).contains(&per_cell),
            "{kind}: {per_cell}"
        );
    }
}
