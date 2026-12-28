use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpRun, published_ops,
};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, Raster, SampleFormat,
    write_cog_bands,
};

const SIDE: usize = 300;
const PLENTY: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};

struct Placement {
    epsg: u16,
    origin: (f64, f64),
    cell_size: f64,
}

const UTM_32: Placement = Placement {
    epsg: 32632,
    origin: (400_000.0, 5_200_000.0),
    cell_size: 10.0,
};
const LONGITUDE_LATITUDE: Placement = Placement {
    epsg: 4326,
    origin: (7.0, 47.0),
    cell_size: 0.001,
};
const WEB_MERCATOR: Placement = Placement {
    epsg: 3857,
    origin: (780_000.0, 5_900_000.0),
    cell_size: 30.0,
};

const FEET_IN_NEW_YORK: Placement = Placement {
    epsg: 2263,
    origin: (980_000.0, 200_000.0),
    cell_size: 20.0,
};

struct Layout {
    bands: usize,
    tile_side: u32,
}

const ONE_BAND: Layout = Layout {
    bands: 1,
    tile_side: 256,
};

fn write_dem(path: &Path, placement: &Placement, layout: &Layout) {
    let heights = (0..SIDE * SIDE)
        .map(|index| {
            let (column, row) = ((index % SIDE) as f64, (index / SIDE) as f64);
            500.0 + 200.0 * (column / 20.0).sin() * (row / 30.0).cos()
        })
        .collect();
    let raster = Raster::from_vec(SIDE, SIDE, heights, placement.cell_size, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: layout.tile_side,
        tile_height: layout.tile_side,
        overview_levels: 1,
        geo_keys: match placement.epsg {
            4326 => GeoKeyDirectory::geographic(4326),
            code => GeoKeyDirectory::projected(code),
        },
        origin_x: placement.origin.0,
        origin_y: placement.origin.1,
        pixel_width: placement.cell_size,
        pixel_height: placement.cell_size,
        compression: Compression::Deflate,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster; layout.bands]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn opened(path: &Path) -> Arc<dyn Source> {
    Arc::new(CogSrc::open_file(path, ValueKind::Continuous, None).unwrap())
}

fn laid_out_dem(directory: &Path, placement: &Placement, layout: &Layout) -> Arc<dyn Source> {
    let path = directory.join("dem.tif");
    write_dem(&path, placement, layout);
    opened(&path)
}

fn dem(directory: &Path, placement: &Placement) -> Arc<dyn Source> {
    laid_out_dem(directory, placement, &ONE_BAND)
}

fn request(op: Value) -> RasterOpRequest {
    RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    }
}

fn refusal(source: &Arc<dyn Source>, request: &RasterOpRequest) -> String {
    match RasterOpRun::open(Arc::clone(source), request, PLENTY) {
        Ok(_) => panic!("{} was not refused", request.op),
        Err(refusal) => refusal.to_string(),
    }
}

async fn written(source: &Arc<dyn Source>, request: &RasterOpRequest, path: &Path) -> Raster {
    let run = RasterOpRun::open(Arc::clone(source), request, PLENTY)
        .map_err(|refusal| refusal.to_string())
        .unwrap();
    run.write(std::fs::File::create(path).unwrap())
        .await
        .unwrap();
    first_band(path)
}

fn first_band(path: &Path) -> Raster {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let (width, height) = (reader.levels()[0].width, reader.levels()[0].height);
    let window = reader.read_window_bands(0, 0, 0, width, height).unwrap();
    window.bands()[0].clone()
}

fn example_settings(entry: &Value) -> Value {
    let mut settings = json!({ "kind": entry["kind"] });
    for name in entry["required"].as_array().unwrap() {
        settings[name.as_str().unwrap()] = match name.as_str().unwrap() {
            "expr" => json!("b0 * 2"),
            "classes" => json!([{ "min": 0.0, "max": 500.0, "value": 1.0 }]),
            other => panic!("{} needs an example of {other}", entry["kind"]),
        };
    }
    settings
}

#[tokio::test]
async fn every_published_op_writes_a_raster_from_its_defaults() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &UTM_32);
    let published = published_ops();
    assert_eq!(published.len(), 9);
    for entry in &published {
        let output = directory.path().join("result.tif");
        let result = written(&source, &request(example_settings(entry)), &output).await;
        assert_eq!((result.width(), result.height()), (SIDE, SIDE), "{entry}");
        let valid = result.data().iter().filter(|v| v.is_finite()).count();
        assert!(
            valid > SIDE * SIDE / 4,
            "{} has {valid} cells",
            entry["kind"]
        );
    }
}

fn check_setting(op: &str, name: &str, setting: &Value) {
    if setting["enum"].is_array() {
        return;
    }
    match setting["type"].as_str() {
        Some("number" | "integer") => {}
        // the one text a request can have, parsed as a formula
        Some("string") => assert_eq!((op, name), ("bandmath", "expr"), "{setting}"),
        Some("array") => {
            assert!(setting["maxItems"].is_number(), "{op} {name}");
            let fields = setting["items"]["properties"].as_object().unwrap();
            for (field, setting) in fields {
                check_setting(op, field, setting);
            }
        }
        _ => panic!("{op} has a setting {name} of an unknown shape: {setting}"),
    }
}

#[test]
fn published_settings_are_numbers_choices_classes_and_one_formula() {
    for entry in published_ops() {
        let op = entry["kind"].as_str().unwrap();
        assert!(entry["title"].is_string() && entry["description"].is_string());
        for (name, setting) in entry["properties"].as_object().unwrap() {
            assert!(setting["title"].is_string(), "{op} {name}");
            check_setting(op, name, setting);
        }
    }
}

#[test]
fn the_list_has_the_limits_units_and_defaults_of_a_setting() {
    let published = published_ops();
    let focal = published.iter().find(|op| op["kind"] == "focal").unwrap();
    assert_eq!(focal["x-input"], "raster");
    assert_eq!(focal["x-metres"], false);
    let radius = &focal["properties"]["radius"];
    assert_eq!(radius["default"], 1);
    assert_eq!(radius["maximum"], 50);
    assert_eq!(radius["x-unit"], "cells");
    assert_eq!(focal["properties"]["op"]["default"], "mean");
}

#[test]
fn private_ops_and_bad_settings_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &UTM_32);
    let refused = |op: Value| refusal(&source, &request(op));
    for private in [
        json!({ "kind": "clip_raster", "cutline": "secrets" }),
        json!({ "kind": "color_relief", "color_file": "/etc/passwd" }),
        json!({ "kind": "vec_clip", "boundary": "/etc/passwd" }),
        json!({ "kind": "geomorphon", "search_metres": 100.0, "flatness_degrees": 1.0 }),
    ] {
        assert!(refused(private).starts_with("no op is named"));
    }
    for (op, reason) in [
        (
            json!({ "kind": "slope", "path": "/etc/passwd" }),
            "no setting path",
        ),
        (json!({ "kind": "focal", "radius": 51 }), "the most is 50"),
        (json!({ "kind": "focal", "radius": 0 }), "the least is 1"),
        (
            json!({ "kind": "hillshade", "altitude": 91.0 }),
            "the most is 90",
        ),
        (
            json!({ "kind": "bandmath", "expr": "(".repeat(501) }),
            "the most is 500",
        ),
        (
            json!({ "kind": "bandmath", "expr": "(".repeat(500) }),
            "inside each other",
        ),
        (
            json!({ "kind": "bandmath", "expr": "b0 + b7" }),
            "reads b7, and the last band of the raster is b0",
        ),
        (
            json!({ "kind": "reclassify", "classes": [{ "min": 5.0, "max": 3.0, "value": 1.0 }] }),
            "no value is in the class from 5 to 3",
        ),
        (
            json!({ "kind": "reclassify", "classes": [] }),
            "the least is 1",
        ),
        (json!({ "kind": "bandmath" }), "missing field"),
        (json!("slope"), "no kind"),
    ] {
        let message = refused(op.clone());
        assert!(message.contains(reason), "{op}: {message}");
    }
    for (cell_size, reason) in [
        (0.0, "above 0"),
        (1e-300, "the least is 0.001"),
        (1600.0, "2 x 2 cells"),
        (1e300, "1 x 1 cells"),
    ] {
        let too_fine = RasterOpRequest {
            cell_size_metres: Some(cell_size),
            ..request(json!({ "kind": "slope" }))
        };
        assert!(refusal(&source, &too_fine).contains(reason));
    }
}

#[test]
fn a_raster_in_metres_keeps_its_cells_and_one_in_degrees_goes_to_utm() {
    let directory = tempfile::tempdir().unwrap();
    let grid_of = |placement: &Placement, request: &RasterOpRequest| {
        let run = RasterOpRun::open(dem(directory.path(), placement), request, PLENTY)
            .map_err(|refusal| refusal.to_string())
            .unwrap();
        (run.crs().epsg(), *run.grid())
    };
    let slope = request(json!({ "kind": "slope" }));
    let focal = request(json!({ "kind": "focal" }));

    let (epsg, grid) = grid_of(&UTM_32, &slope);
    assert_eq!(epsg, Some(32632));
    assert_eq!((grid.origin_x, grid.origin_y), UTM_32.origin);
    assert_eq!((grid.cols, grid.rows, grid.pixel_size), (SIDE, SIDE, 10.0));

    assert_eq!(grid_of(&FEET_IN_NEW_YORK, &slope).0, Some(32618));
    for placement in [&LONGITUDE_LATITUDE, &WEB_MERCATOR] {
        assert_eq!(grid_of(placement, &slope).0, Some(32632));
        let (epsg, grid) = grid_of(placement, &focal);
        assert_eq!(epsg, Some(u32::from(placement.epsg)));
        assert_eq!(grid.pixel_size, placement.cell_size);
    }
    let coarser = RasterOpRequest {
        cell_size_metres: Some(250.0),
        ..focal
    };
    let (epsg, grid) = grid_of(&LONGITUDE_LATITUDE, &coarser);
    assert_eq!((epsg, grid.pixel_size), (Some(32632), 250.0));
}

#[tokio::test]
async fn a_region_cuts_the_raster_on_its_own_cells() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &LONGITUDE_LATITUDE);
    let whole = request(json!({ "kind": "bandmath", "expr": "b0" }));
    let part = RasterOpRequest {
        region: Some([7.1004, 46.8, 7.15, 46.8496]),
        ..whole.clone()
    };
    let whole = written(&source, &whole, &directory.path().join("whole.tif")).await;
    let part = written(&source, &part, &directory.path().join("part.tif")).await;
    assert_eq!((part.width(), part.height()), (50, 50));
    for row in 0..50 {
        for column in 0..50 {
            assert_eq!(part.get(row, column), whole.get(row + 150, column + 100));
        }
    }

    let elsewhere = RasterOpRequest {
        region: Some([10.0, 50.0, 11.0, 51.0]),
        ..request(json!({ "kind": "slope" }))
    };
    assert!(refusal(&source, &elsewhere).contains("does not touch"));
}

#[tokio::test]
async fn an_elevation_in_feet_gives_the_slope_in_metres() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &UTM_32);
    let slope = request(json!({ "kind": "slope" }));
    let in_feet = RasterOpRequest {
        metres_per_height_unit: Some(0.3048),
        ..slope.clone()
    };
    let metres = written(&source, &slope, &directory.path().join("metres.tif")).await;
    let feet = written(&source, &in_feet, &directory.path().join("feet.tif")).await;
    let tangent = |raster: &Raster| raster.get(150, 150).unwrap().to_radians().tan();
    assert!((tangent(&feet) / tangent(&metres) - 0.3048).abs() < 1e-5);
}

#[test]
fn an_op_over_its_memory_is_refused_with_a_cell_size_that_fits() {
    let directory = tempfile::tempdir().unwrap();
    let continent = Placement {
        cell_size: 10_000.0,
        ..UTM_32
    };
    for placement in [&UTM_32, &LONGITUDE_LATITUDE, &continent] {
        let source = dem(directory.path(), placement);
        let fine = RasterOpRequest {
            cell_size_metres: Some(0.001),
            ..request(json!({ "kind": "slope" }))
        };
        let Err(RasterOpRefusal::TooLarge {
            reason,
            finest_cell_size_metres: Some(finest),
        }) = RasterOpRun::open(Arc::clone(&source), &fine, PLENTY)
        else {
            panic!("the op was not refused with a cell size");
        };
        assert!(reason.contains(&format!("{finest} m")), "{reason}");
        let at = |cell_size: f64| RasterOpRequest {
            cell_size_metres: Some(cell_size),
            ..fine.clone()
        };
        assert!(RasterOpRun::open(Arc::clone(&source), &at(finest), PLENTY).is_ok());
        let finer = at(finest * 0.9);
        assert!(RasterOpRun::open(source, &finer, PLENTY).is_err());
    }
    let wider_than_the_earth = Placement {
        cell_size: 1e20,
        ..UTM_32
    };
    let fine = RasterOpRequest {
        cell_size_metres: Some(1.0),
        ..request(json!({ "kind": "slope" }))
    };
    let refused = refusal(&dem(directory.path(), &wider_than_the_earth), &fine);
    assert!(refused.contains("cells need"), "{refused}");
}

#[tokio::test]
async fn a_layer_with_a_work_area_computes_the_same_cells() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &LONGITUDE_LATITUDE);
    let slope = RasterOpRequest {
        cell_size_metres: Some(100.0),
        ..request(json!({ "kind": "slope" }))
    };
    let run = RasterOpRun::open(Arc::clone(&source), &slope, PLENTY)
        .map_err(|refusal| refusal.to_string())
        .unwrap();
    let area = run.grid().bbox();
    let edges = [area.min_x, area.min_y, area.max_x, area.max_y];
    let expected = written(&source, &slope, &directory.path().join("op.tif")).await;

    let dem_path = directory.path().join("dem.tif");
    let layers = directory.path().join("layers.toml");
    let text = format!(
        "[[layer]]\nname = \"slope\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = 100.0 }}\n\
         [[layer.op]]\nkind = \"slope\"\n",
        dem_path.display().to_string()
    );
    std::fs::write(&layers, &text).unwrap();
    let output = directory.path().join("layer.tif");
    let bbox = edges.map(|edge| edge.to_string()).join(",");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "slope"])
        .args([
            "--bbox",
            &bbox,
            "--crs",
            "EPSG:32632",
            "--resolution",
            "100",
        ])
        .args(["-o", output.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let layer = first_band(&output);
    assert_eq!(
        (layer.width(), layer.height()),
        (expected.width(), expected.height())
    );
    let same = |(a, b): (&f64, &f64)| a == b || (a.is_nan() && b.is_nan());
    assert!(layer.data().iter().zip(expected.data()).all(same));
    assert!(layer.data().iter().any(|slope| *slope > 5.0));

    let without_area = text.replace("resolution = 100.0", "resolution = 0.0");
    let refused = geoplumb_server::config::Config::parse(&without_area).unwrap_err();
    assert!(refused.contains("positive resolution"), "{refused}");
}

#[test]
fn an_area_that_utm_does_not_cover_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let slope = request(json!({ "kind": "slope" }));
    for (origin, cell_size, reason) in [
        ((7.0, 84.2), 0.001, "from -80 to 84"),
        ((7.0, -79.9), 0.001, "from -80 to 84"),
        ((-20.0, 47.0), 0.11, "33 degrees of longitude"),
    ] {
        let placement = Placement {
            epsg: 4326,
            origin,
            cell_size,
        };
        let refused = refusal(&dem(directory.path(), &placement), &slope);
        assert!(refused.contains(reason), "{refused}");
    }
}

#[test]
fn elevation_ops_refuse_two_bands() {
    let directory = tempfile::tempdir().unwrap();
    let two_bands = Layout {
        bands: 2,
        ..ONE_BAND
    };
    let source = laid_out_dem(directory.path(), &UTM_32, &two_bands);
    let refused = refusal(&source, &request(json!({ "kind": "slope" })));
    assert!(refused.contains("this one has 2"), "{refused}");
}

fn memory_of(source: &Arc<dyn Source>, op: Value) -> u64 {
    RasterOpRun::open(Arc::clone(source), &request(op), PLENTY)
        .map_err(|refusal| refusal.to_string())
        .unwrap()
        .memory_bytes()
}

#[test]
fn memory_grows_with_the_bands_an_op_computes_and_the_blocks_it_reads() {
    let directory = tempfile::tempdir().unwrap();
    let with = |layout: Layout| laid_out_dem(directory.path(), &UTM_32, &layout);
    let focal = || json!({ "kind": "focal" });
    let first_band = || json!({ "kind": "bandmath", "expr": "b0" });
    let one = with(ONE_BAND);
    let twelve = with(Layout {
        bands: 12,
        ..ONE_BAND
    });
    assert!(memory_of(&twelve, focal()) > 2 * memory_of(&one, focal()));
    let of_formula = memory_of(&twelve, first_band());
    assert!(of_formula < memory_of(&twelve, focal()));
    assert!(of_formula > memory_of(&one, first_band()));

    let large_blocks = with(Layout {
        tile_side: 2048,
        ..ONE_BAND
    });
    let needed = memory_of(&large_blocks, focal());
    let block_bytes = 2048 * 2048 * 8;
    assert!(needed > memory_of(&one, focal()) + block_bytes);
    let limits = RasterOpLimits {
        memory_bytes: memory_of(&one, focal()) + block_bytes,
        ..PLENTY
    };
    let Err(refused) = RasterOpRun::open(large_blocks, &request(focal()), limits) else {
        panic!("a file with large blocks was not refused");
    };
    assert!(refused.to_string().contains("gdal_translate -of COG"));
}

fn opened_within(
    source: &Arc<dyn Source>,
    request: &RasterOpRequest,
    time: Duration,
) -> Result<RasterOpRun, RasterOpRefusal> {
    RasterOpRun::open(
        Arc::clone(source),
        request,
        RasterOpLimits { time, ..PLENTY },
    )
}

fn estimated_time(source: &Arc<dyn Source>, request: &RasterOpRequest) -> Duration {
    let (mut too_short, mut enough) = (Duration::ZERO, Duration::from_secs(3600));
    while enough - too_short > enough / 1000 {
        let time = (too_short + enough) / 2;
        match opened_within(source, request, time) {
            Ok(_) => enough = time,
            Err(_) => too_short = time,
        }
    }
    enough
}

#[test]
fn a_refusal_names_the_conversion_only_when_the_converted_file_fits() {
    let directory = tempfile::tempdir().unwrap();
    let with_blocks = |tile_side: u32| {
        let layout = Layout {
            bands: 1,
            tile_side,
        };
        laid_out_dem(directory.path(), &UTM_32, &layout)
    };
    let focal = request(json!({ "kind": "focal" }));
    let large_blocks = with_blocks(4096);
    let memory_of_large_blocks = memory_of(&large_blocks, focal.op.clone());
    let time_of_large_blocks = estimated_time(&large_blocks, &focal);
    let converted = with_blocks(512);
    let memory = RasterOpLimits {
        memory_bytes: memory_of(&converted, focal.op.clone()),
        ..PLENTY
    };
    let time = RasterOpLimits {
        time: estimated_time(&converted, &focal),
        ..PLENTY
    };
    assert!(memory.memory_bytes < memory_of_large_blocks && time.time < time_of_large_blocks);
    let large_blocks = with_blocks(4096);
    let refused = |source: &Arc<dyn Source>, limits: RasterOpLimits| match RasterOpRun::open(
        Arc::clone(source),
        &focal,
        limits,
    ) {
        Ok(_) => panic!("the op was not refused"),
        Err(refusal) => refusal.to_string(),
    };
    let named = "it fits after gdal_translate -of COG -co COMPRESS=DEFLATE";
    for limits in [memory, time] {
        let reason = refused(&large_blocks, limits);
        assert!(reason.contains(named), "{reason}");
    }
    let converted = with_blocks(512);
    for limits in [memory, time] {
        assert!(RasterOpRun::open(Arc::clone(&converted), &focal, limits).is_ok());
    }
    let too_short = RasterOpLimits {
        time: time.time / 2,
        ..PLENTY
    };
    let reason = refused(&converted, too_short);
    assert!(!reason.contains("gdal_translate"), "{reason}");
}

#[test]
fn every_op_over_its_time_is_refused_with_a_cell_size_that_fits() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &UTM_32);
    for entry in published_ops() {
        let fine = RasterOpRequest {
            cell_size_metres: Some(0.5),
            ..request(example_settings(&entry))
        };
        let limit = estimated_time(&source, &fine) / 2;
        let Err(RasterOpRefusal::TooLarge {
            reason,
            finest_cell_size_metres: Some(finest),
        }) = opened_within(&source, &fine, limit)
        else {
            panic!("{} was not refused with a cell size", entry["kind"]);
        };
        assert!(reason.contains("cells take about"), "{reason}");
        assert!(reason.contains(&format!("{finest} m")), "{reason}");
        let coarser = RasterOpRequest {
            cell_size_metres: Some(finest),
            ..fine
        };
        assert!(opened_within(&source, &coarser, limit).is_ok(), "{reason}");
    }
}

#[test]
fn a_raster_too_wide_for_utm_is_refused_for_its_time_and_not_for_its_width() {
    let directory = tempfile::tempdir().unwrap();
    let world = Placement {
        epsg: 4326,
        origin: (-180.0, 90.0),
        cell_size: 0.6,
    };
    let source = dem(directory.path(), &world);
    let doubled = request(json!({ "kind": "bandmath", "expr": "b0 * 2" }));
    let limit = estimated_time(&source, &doubled) / 2;
    let Err(refused) = opened_within(&source, &doubled, limit) else {
        panic!("the op was not refused");
    };
    assert!(
        refused.to_string().contains("cells take about"),
        "{refused}"
    );
}

#[test]
fn the_time_grows_with_blocks_formula_bands_and_a_change_of_crs() {
    let directory = tempfile::tempdir().unwrap();
    let with =
        |placement: &Placement, layout: Layout| laid_out_dem(directory.path(), placement, &layout);
    let slope = request(json!({ "kind": "slope" }));
    let focal = request(json!({ "kind": "focal" }));
    let formula = |expr: String| request(json!({ "kind": "bandmath", "expr": expr }));

    let plain = with(&UTM_32, ONE_BAND);
    let of_plain = estimated_time(&plain, &focal);
    let large_blocks = with(
        &UTM_32,
        Layout {
            tile_side: 2048,
            ..ONE_BAND
        },
    );
    assert!(estimated_time(&large_blocks, &focal) > 6 * of_plain);
    let four_bands = with(
        &UTM_32,
        Layout {
            bands: 4,
            ..ONE_BAND
        },
    );
    assert!(estimated_time(&four_bands, &focal) > 3 * of_plain);
    let in_degrees = with(&LONGITUDE_LATITUDE, ONE_BAND);
    assert!(estimated_time(&in_degrees, &slope) > 2 * estimated_time(&plain, &slope));
    let long = estimated_time(&plain, &formula(vec!["b0"; 160].join("+")));
    assert!(long > 2 * estimated_time(&plain, &formula("b0".into())));
}

#[test]
fn a_focal_op_that_takes_too_long_is_refused_with_the_largest_radius_that_fits() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &UTM_32);
    let focal =
        |op: &str, radius: u64| request(json!({ "kind": "focal", "op": op, "radius": radius }));
    let limit = estimated_time(&source, &focal("median", 50)) / 2;
    let Err(refused) = opened_within(&source, &focal("median", 50), limit) else {
        panic!("the op was not refused");
    };
    let refused = refused.to_string();
    let (_, radius) = refused.split_once("largest radius that fits is ").unwrap();
    let radius: u64 = radius.split_once('.').unwrap().0.parse().unwrap();
    assert!(opened_within(&source, &focal("median", radius), limit).is_ok());
    assert!(opened_within(&source, &focal("median", radius + 1), limit).is_err());
    assert!(opened_within(&source, &focal("mean", radius + 1), limit).is_ok());
}
