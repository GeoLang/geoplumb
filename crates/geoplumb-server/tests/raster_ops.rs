use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use geoplumb::bands::RasterBands;
use geoplumb::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Dtype, RasterPattern, SetField,
    ValueKind,
};
use geoplumb::elements::CogSrc;
use geoplumb::window::{GridSpec, WindowReq};
use geoplumb::{Bbox, Chunk, Crs, RasterChunk, Source};
use geoplumb_server::raster_op::{
    OpRasters, OtherSource, RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpResult,
    RasterOpRun, RasterOpSummary, other_rasters_of_op, published_ops, value_kind_of_input,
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
    // each band is 1 m above the one before
    let bands = (0..layout.bands)
        .map(|band| {
            let mut raised = raster.clone();
            for height in raised.data_mut() {
                *height += band as f64;
            }
            raised
        })
        .collect();
    let bands = BandedRaster::new(bands).unwrap();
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

async fn summarised(
    source: &Arc<dyn Source>,
    request: &RasterOpRequest,
    path: &Path,
) -> RasterOpSummary {
    let run = RasterOpRun::open(Arc::clone(source), request, PLENTY)
        .unwrap_or_else(|refusal| panic!("{}: {refusal}", request.op));
    let summary = run.write(path).await;
    summary.unwrap_or_else(|error| panic!("{}: {error}", request.op))
}

async fn written(source: &Arc<dyn Source>, request: &RasterOpRequest, path: &Path) -> Raster {
    summarised(source, request, path).await;
    first_band(path)
}

fn first_band(path: &Path) -> Raster {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let (width, height) = (reader.levels()[0].width, reader.levels()[0].height);
    let window = reader.read_window_bands(0, 0, 0, width, height).unwrap();
    window.bands()[0].clone()
}

fn lon_lat(x: f64, y: f64) -> [f64; 2] {
    let to_lonlat = projicio_core::Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let point = projicio_core::Coord3d::new(x, y, 0.0);
    let point = to_lonlat.convert(point).unwrap();
    [point.x, point.y]
}

fn cell_of_utm_32(column: f64, row: f64) -> [f64; 2] {
    let (x, y) = UTM_32.origin;
    lon_lat(
        x + (column + 0.5) * UTM_32.cell_size,
        y - (row + 0.5) * UTM_32.cell_size,
    )
}

fn example_settings(entry: &Value) -> Value {
    let mut settings = json!({ "kind": entry["kind"] });
    // the classes of the raster are not those of esa worldcover, and its middle has no stream
    match entry["kind"].as_str().unwrap() {
        "curve_number_runoff" => {
            settings["curve_numbers"] = json!([{ "class": 3, "a": 40, "b": 60, "c": 70, "d": 80 }]);
        }
        "manning_roughness" => {
            settings["roughnesses"] = json!([
                { "class": 2, "roughness": 0.2 },
                { "class": 3, "roughness": 0.1 },
            ]);
        }
        "basin_report" => settings["snap_metres"] = json!(3000),
        "best_areas" => settings["lowest_score"] = json!(600),
        "suitability" => {
            settings["lines"] = json!([{ "band": 0, "worst": 300, "best": 700 }]);
            settings["weights"] = json!([{ "band": 0, "weight": 1 }]);
        }
        // a year takes a debug build a minute
        "solar_energy_of_period" => {
            settings["last_month"] = json!(1);
            settings["last_day"] = json!(1);
        }
        // the outermost cells have no slope and do not burn
        "fire_arrival_time" | "fire_path" => {
            settings["starts"] = json!([cell_of_utm_32(150.0, 150.0)]);
        }
        // a layer that is always full is solved in a few steps
        "groundwater_level" | "groundwater_pollution" => settings["cover"] = json!("confined"),
        _ => {}
    }
    for name in entry["required"].as_array().unwrap() {
        let name = name.as_str().unwrap();
        settings[name] = match name {
            "expr" => json!("b0 * 2"),
            "classes" if entry["kind"] == "class_statistics" => json!("classes"),
            // the classes 1 to 8 are fuel models too
            "fuel" => json!("classes"),
            "wind_kmh" => json!(20),
            "wind_from" => json!(270),
            "dead_moisture_percent" => json!(6),
            "hours" => json!(24),
            "dates" => json!("2020, 2021, 2022, 2023, 2024"),
            "classes" => json!([{ "min": 0.0, "max": 500.0, "value": 1.0 }]),
            "search_metres" | "distance_metres" | "smallest_distance_metres" => json!(100),
            "largest_distance_metres" => json!(400),
            "observer" | "point" => json!(cell_of_utm_32(150.0, 150.0)),
            // leaves the corners of the raster without a value
            "radius" => json!(1000),
            "threshold" => json!(20000),
            "water_level" => json!(600),
            // the ground there is at 500
            "starting_points" | "starts" => json!([cell_of_utm_32(0.0, 150.0)]),
            "destination" => json!(cell_of_utm_32(250.0, 20.0)),
            "rainfall_mm_per_hour" => json!(50),
            "duration_minutes" => json!(2),
            "interval" => json!(50),
            "range" => json!(20),
            "min" => json!(300),
            "max" => json!(700),
            "band" => json!(0),
            "op" => json!("add"),
            "epsg" => json!(32632),
            "other" | "earlier" | "dem" | "colours" => json!("dem"),
            "others" => json!(["dem"]),
            "features" => {
                let place = cell_of_utm_32(20.0, 30.0);
                json!([{ "value": 2, "geometry": { "type": "Point", "coordinates": place } }])
            }
            // a hollow of the raster has its middle at column 31 and row 94, and the ground rises behind it
            "roads" => {
                let ends = [85.0, 100.0].map(|row| cell_of_utm_32(45.0, row));
                let line = json!({ "type": "LineString", "coordinates": ends });
                json!([{ "value": 2, "geometry": line }])
            }
            "lines" | "streams" => {
                let ends = [4.0, 55.0].map(|column| cell_of_utm_32(column, 94.0));
                let line = json!({ "type": "LineString", "coordinates": ends });
                json!([{ "value": 2, "geometry": line }])
            }
            "top_metres" => json!(3),
            "top_measured_from" => json!("ground"),
            "points" => {
                let place = cell_of_utm_32(20.0, 30.0);
                json!([{ "value": 480, "geometry": { "type": "Point", "coordinates": place } }])
            }
            "contours" => {
                let lines = [(0.0, -2.0), (150.0, 150.0), (302.0, 302.0)];
                json!(lines.map(|(height, row)| {
                    let ends = [cell_of_utm_32(-2.0, row), cell_of_utm_32(302.0, row)];
                    json!({ "value": height, "geometry": { "type": "LineString", "coordinates": ends } })
                }))
            }
            "fixed_levels" => {
                let ends = [cell_of_utm_32(20.0, 5.0), cell_of_utm_32(20.0, 295.0)];
                json!([{ "value": 480, "geometry": { "type": "LineString", "coordinates": ends } }])
            }
            "pollutant" => {
                let place = cell_of_utm_32(200.0, 30.0);
                json!([{ "value": 9, "geometry": { "type": "Point", "coordinates": place } }])
            }
            "thickness_metres" => json!(100),
            "conductivity_metres_per_day" => json!(5),
            "recharge_mm_per_year" => json!(200),
            "days" => json!(30),
            "dispersivity_metres" => json!(20),
            "examples" | "checks" => {
                let places = [("1", 20.0, 30.0), ("7", 270.0, 200.0)];
                json!(places.map(|(class, column, row)| {
                    let place = cell_of_utm_32(column, row);
                    json!({ "class": class, "geometry": { "type": "Point", "coordinates": place } })
                }))
            }
            "sun_height" => json!(40),
            "reflectance" => json!("landsat_surface"),
            "month" => json!(7),
            "day" => json!(6),
            "sun_direction" => json!(120),
            "outline" => {
                let corners = [(10.0, 10.0), (290.0, 10.0), (150.0, 290.0), (10.0, 10.0)];
                json!([[corners.map(|(column, row)| cell_of_utm_32(column, row))]])
            }
            "constant" => json!(1),
            "function" => json!("sqrt"),
            "dtype" => json!("f64"),
            "valid_values" => json!([{ "value": 500 }]),
            "values" | "forest_classes" => json!([{ "value": 3 }]),
            "outlet" | "start" => json!(cell_of_utm_32(150.0, 150.0)),
            "smallest_square_metres" => json!(10_000),
            "storm_depth_mm" => json!(50),
            "soil_group" => json!("B"),
            other => panic!("{} needs an example of {other}", entry["kind"]),
        };
    }
    settings
}

fn write_class_raster(
    path: &Path,
    side: usize,
    format: SampleFormat,
    class: impl Fn(usize, usize) -> f64,
) {
    let classes = (0..side * side)
        .map(|index| class(index % side, index / side))
        .collect();
    let raster = Raster::from_vec(side, side, classes, 10.0, 0.0).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(UTM_32.epsg),
        origin_x: UTM_32.origin.0,
        origin_y: UTM_32.origin.1,
        pixel_width: UTM_32.cell_size,
        pixel_height: UTM_32.cell_size,
        overview_levels: 0,
        compression: Compression::Deflate,
        format,
        nodata: Some(0.0.into()),
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn classes(directory: &Path, format: SampleFormat) -> Arc<dyn Source> {
    let path = directory.join(format!("classes-{format:?}.tif"));
    write_class_raster(&path, SIDE, format, |column, row| {
        (column / 60 + row / 90 + 1) as f64
    });
    Arc::new(CogSrc::open_file(&path, ValueKind::Categorical, None).unwrap())
}

struct Inputs {
    dem: Arc<dyn Source>,
    five_dates: Arc<dyn Source>,
    two_bands: Arc<dyn Source>,
    six_bands: Arc<dyn Source>,
    classes: Arc<dyn Source>,
}

fn dem_with_bands(directory: &Path, bands: usize) -> Arc<dyn Source> {
    let path = directory.join(format!("{bands}-bands.tif"));
    let layout = Layout { bands, ..ONE_BAND };
    write_dem(&path, &UTM_32, &layout);
    opened(&path)
}

impl Inputs {
    fn new(directory: &Path) -> Inputs {
        Inputs {
            dem: dem(directory, &UTM_32),
            five_dates: dem_with_bands(directory, 5),
            two_bands: dem_with_bands(directory, 2),
            six_bands: dem_with_bands(directory, 6),
            classes: classes(directory, SampleFormat::U8),
        }
    }

    fn of_request(&self, entry: &Value, request: &RasterOpRequest) -> OpRasters {
        let others = other_rasters_of_op(&request.op).unwrap();
        let opened = others.into_iter().map(|needed| {
            let source = match needed.value_kind {
                ValueKind::Categorical => &self.classes,
                _ => &self.dem,
            };
            let other = OtherSource {
                source: Arc::clone(source),
                metres_per_height_unit: None,
            };
            (needed.id, other)
        });
        OpRasters::new(Arc::clone(self.of(entry)), opened.collect())
    }

    fn of(&self, entry: &Value) -> &Arc<dyn Source> {
        let kind = value_kind_of_input(entry).unwrap();
        assert_eq!(
            kind == ValueKind::Categorical,
            entry["x-input"] == "classes"
        );
        match kind {
            ValueKind::Categorical => &self.classes,
            _ if entry["kind"] == "trend" => &self.five_dates,
            _ if entry["kind"] == "plant_water_from_temperatures" => &self.two_bands,
            _ if ["tasseled_cap", "plant_water_use"]
                .map(Value::from)
                .contains(&entry["kind"]) =>
            {
                &self.six_bands
            }
            _ => &self.dem,
        }
    }
}

#[tokio::test]
async fn every_published_op_writes_a_readable_file_from_its_defaults() {
    let directory = tempfile::tempdir().unwrap();
    let inputs = Inputs::new(directory.path());
    for entry in &published_ops() {
        let kind = &entry["kind"];
        // heights are neither an image nor weather, and have one group of values
        if [
            "topographic_correction",
            "tasseled_cap",
            "water_map",
            "water_areas",
            "automatic_threshold",
            "plant_water_use",
            "plant_water_from_temperatures",
        ]
        .map(Value::from)
        .contains(kind)
        {
            continue;
        }
        let output = directory.path().join("result");
        let request = request(example_settings(entry));
        let run = RasterOpRun::open(inputs.of_request(entry, &request), &request, PLENTY)
            .unwrap_or_else(|refusal| panic!("{kind}: {refusal}"));
        let result = run.result();
        assert!(run.memory_bytes() > 0 && run.estimated_time() > Duration::ZERO);
        let summary = run
            .write(&output)
            .await
            .unwrap_or_else(|error| panic!("{kind}: {error}"));
        let RasterOpResult::Raster { is_categorical, .. } = result else {
            assert_eq!(entry["x-output"], "features");
            let text = std::fs::read_to_string(&output).unwrap();
            let written: Value = serde_json::from_str(&text).unwrap();
            let features = written["features"].as_array().unwrap();
            match summary {
                RasterOpSummary::Features { count, .. } => assert_eq!(count, features.len()),
                RasterOpSummary::Report { values, .. } => assert!(!values.is_empty()),
                RasterOpSummary::Accuracy { places, .. } => assert_eq!(places, features.len()),
                RasterOpSummary::Objects { count, .. } => assert_eq!(count, features.len()),
                summary => panic!("{kind}: {summary:?}"),
            }
            assert!(!features.is_empty(), "{kind}");
            continue;
        };
        assert_eq!(entry["x-output"], "raster", "{kind}");
        let raster = first_band(&output);
        if kind != "clip_to_outline" {
            assert_eq!((raster.width(), raster.height()), (SIDE, SIDE), "{kind}");
        }
        let has_value = |value: &&f64| !value.is_nan() && !raster.is_nodata(**value);
        let valid = raster.data().iter().filter(has_value).count();
        // a stream covers few cells, and a quality band has one value on few
        let fewest = match kind.as_str().unwrap() {
            "stream_order" | "mask" | "rasterize" => 1,
            _ => SIDE * SIDE / 10,
        };
        assert!(valid >= fewest, "{kind} has {valid} cells");
        let square_metres = valid as f64 * 100.0;
        match (is_categorical, summary) {
            (true, RasterOpSummary::Classes { areas, .. }) => {
                let sum: f64 = areas.iter().map(|area| area.square_metres).sum();
                assert!((sum / square_metres - 1.0).abs() < 1e-9, "{kind}: {sum}");
            }
            (false, RasterOpSummary::Values { bands, .. }) => {
                let band = bands[0].unwrap();
                let lowest = raster.data().iter().filter(has_value);
                let lowest = lowest.copied().fold(f64::INFINITY, f64::min);
                assert_eq!(band.lowest, lowest, "{kind}");
                assert!(band.lowest <= band.mean && band.mean <= band.highest);
            }
            (false, RasterOpSummary::Report { values, .. }) => {
                assert!(
                    (values[0].value / square_metres - 1.0).abs() < 1e-9,
                    "{kind}"
                );
            }
            (false, RasterOpSummary::HeightChange { .. }) => assert_eq!(kind, "height_change"),
            (false, RasterOpSummary::ClassStatistics { classes }) => assert!(!classes.is_empty()),
            (_, summary) => panic!("{kind}: {summary:?}"),
        }
    }
}

fn is_point(setting: &Value) -> bool {
    setting["x-pick"] == "point"
        && setting["type"] == "array"
        && setting["items"]["type"] == "number"
        && setting["minItems"] == 2
        && setting["maxItems"] == 2
}

fn check_setting(op: &str, name: &str, setting: &Value) {
    let is_shape = ["polygons", "features", "class_features"]
        .map(Value::from)
        .contains(&setting["x-pick"]);
    if setting["enum"].is_array() || is_point(setting) || is_shape {
        return;
    }
    if setting["x-pick"] == "raster" || setting["items"]["x-pick"] == "raster" {
        let values = setting["x-values"].as_str().unwrap();
        assert!(["elevation", "classes", "raster"].contains(&values));
        return;
    }
    match setting["type"].as_str() {
        Some("number" | "integer") => {}
        // the only texts a request can have, parsed as a formula and as dates
        Some("string") => assert!(
            [("bandmath", "expr"), ("trend", "dates")].contains(&(op, name)),
            "{setting}"
        ),
        Some("array") => {
            assert!(setting["maxItems"].is_number(), "{op} {name}");
            if is_point(&setting["items"]) {
                return;
            }
            let fields = setting["items"]["properties"].as_object();
            let fields = fields.unwrap_or_else(|| panic!("{op} {name}: {setting}"));
            for (field, setting) in fields {
                let is_number = ["number", "integer"]
                    .map(Value::from)
                    .contains(&setting["type"]);
                assert!(is_number, "{op} {name} {field}");
            }
        }
        _ => panic!("{op} has a setting {name} of an unknown shape: {setting}"),
    }
}

#[test]
fn published_settings_have_a_shape_that_a_form_can_draw() {
    for entry in published_ops() {
        let op = entry["kind"].as_str().unwrap();
        assert!(entry["title"].is_string() && entry["description"].is_string());
        let input = entry["x-input"].as_str().unwrap();
        assert!(["elevation", "cost", "classes", "raster"].contains(&input));
        for (name, setting) in entry["properties"].as_object().unwrap() {
            assert!(setting["title"].is_string(), "{op} {name}");
            let has_empty_default = setting.get("default") == Some(&Value::Null);
            assert!(!has_empty_default, "{op} {name}");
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
    let viewshed = published.iter().find(|op| op["kind"] == "viewshed");
    let settings = viewshed.unwrap()["properties"].as_object().unwrap();
    let in_order: Vec<&String> = settings.keys().collect();
    assert_eq!(in_order, ["observer", "height", "radius"]);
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
        json!({ "kind": "onnx", "model": "/etc/passwd" }),
        json!({ "kind": "classifier", "labels": "/etc/passwd" }),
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
        (
            json!({ "kind": "trend", "dates": "2020, 2021, 2022, 2023, 2024" }),
            "the raster has 1 bands and there are 5 dates",
        ),
        (
            json!({ "kind": "trend", "dates": "2020-02-30" }),
            "trend: \"2020-02-30\" is neither a year",
        ),
        (
            json!({ "kind": "trend", "dates": "2020, 2021" }),
            "trend: at least 5 dates",
        ),
        (json!("slope"), "no kind"),
        (
            json!({ "kind": "viewshed", "observer": [400.0, 46.0], "radius": 10 }),
            "is not a longitude",
        ),
        (
            json!({ "kind": "viewshed", "observer": [10.0, 46.0], "radius": 10 }),
            "outside the region",
        ),
        (
            json!({ "kind": "cumulative_cost", "starts": [] }),
            "the least is 1",
        ),
        (
            json!({ "kind": "solar_energy", "month": 2, "day": 30 }),
            "is not YYYY-MM-DD",
        ),
        (
            json!({ "kind": "solar_energy_of_period", "last_year": 2025 }),
            "ends on 2025-12-31, before it starts on 2026-01-01",
        ),
        (json!({ "kind": "pca", "components": 2 }), "has 1"),
        (
            json!({ "kind": "mask", "band": 1, "valid_values": [{ "value": 1 }] }),
            "the last band of the raster is b0",
        ),
        (json!({ "kind": "cast", "dtype": "i16" }), "set nodata"),
        (json!({ "kind": "polygonize" }), "opened as Continuous"),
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
async fn slopes_are_in_the_unit_of_the_request_and_heights_in_feet_become_metres() {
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

    let percent = request(json!({ "kind": "slope", "unit": "percent" }));
    let percent = written(&source, &percent, &directory.path().join("percent.tif")).await;
    assert!((percent.get(150, 150).unwrap() / tangent(&metres) - 100.0).abs() < 1e-3);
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
    assert!(refused.contains("too large"), "{refused}");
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
fn ops_for_one_band_refuse_two() {
    let directory = tempfile::tempdir().unwrap();
    let two_bands = Layout {
        bands: 2,
        ..ONE_BAND
    };
    let source = laid_out_dem(directory.path(), &UTM_32, &two_bands);
    let refused = refusal(&source, &request(json!({ "kind": "slope" })));
    assert!(refused.contains("this one has 2"), "{refused}");
    let texture = json!({ "kind": "texture", "min": 0, "max": 1 });
    assert!(refusal(&source, &request(texture)).contains("this one has 2"));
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
    let inputs = Inputs::new(directory.path());
    let with_a_cell_size = |entry: &Value| entry["x-sets-cells"] == false;
    for entry in published_ops().into_iter().filter(with_a_cell_size) {
        let opened = |request: &RasterOpRequest, time: Duration| {
            let limits = RasterOpLimits { time, ..PLENTY };
            RasterOpRun::open(inputs.of_request(&entry, request), request, limits)
        };
        let estimated = |request: &RasterOpRequest| {
            let run = opened(request, Duration::MAX);
            run.unwrap_or_else(|refusal| panic!("{refusal}"))
                .estimated_time()
        };
        let fine = RasterOpRequest {
            cell_size_metres: Some(1.0),
            ..request(example_settings(&entry))
        };
        let coarse = RasterOpRequest {
            cell_size_metres: Some(5.0),
            ..fine.clone()
        };
        // merging the lines of contours takes as long at every cell size
        let limit = (estimated(&fine) + estimated(&coarse)) / 2;
        let Err(RasterOpRefusal::TooLarge {
            reason,
            finest_cell_size_metres: Some(finest),
        }) = opened(&fine, limit)
        else {
            panic!("{} was not refused with a cell size", entry["kind"]);
        };
        let start = "The area is too large for cells of 1 m. It takes about ";
        assert!(reason.starts_with(start), "{reason}");
        assert!(reason.contains(&format!("{finest} m")), "{reason}");
        let coarser = RasterOpRequest {
            cell_size_metres: Some(finest),
            ..fine
        };
        assert!(opened(&coarser, limit).is_ok(), "{reason}");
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
    assert!(refused.to_string().contains("It takes about"), "{refused}");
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

fn write_utm_dem(path: &Path, side: usize, height: impl Fn(usize, usize) -> f64) {
    let heights = (0..side * side)
        .map(|index| height(index % side, index / side))
        .collect();
    let raster = Raster::from_vec(side, side, heights, UTM_32.cell_size, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 512,
        tile_height: 512,
        geo_keys: GeoKeyDirectory::projected(UTM_32.epsg),
        origin_x: UTM_32.origin.0,
        origin_y: UTM_32.origin.1,
        pixel_width: UTM_32.cell_size,
        pixel_height: UTM_32.cell_size,
        overview_levels: 2,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn utm_dem(directory: &Path, height: impl Fn(usize, usize) -> f64) -> Arc<dyn Source> {
    let path = directory.join("plane.tif");
    write_utm_dem(&path, SIDE, height);
    opened(&path)
}

#[tokio::test]
async fn contours_of_a_plane_are_straight_lines_in_longitude_and_latitude() {
    let directory = tempfile::tempdir().unwrap();
    // one metre up for each column, so a line every 50 columns
    let plane = utm_dem(directory.path(), |column, _| column as f64 + 0.5);
    let output = directory.path().join("lines.geojson");
    let contours = request(json!({ "kind": "contours", "interval": 50 }));
    let summary = summarised(&plane, &contours, &output).await;
    let RasterOpSummary::Features {
        count,
        length_metres: Some(length),
        ..
    } = summary
    else {
        panic!("{summary:?}");
    };
    assert_eq!(count, 5);
    assert!((length - 5.0 * 2990.0).abs() < 15.0, "{length}");

    let text = std::fs::read_to_string(&output).unwrap();
    let written: Value = serde_json::from_str(&text).unwrap();
    assert!(written.get("crs").is_none());
    let line = &written["features"][0];
    assert_eq!(line["properties"]["elevation"], 50.0);
    assert_eq!(line["geometry"]["type"], "MultiLineString");
    let first = &line["geometry"]["coordinates"][0][0];
    let [longitude, latitude] = [0, 1].map(|axis| first[axis].as_f64().unwrap());
    let expected = [0.0, 299.0].map(|row| cell_of_utm_32(49.5, row));
    let is_an_end = expected
        .iter()
        .any(|[expected_longitude, expected_latitude]| {
            (longitude - expected_longitude).abs() < 1e-6
                && (latitude - expected_latitude).abs() < 2e-5
        });
    assert!(is_an_end, "{longitude}, {latitude} is not in {expected:?}");
}

#[tokio::test]
async fn too_many_contour_points_are_refused_before_the_lines_are_made() {
    let directory = tempfile::tempdir().unwrap();
    let rough = utm_dem(directory.path(), |column, row| {
        let cell = (row * SIDE + column) as u64 + 1;
        // the multiplier of splitmix64 leaves no pattern in the high bits
        ((cell.wrapping_mul(cell).wrapping_mul(0x9e37_79b9_7f4a_7c15) >> 40) % 1000) as f64
    });
    let lines = request(json!({ "kind": "contours", "interval": 1 }));
    let output = directory.path().join("lines.geojson");
    let run = RasterOpRun::open(Arc::clone(&rough), &lines, PLENTY)
        .map_err(|refusal| refusal.to_string())
        .unwrap();
    let error = run.write(&output).await.unwrap_err();
    assert!(
        error.contains("a larger height between two lines"),
        "{error}"
    );
    assert!(!output.exists());
    let smooth = json!({ "kind": "contours", "interval": 1200.0, "base": 500.0 });
    summarised(&rough, &request(smooth), &output).await;
}

#[tokio::test]
async fn the_cheapest_path_has_its_length_and_cost() {
    let directory = tempfile::tempdir().unwrap();
    let uniform = utm_dem(directory.path(), |_, _| 2.0);
    let path = request(json!({
        "kind": "least_cost_path",
        "starts": [cell_of_utm_32(20.0, 100.0)],
        "destination": cell_of_utm_32(220.0, 100.0),
    }));
    let output = directory.path().join("path.geojson");
    let summary = summarised(&uniform, &path, &output).await;
    let RasterOpSummary::Features {
        count: 1,
        length_metres: Some(length),
        cost: Some(cost),
        walking_seconds: None,
    } = summary
    else {
        panic!("{summary:?}");
    };
    assert!((length - 2000.0).abs() < 1e-6, "{length}");
    assert!((cost - 4000.0).abs() < 1e-6, "{cost}");

    let mut walk = path.op.clone();
    walk["kind"] = json!("walking_path");
    let summary = summarised(&uniform, &request(walk), &output).await;
    let RasterOpSummary::Features {
        cost: None,
        walking_seconds: Some(seconds),
        ..
    } = summary
    else {
        panic!("{summary:?}");
    };
    // 2 km of level ground at 5 km an hour
    assert!((seconds - 1440.0).abs() < 1e-6, "{seconds}");
}

#[tokio::test]
async fn the_area_of_a_class_in_degrees_is_the_area_on_the_ground() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &LONGITUDE_LATITUDE);
    let whole = json!({ "kind": "reclassify", "classes": [{ "min": 0, "max": 9000, "value": 7 }] });
    let output = directory.path().join("class.tif");
    let summary = summarised(&source, &request(whole), &output).await;
    let RasterOpSummary::Classes { areas, .. } = summary else {
        panic!("{summary:?}");
    };
    assert_eq!((areas.len(), areas[0].value), (1, 7.0));
    // 0.3 by 0.3 degrees from 46.7 to 47 north: 111.32 km times cos(46.85) by 111.17 km for one degree
    let expected = 0.3 * 0.3 * 76_250.0 * 111_170.0;
    let area = areas[0].square_metres;
    assert!((area / expected - 1.0).abs() < 0.002, "{area}");
}

#[tokio::test]
async fn class_ops_read_whole_numbers_stored_as_floats() {
    let directory = tempfile::tempdir().unwrap();
    let as_integers = classes(directory.path(), SampleFormat::U8);
    let output = directory.path().join("result.tif");
    let operations = [
        json!({ "kind": "sieve", "threshold": 6000 }),
        json!({ "kind": "proximity", "values": [{ "value": 3 }] }),
    ];
    for op in operations {
        let expected = written(&as_integers, &request(op.clone()), &output).await;
        let as_floats = classes(directory.path(), SampleFormat::F32);
        let result = written(&as_floats, &request(op), &output).await;
        assert_eq!(result.data(), expected.data());
        assert!(result.data().iter().any(|value| *value != result.data()[0]));
    }
}

#[test]
fn memory_counts_the_cast_of_floats_to_whole_numbers() {
    let directory = tempfile::tempdir().unwrap();
    let [integers, floats] =
        [SampleFormat::I32, SampleFormat::F32].map(|format| classes(directory.path(), format));
    let operations = [
        json!({ "kind": "sieve" }),
        json!({ "kind": "proximity", "values": [{ "value": 3 }] }),
    ];
    for op in operations {
        let of_cast = memory_of(&floats, op.clone()) - memory_of(&integers, op.clone());
        assert!(of_cast >= 9 * (SIDE * SIDE) as u64, "{op}: {of_cast}");
    }
}

#[tokio::test]
async fn groups_of_similar_cells_have_values_in_every_overview() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("large.tif");
    write_utm_dem(&path, 1100, |column, row| {
        (column / 300 * 100 + row / 500) as f64
    });
    let output = directory.path().join("groups.tif");
    let groups = request(json!({ "kind": "kmeans", "clusters": 3 }));
    summarised(&opened(&path), &groups, &output).await;
    let reader = CogReader::open(std::fs::File::open(&output).unwrap()).unwrap();
    assert_eq!(reader.levels().len(), 3);
    for (level, size) in reader.levels().iter().enumerate() {
        let window = reader.read_window_bands(level, 0, 0, size.width, size.height);
        let window = window.unwrap();
        let cells = &window.bands()[0];
        let empty = cells.data().iter().filter(|value| cells.is_nodata(**value));
        assert!(empty.count() < cells.data().len() / 20, "level {level}");
    }
}

// 1000 m up for each degree east of Greenwich
struct Earth;

impl Source for Earth {
    fn constraint(&self) -> Constraint {
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
            bands: SetField::one(1),
            crs: SetField::one(Crs::wgs84()),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        })))
    }

    fn identity(&self) -> String {
        "Earth".into()
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: -180.0,
            origin_y: 90.0,
            base_resolution: 1.0 / 3600.0,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(Bbox::new(-180.0, -90.0, 180.0, 90.0))
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        let columns = (req.bbox.width() / req.resolution).round() as usize;
        let rows = (req.bbox.height() / req.resolution).round() as usize;
        let heights = (0..columns * rows)
            .map(|index| {
                let column = (index % columns) as f64 + 0.5;
                1000.0 * (req.bbox.min_x + column * req.resolution)
            })
            .collect();
        let band = Raster::from_vec(columns, rows, heights, req.resolution, f64::NAN).unwrap();
        let chunk = RasterChunk {
            bands: RasterBands::from_rasters(vec![band]).unwrap(),
            bbox: req.bbox,
            resolution: req.resolution,
            crs: Crs::wgs84(),
        };
        Box::pin(async move { Ok(Chunk::Raster(chunk)) })
    }
}

#[tokio::test]
async fn a_source_over_the_whole_earth_runs_on_a_region() {
    let directory = tempfile::tempdir().unwrap();
    let earth: Arc<dyn Source> = Arc::new(Earth);
    let output = directory.path().join("result.tif");
    let slope = request(json!({ "kind": "slope" }));
    let region = Some([7.6, 46.8, 7.7, 46.9]);
    let here = |request: &RasterOpRequest| RasterOpRequest {
        region,
        ..request.clone()
    };
    let slopes = written(&earth, &here(&slope), &output).await;
    // one degree of longitude is 76.2 km there
    let expected = (1000.0f64 / 76_200.0).atan().to_degrees();
    let valid: Vec<f64> = slopes
        .data()
        .iter()
        .copied()
        .filter(|s| s.is_finite())
        .collect();
    assert!(valid.len() > slopes.data().len() * 9 / 10);
    for slope in valid {
        assert!((slope / expected - 1.0).abs() < 0.01, "{slope}");
    }
    let heights = request(json!({ "kind": "bandmath", "expr": "b0" }));
    let heights = written(&earth, &here(&heights), &output).await;
    assert_eq!((heights.width(), heights.height()), (360, 360));
    assert!(heights.data().iter().all(|h| (7600.0..7700.0).contains(h)));

    let refused = refusal(&earth, &slope);
    assert!(refused.contains("choose a region"), "{refused}");
}

#[tokio::test]
async fn a_region_op_computes_what_a_layer_with_the_same_work_area_does() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &UTM_32);
    let streams = request(json!({ "kind": "stream_order", "threshold": 20000 }));
    let expected = written(&source, &streams, &directory.path().join("op.tif")).await;
    let (x, y) = UTM_32.origin;
    let side = SIDE as f64 * UTM_32.cell_size;
    let edges = [x, y - side, x + side, y];
    let layers = directory.path().join("layers.toml");
    let text = format!(
        "[[layer]]\nname = \"streams\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
         gray = {{ min = 0.0, max = 5.0 }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = 10.0 }}\n\
         [[layer.op]]\nkind = \"stream_order\"\nthreshold = 20000.0\n",
        directory.path().join("dem.tif").display().to_string()
    );
    std::fs::write(&layers, text).unwrap();
    let output = directory.path().join("layer.tif");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "streams"])
        .args(["-o", output.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let same = |(a, b): (&f64, &f64)| a == b || (a.is_nan() && b.is_nan());
    let layer = first_band(&output);
    assert!(layer.data().iter().zip(expected.data()).all(same));
}

#[tokio::test]
async fn an_area_of_a_million_cells_is_computed_as_a_whole() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("slope.tif");
    write_utm_dem(&path, 1100, |column, _| column as f64);
    let flood = request(json!({
        "kind": "flood_depth",
        "water_level": 550,
        "starting_points": [cell_of_utm_32(10.0, 10.0)],
    }));
    let source = opened(&path);
    let output = directory.path().join("depth.tif");
    let summary = summarised(&source, &flood, &output).await;
    let RasterOpSummary::Values { bands, .. } = summary else {
        panic!("{summary:?}");
    };
    let depths = bands[0].unwrap();
    assert_eq!((depths.lowest, depths.highest), (1.0, 550.0));

    let coarse = RasterOpRequest {
        cell_size_metres: Some(20.0),
        ..flood.clone()
    };
    let memory = |request: &RasterOpRequest| {
        RasterOpRun::open(Arc::clone(&source), request, PLENTY)
            .map_err(|refusal| refusal.to_string())
            .unwrap()
            .memory_bytes()
    };
    let more_cells = 1100 * 1100 - 550 * 550;
    assert!(memory(&flood) - memory(&coarse) > 40 * more_cells);
}

#[tokio::test]
async fn classes_have_names_and_only_hidden_ground_is_transparent() {
    let directory = tempfile::tempdir().unwrap();
    let inputs = Inputs::new(directory.path());
    let names_of = async |kind: &str| -> Vec<(f64, Option<String>)> {
        let entry = published_ops()
            .into_iter()
            .find(|entry| entry["kind"] == kind)
            .unwrap();
        let output = directory.path().join("classes.tif");
        let request = request(example_settings(&entry));
        let run = RasterOpRun::open(Arc::clone(inputs.of(&entry)), &request, PLENTY)
            .map_err(|refusal| refusal.to_string())
            .unwrap();
        let transparent = (kind == "viewshed").then_some(0.0);
        assert_eq!(run.transparent_class(), transparent, "{kind}");
        let RasterOpSummary::Classes { areas, .. } = run.write(&output).await.unwrap() else {
            panic!("{kind} has no classes");
        };
        areas
            .into_iter()
            .map(|area| (area.value, area.name))
            .collect()
    };
    assert_eq!(
        names_of("viewshed").await,
        [("hidden", 0.0), ("visible", 1.0)].map(|(name, value)| (value, Some(name.to_string())))
    );
    for kind in ["geomorphon", "flow_direction"] {
        let names = names_of(kind).await;
        assert!(names.iter().all(|(_, name)| name.is_some()), "{names:?}");
    }
    let basins = names_of("watershed").await;
    assert!(basins.iter().all(|(_, name)| name.is_none()), "{basins:?}");
}

fn write_rough_hills(path: &Path, side: usize, cell_size: f64, roughness: f64) -> Arc<dyn Source> {
    let heights = (0..side * side).map(|index| {
        let (x, y) = ((index % side) as f64, (index / side) as f64);
        let noise = roughness * (x * 12.9 + y * 78.2).sin();
        cell_size * (x / 40.0).sin() * (y / 60.0).cos() + noise
    });
    let raster = Raster::from_vec(side, side, heights.collect(), cell_size, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(UTM_32.epsg),
        origin_x: UTM_32.origin.0,
        origin_y: UTM_32.origin.1,
        pixel_width: cell_size,
        pixel_height: cell_size,
        overview_levels: 0,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
    opened(path)
}

#[tokio::test]
async fn each_strength_smooths_more_and_the_default_is_medium_with_half_a_metre() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("result.tif");
    let path = directory.path().join("hills.tif");
    let source = write_rough_hills(&path, SIDE, 1.0, 0.3);
    let smoothed = async |settings: Value| {
        let mut op = settings;
        op["kind"] = json!("smooth_terrain");
        written(&source, &request(op), &output).await
    };
    // the hills bend by 0.0001 m between rows, so the bends left are those of the noise
    let bends = |heights: &Raster| {
        let rows = heights.data().iter().zip(&heights.data()[SIDE..]);
        let rows = rows.zip(&heights.data()[2 * SIDE..]);
        rows.map(|((above, middle), below)| (above - 2.0 * middle + below).abs())
            .sum::<f64>()
    };
    let mut left = vec![bends(&first_band(&path))];
    for strength in ["light", "medium", "strong"] {
        let settings = json!({ "strength": strength, "largest_change_metres": 0.5 });
        left.push(bends(&smoothed(settings).await));
    }
    assert!(left[1] < 0.1 * left[0], "{left:?}");
    assert!(left[2] < 0.7 * left[1], "{left:?}");
    assert!(left[3] < 0.7 * left[2], "{left:?}");

    let by_default = smoothed(json!({})).await;
    let medium = smoothed(json!({ "strength": "medium" })).await;
    assert_eq!(by_default.data(), medium.data());

    let source = write_rough_hills(&path, SIDE, 1.0, 1.0);
    let op = json!({ "kind": "smooth_terrain", "strength": "strong" });
    let original = first_band(&path);
    let limited = written(&source, &request(op), &output).await;
    let heights = limited.data().iter().zip(original.data());
    let farthest = heights.map(|(after, before)| (after - before).abs());
    let farthest = farthest.fold(0.0, f64::max);
    assert!((farthest - 0.5).abs() < 1e-3, "{farthest}");
}

#[tokio::test]
async fn smoothing_has_a_note_on_coarse_cells_and_on_many_cells_at_the_limit() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("result.tif");
    // the smooth heights are compared with those before in squares of 512 cells
    let side = 600;
    let op = || request(json!({ "kind": "smooth_terrain", "strength": "strong" }));
    let summary_of = async |cell_size: f64, roughness: f64| {
        let path = directory.path().join("hills.tif");
        let source = write_rough_hills(&path, side, cell_size, roughness);
        summarised(&source, &op(), &output).await
    };
    let RasterOpSummary::Values { bands, .. } = summary_of(2.0, 0.1).await else {
        panic!("fine cells with little noise need no note");
    };
    assert!(bands[0].is_some());

    let share = "Cells that moved by the full largest change";
    let (values, notes) = reported(summary_of(3.0, 0.1).await);
    assert_eq!(values["Size of a cell"], 3.0);
    assert!(values[share] < 1.0, "{values:?}");
    assert!(notes.len() == 1 && notes[0].contains("cells up to 2 m"));

    let (values, notes) = reported(summary_of(2.0, 1.0).await);
    let original = first_band(&directory.path().join("hills.tif"));
    let smoothed = first_band(&output);
    let heights = smoothed.data().iter().zip(original.data());
    let at_the_limit = heights.filter(|(after, before)| (*after - *before).abs() > 0.499);
    let expected = 100.0 * at_the_limit.count() as f64 / (side * side) as f64;
    assert!(expected > 5.0 && (values[share] - expected).abs() < 1e-9);
    assert!(notes.len() == 1 && notes[0].starts_with("Many heights moved"));
}

#[test]
fn smoothing_counts_the_time_and_the_memory_of_its_window() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("large.tif");
    write_utm_dem(&path, 1100, |column, _| column as f64);
    let source = opened(&path);
    let smoothing = || json!({ "kind": "smooth_terrain" });
    let slope = || json!({ "kind": "slope" });
    let more = memory_of(&source, smoothing()) - memory_of(&source, slope());
    assert!(more > 50 * 512 * 512, "{more}");
    let time_of = |op: Value| estimated_time(&source, &request(op));
    assert!(time_of(smoothing()) > 2 * time_of(slope()));
}

#[test]
fn memory_grows_with_the_cells_read_around_a_chunk() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("large.tif");
    write_utm_dem(&path, 1100, |column, _| column as f64);
    let source = opened(&path);
    let landforms = |search: f64| json!({ "kind": "geomorphon", "search_metres": search });
    // a chunk of 512 cells with 400 cells on each side is wider than the raster
    let further_cells = 1100 * 1100 - 532 * 532;
    let more = memory_of(&source, landforms(4000.0)) - memory_of(&source, landforms(100.0));
    assert!(more > 8 * further_cells, "{more}");
}

#[tokio::test]
async fn a_distance_ends_at_its_longest_and_a_mask_empties_cells_of_a_photo() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("result.tif");
    let distance = json!({
        "kind": "proximity", "values": [{ "value": 3 }], "maximum_distance": 100,
    });
    let source = classes(directory.path(), SampleFormat::U8);
    let distances = written(&source, &request(distance), &output).await;
    let valid = distances.data().iter().filter(|d| d.is_finite());
    let (count, farthest) = valid.fold((0, 0.0f64), |(count, farthest), distance| {
        (count + 1, farthest.max(*distance))
    });
    assert!(count > 1000 && count < SIDE * SIDE, "{count}");
    // metres, on cells of 10
    assert_eq!(farthest, 100.0);
    let outside = distances.data().iter().filter(|d| **d > 0.0);
    assert_eq!(outside.copied().fold(f64::INFINITY, f64::min), 10.0);

    let path = directory.path().join("photo.tif");
    let mut greys = vec![7.0; SIDE * SIDE];
    greys[..SIDE].fill(9.0);
    let grey = Raster::from_vec(SIDE, SIDE, greys, 10.0, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(UTM_32.epsg),
        pixel_width: UTM_32.cell_size,
        pixel_height: UTM_32.cell_size,
        origin_x: UTM_32.origin.0,
        origin_y: UTM_32.origin.1,
        overview_levels: 0,
        format: SampleFormat::U8,
        nodata: None,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![grey]).unwrap();
    let mut file = std::fs::File::create(&path).unwrap();
    write_cog_bands(&bands, &params, &mut file).unwrap();
    let mask = json!({ "kind": "mask", "band": 0, "valid_values": [{ "value": 9 }] });
    let kept = written(&opened(&path), &request(mask), &output).await;
    assert_eq!(kept.data().iter().filter(|v| v.is_finite()).count(), SIDE);
}

fn reported(summary: RasterOpSummary) -> (HashMap<String, f64>, Vec<String>) {
    let RasterOpSummary::Report { values, notes, .. } = summary else {
        panic!("{summary:?}");
    };
    let values = values.into_iter().map(|row| (row.name, row.value));
    (values.collect(), notes)
}

fn assert_reported(values: &HashMap<String, f64>, expected: &[(&str, f64)]) {
    for (name, expected) in expected {
        let value = values[*name];
        assert!((value / expected - 1.0).abs() < 1e-5, "{name}: {value}");
    }
}

// a channel in column 150 that falls 0.5 m a row to the south, between sides that rise 2 m a column
fn channel_dem(directory: &Path) -> Arc<dyn Source> {
    utm_dem(directory, |column, row| {
        1000.0 - 0.5 * row as f64 + 2.0 * column.abs_diff(150) as f64
    })
}

#[tokio::test]
async fn a_basin_report_has_the_numbers_of_a_channel_worked_out_by_hand() {
    let directory = tempfile::tempdir().unwrap();
    let dem = channel_dem(directory.path());
    let output = directory.path().join("basin.geojson");
    let report = request(json!({
        "kind": "basin_report",
        "outlet": cell_of_utm_32(153.0, 200.0),
        "threshold": 50_000,
        "storm_depth_mm": 101.6,
        "curve_number": 80,
    }));
    let (values, notes) = reported(summarised(&dem, &report, &output).await);
    // 201 rows of 300 cells of 100 m2, a path of 150 cells down the side and 200 along the channel
    let square_metres = 201.0 * 300.0 * 100.0;
    let slope_of_a_side = 0.2f64.hypot(0.05);
    let mean_slope = (297.0 * slope_of_a_side + 0.05) / 298.0;
    // 4 inches of rain on curve number 80 leave 3.5^2 / 6 inches
    let runoff_mm = 12.25 / 6.0 * 25.4;
    let path_slope = 400.0 / 3500.0;
    let kirpich = 0.0195 * 3500f64.powf(0.77) * f64::powf(path_slope, -0.385);
    assert_reported(
        &values,
        &[
            ("Area", square_metres),
            ("Longest flow path", 3500.0),
            ("Slope of the longest flow path", 100.0 * path_slope),
            ("Mean slope", 100.0 * mean_slope),
            ("From the point to the outlet", 30.0),
            ("Height with 0 % of the area above", 1300.0),
            ("Height with 100 % of the area above", 900.0),
            ("Time of concentration, Kirpich 1940", kirpich),
            ("Runoff depth", runoff_mm),
            ("Runoff volume", runoff_mm / 1000.0 * square_metres),
        ],
    );
    assert!(notes[0].contains("reaches the edge"), "{notes:?}");

    let written: Value = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
    let [basin, path] = written["features"].as_array().unwrap().as_slice() else {
        panic!("{written}");
    };
    assert_eq!(basin["properties"]["square_metres"], square_metres);
    let end = path["geometry"]["coordinates"].as_array().unwrap().last();
    let outlet = cell_of_utm_32(150.0, 200.0);
    for (axis, expected) in outlet.iter().enumerate() {
        let coordinate = end.unwrap()[axis].as_f64().unwrap();
        assert!((coordinate - expected).abs() < 1e-6, "{end:?} {outlet:?}");
    }
}

#[tokio::test]
async fn a_basin_report_needs_a_stream_near_its_point_and_both_numbers_of_a_storm() {
    let directory = tempfile::tempdir().unwrap();
    let dem = channel_dem(directory.path());
    let on_the_side = |further: Value| {
        let mut op = json!({
            "kind": "basin_report",
            "outlet": cell_of_utm_32(170.0, 200.0),
            "threshold": 50_000,
        });
        op.as_object_mut()
            .unwrap()
            .extend(further.as_object().unwrap().clone());
        request(op)
    };
    let output = directory.path().join("basin.geojson");
    let run = RasterOpRun::open(Arc::clone(&dem), &on_the_side(json!({})), PLENTY)
        .map_err(|refusal| refusal.to_string())
        .unwrap();
    let error = run.write(&output).await.unwrap_err();
    assert!(error.contains("no stream is within 100 m"), "{error}");
    let (values, _) =
        reported(summarised(&dem, &on_the_side(json!({ "snap_metres": 210 })), &output).await);
    assert_reported(&values, &[("From the point to the outlet", 200.0)]);
    assert!(!values.contains_key("Runoff volume"));
    let half_a_storm = refusal(&dem, &on_the_side(json!({ "storm_depth_mm": 50 })));
    assert!(half_a_storm.contains("curve number"), "{half_a_storm}");
}

#[tokio::test]
async fn a_layer_with_a_basin_report_has_the_basin_of_the_op() {
    let directory = tempfile::tempdir().unwrap();
    let dem = channel_dem(directory.path());
    let outlet = cell_of_utm_32(150.0, 200.0);
    let report = json!({ "kind": "basin_report", "outlet": outlet, "threshold": 50_000 });
    let of_op = directory.path().join("op.geojson");
    summarised(&dem, &request(report), &of_op).await;
    let (x, y) = UTM_32.origin;
    let side = SIDE as f64 * UTM_32.cell_size;
    let edges = [x, y - side, x + side, y];
    let layers = directory.path().join("layers.toml");
    let text = format!(
        "[[layer]]\nname = \"basin\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = 10.0 }}\n\
         [[layer.op]]\nkind = \"basin_report\"\noutlet = {outlet:?}\nsnap_metres = 0.0\nthreshold = 50000.0\n",
        directory.path().join("plane.tif").display().to_string()
    );
    std::fs::write(&layers, text).unwrap();
    let of_layer = directory.path().join("layer.geojson");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "basin"])
        .args(["--bbox", &edges.map(|edge| edge.to_string()).join(",")])
        .args(["--crs", "EPSG:32632", "--resolution", "10"])
        .args(["-o", of_layer.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let [of_op, of_layer] = [of_op, of_layer].map(|path| -> Value {
        let written: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        written["features"][0]["properties"].clone()
    });
    assert_eq!(of_op["square_metres"], 201.0 * 300.0 * 100.0);
    assert_eq!(of_layer["height_curve"], of_op["height_curve"]);
    assert_eq!(of_layer["flow_path_metres"], of_op["flow_path_metres"]);
}

#[tokio::test]
async fn a_horizon_report_has_the_height_and_the_sun_of_a_wall_worked_out_by_hand() {
    let directory = tempfile::tempdir().unwrap();
    // a wall 100 m high from side to side, 50 rows or 500 m south of row 150
    // terrano's sunbeam takes one height for each row or column, so a wall one cell thick has notches where it is oblique
    let dem = utm_dem(directory.path(), |_, row| match row {
        200 | 201 => 100.0,
        _ => 0.0,
    });
    let output = directory.path().join("horizon.geojson");
    let on = |month: u8| {
        request(json!({
            "kind": "horizon_report",
            "point": cell_of_utm_32(150.0, 150.0),
            "month": month,
        }))
    };
    let (values, notes) = reported(summarised(&dem, &on(6), &output).await);
    let degrees = |rise: f64| rise.atan().to_degrees();
    // the grid is 1 degree off true north there, which moves a horizon at 45 degrees to the wall by 0.14
    for (direction, expected, limit) in [
        ("south", degrees(100.0 / 500.0), 0.03),
        ("south-east", degrees(100.0 / 500.0 / 2f64.sqrt()), 0.2),
        ("north", 0.0, 0.03),
    ] {
        let found = values[&format!("Horizon in the {direction}")];
        assert!((found - expected).abs() < limit, "{direction}: {found}");
    }
    // the june sun stands 66 degrees high in the south, and rises and sets north of east and west
    let june = [
        values["Sun on 2026-06-21"],
        values["Sun on 2026-06-21 with a level horizon"],
    ];
    assert!((june[0] - june[1]).abs() < 0.01 && (june[0] - 15.6).abs() < 0.2);
    let months: f64 = [
        "January", "February", "March", "April", "May", "June", "July", "August",
    ]
    .iter()
    .chain(&["September", "October", "November", "December"])
    .map(|month| values[&format!("Sun in {month}")])
    .sum();
    assert!((months / values["Sun in 2026"] - 1.0).abs() < 1e-9);
    // a level horizon has the sun half of the year, 4380 h, and some more since the summer is longer than the winter
    let level = values["Sun in 2026 with a level horizon"];
    assert!((4380.0..4420.0).contains(&level), "{level}");

    // the sun clears the wall where it rises 0.2 m for each metre toward the south, 45.54 degrees from noon
    let (sun, december) = reported(summarised(&dem, &on(12), &output).await);
    let hours = sun["Sun on 2026-12-21"];
    assert!((hours - 6.07).abs() < 0.06, "{hours}");
    assert!(december[0].starts_with("On 2026-12-21 the sun reaches the point from 2026-12-21 0"));
    // the wall is 99.98 m above the point, and over a level horizon that hides at sqrt(2 * 6371 km * 100 m)
    let reach = values["How far from the point the heights should reach"];
    assert!((reach - 35_696.0).abs() < 10.0, "{reach}");
    assert!((values["From the point to the end of the heights"] - 1490.0).abs() < 11.0);
    assert!(notes[1].contains("reaches 35.7 km"), "{notes:?}");

    let written: Value = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
    let [point] = written["features"].as_array().unwrap().as_slice() else {
        panic!("{written}");
    };
    assert_eq!(point["geometry"]["type"], "Point");
    let heights = point["properties"]["horizon_degrees"].as_array().unwrap();
    assert_eq!(heights.len(), 360);
    assert_eq!(heights[180], values["Horizon in the south"]);
}

#[tokio::test]
async fn a_wall_on_high_ground_takes_its_part_of_a_month_and_closes_the_directions_it_fills() {
    let directory = tempfile::tempdir().unwrap();
    // a wall 40 m high from side to side, 200 m south of the point
    let dem = utm_dem(directory.path(), |_, row| match row {
        170 | 171 => 1040.0,
        _ => 1000.0,
    });
    let output = directory.path().join("horizon.geojson");
    let report = request(json!({
        "kind": "horizon_report",
        "point": cell_of_utm_32(150.0, 150.0),
        "year": 2028,
        "month": 12,
    }));
    let (values, notes) = reported(summarised(&dem, &report, &output).await);
    // the wall rises 0.2 m a metre, 11.31 degrees, and hides the winter sun as the horizon that much further north does:
    // the sum of 2 acos(-tan declination tan(46.94 + 11.31)) / 15 over the days, with the declinations of meeus chapter 25
    // the 29 days of february 2028 have 9 hours more than the 28 of 2026
    for (month, expected) in [("February", 265.4), ("December", 192.6)] {
        let found = values[&format!("Sun in {month}")];
        assert!((found / expected - 1.0).abs() < 0.01, "{month}: {found}");
    }
    let written: Value = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
    let point = &written["features"][0]["properties"];
    let level = point["sun_hours_by_month_above_level_horizon"][11].as_f64();
    assert!((level.unwrap() / 260.1 - 1.0).abs() < 0.01, "{level:?}");

    // the wall fills 82.4 degrees on each side of south before the raster ends 1490 m east and west
    let open = point["open_directions"].as_u64().unwrap();
    assert!((192..=198).contains(&open), "{open}");
    assert!(notes[1].contains(&format!("In {open} of 360 directions")));

    let highest = |name: &&String| name.starts_with("Highest horizon");
    let highest = values.keys().find(highest).unwrap();
    assert!((values[highest] - 11.31).abs() < 0.03, "{highest}");
    // square to the wall, on a grid turned by 1 degree
    let azimuth: String = highest.chars().filter(char::is_ascii_digit).collect();
    assert!((177..=183).contains(&azimuth.parse().unwrap()), "{highest}");
    assert!(notes[0].ends_with("in UTC."), "{notes:?}");
}

#[tokio::test]
async fn a_closed_horizon_still_advises_an_area_with_the_higher_mountains() {
    let directory = tempfile::tempdir().unwrap();
    let dem = utm_dem(directory.path(), |column, row| {
        let cells = (column as f64 - 150.0).hypot(row as f64 - 150.0);
        if (50.0..56.0).contains(&cells) {
            100.0
        } else {
            0.0
        }
    });
    let output = directory.path().join("horizon.geojson");
    let point = cell_of_utm_32(150.0, 150.0);
    let report = request(json!({ "kind": "horizon_report", "point": point }));
    let (values, notes) = reported(summarised(&dem, &report, &output).await);
    assert!(!values.contains_key("How far from the point the heights should reach"));
    let advice = "If there are higher mountains around, choose an area that has them in it.";
    assert!(notes[1].ends_with(advice), "{notes:?}");
}

#[test]
fn the_time_of_a_period_grows_with_its_days_up_to_the_most_suns() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem(directory.path(), &UTM_32);
    let estimated = |op: Value| {
        let request = RasterOpRequest {
            cell_size_metres: Some(1.0),
            ..request(op)
        };
        estimated_time(&source, &request).as_secs_f64()
    };
    let until = |last_year: u16, last_month: u8, last_day: u8| {
        estimated(json!({
            "kind": "solar_energy_of_period",
            "first_month": 6,
            "first_day": 21,
            "last_year": last_year,
            "last_month": last_month,
            "last_day": last_day,
        }))
    };
    let one_day = estimated(json!({ "kind": "solar_energy", "month": 6, "day": 21 }));
    assert!((until(2026, 6, 21) / one_day - 1.0).abs() < 0.02);
    let of_a_week = until(2026, 6, 27) / one_day;
    assert!((5.0..7.1).contains(&of_a_week), "{of_a_week}");
    // the days of a year are shorter on average than those of june
    let of_a_year = until(2027, 6, 20) / one_day;
    assert!((8.0..13.1).contains(&of_a_year), "{of_a_year}");
}

#[tokio::test]
async fn a_horizon_report_needs_a_point_with_heights_around_it() {
    let directory = tempfile::tempdir().unwrap();
    let dem = utm_dem(directory.path(), |column, _| match column {
        100 => f64::NAN,
        _ => 0.0,
    });
    let output = directory.path().join("horizon.geojson");
    let at = |column: f64| {
        let point = cell_of_utm_32(column, 150.0);
        request(json!({ "kind": "horizon_report", "point": point }))
    };
    for column in [0.0, 99.0, 100.0] {
        let run = RasterOpRun::open(Arc::clone(&dem), &at(column), PLENTY)
            .map_err(|refusal| refusal.to_string())
            .unwrap();
        let error = run.write(&output).await.unwrap_err();
        assert!(error.contains("no height"), "{column}: {error}");
    }
    assert!(refusal(&dem, &at(-20.0)).contains("outside the area"));
    let (values, notes) = reported(summarised(&dem, &at(50.0), &output).await);
    assert!((values["Sun in 2026"] - values["Sun in 2026 with a level horizon"]).abs() < 0.5);
    assert!(
        notes
            .iter()
            .any(|note| note.contains("a gap hides nothing"))
    );
}

#[tokio::test]
async fn a_layer_with_a_horizon_report_has_the_numbers_of_the_op() {
    let directory = tempfile::tempdir().unwrap();
    let dem = channel_dem(directory.path());
    let point = cell_of_utm_32(140.0, 200.0);
    let of_op = directory.path().join("op.geojson");
    let report = request(json!({ "kind": "horizon_report", "point": point, "month": 12 }));
    summarised(&dem, &report, &of_op).await;
    let (x, y) = UTM_32.origin;
    let side = SIDE as f64 * UTM_32.cell_size;
    let edges = [x, y - side, x + side, y];
    let layers = directory.path().join("layers.toml");
    let text = format!(
        "[[layer]]\nname = \"horizon\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = 10.0 }}\n\
         [[layer.op]]\nkind = \"horizon_report\"\npoint = {point:?}\ndate = \"2026-12-21\"\n",
        directory.path().join("plane.tif").display().to_string()
    );
    std::fs::write(&layers, text).unwrap();
    let of_layer = directory.path().join("layer.geojson");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "horizon"])
        .args(["--bbox", &edges.map(|edge| edge.to_string()).join(",")])
        .args(["--crs", "EPSG:32632", "--resolution", "10"])
        .args(["-o", of_layer.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let [of_op, of_layer] = [of_op, of_layer].map(|path| -> Value {
        let written: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        written["features"][0]["properties"].clone()
    });
    // the sides of the channel rise 2 m a column of 10 m
    let west = of_op["horizon_degrees"][270].as_f64().unwrap();
    assert!((west - 0.2f64.atan().to_degrees()).abs() < 0.2, "{west}");
    assert_eq!(of_layer["sun_periods"], of_op["sun_periods"]);
    assert_eq!(of_layer["horizon_degrees"], of_op["horizon_degrees"]);
}

#[tokio::test]
async fn the_energy_of_a_period_is_that_of_its_days() {
    let directory = tempfile::tempdir().unwrap();
    let dem = channel_dem(directory.path());
    let output = directory.path().join("energy.tif");
    let period = RasterOpRequest {
        cell_size_metres: Some(50.0),
        ..request(json!({
            "kind": "solar_energy_of_period",
            "first_month": 3,
            "first_day": 30,
            "last_month": 4,
            "last_day": 2,
        }))
    };
    let of_period = written(&dem, &period, &output).await;
    let mut kilowatt_hours = 0.0;
    for (month, day) in [(3, 30), (3, 31), (4, 1), (4, 2)] {
        let of_day = RasterOpRequest {
            op: json!({ "kind": "solar_energy", "month": month, "day": day }),
            ..period.clone()
        };
        let energy = written(&dem, &of_day, &output).await;
        kilowatt_hours += energy.get(30, 20).unwrap() / 1000.0;
    }
    let found = of_period.get(30, 20).unwrap();
    assert!((found / kilowatt_hours - 1.0).abs() < 1e-6, "{found}");
    assert!((15.0..40.0).contains(&found), "{found}");
}

fn world_cover(directory: &Path) -> Arc<dyn Source> {
    let path = directory.join("cover.tif");
    // cropland, water and wetland in columns of 150, 90 and 60 cells
    write_class_raster(&path, SIDE, SampleFormat::U8, |column, _| match column {
        0..150 => 40.0,
        150..240 => 80.0,
        _ => 90.0,
    });
    Arc::new(CogSrc::open_file(&path, ValueKind::Categorical, None).unwrap())
}

#[tokio::test]
async fn runoff_from_land_cover_counts_the_classes_with_a_curve_number() {
    let directory = tempfile::tempdir().unwrap();
    let cover = world_cover(directory.path());
    let output = directory.path().join("runoff.tif");
    let storm =
        json!({ "kind": "curve_number_runoff", "storm_depth_mm": 101.6, "soil_group": "B" });
    let (values, notes) = reported(summarised(&cover, &request(storm.clone()), &output).await);
    // 4 inches of rain, cropland on soil b has 78 and water 98
    let depth_mm = |curve_number: f64| {
        let retention = 1000.0 / curve_number - 10.0;
        (4.0f64 - 0.2 * retention).powi(2) / (4.0 + 0.8 * retention) * 25.4
    };
    let column = 300.0 * 100.0;
    let cubic_metres = column * (150.0 * depth_mm(78.0) + 90.0 * depth_mm(98.0)) / 1000.0;
    assert_reported(
        &values,
        &[
            ("Area with a curve number", 240.0 * column),
            ("Area without a curve number", 60.0 * column),
            ("Mean curve number", (150.0 * 78.0 + 90.0 * 98.0) / 240.0),
            ("Runoff volume", cubic_metres),
        ],
    );
    assert_eq!(notes.len(), 1);
    let depths = first_band(&output);
    assert!((depths.get(10, 10).unwrap() - depth_mm(78.0)).abs() < 1e-9);
    assert!(depths.get(10, 280).unwrap().is_nan());

    let mut own = storm.clone();
    own["curve_numbers"] = json!([{ "class": 90, "a": 50, "b": 100, "c": 100, "d": 100 }]);
    let (values, _) = reported(summarised(&cover, &request(own), &output).await);
    let on_wetland = [
        ("Area with a curve number", 60.0 * column),
        ("Mean runoff depth", 101.6),
    ];
    assert_reported(&values, &on_wetland);

    let other_classes = classes(directory.path(), SampleFormat::U8);
    let run = RasterOpRun::open(other_classes, &request(storm.clone()), PLENTY)
        .map_err(|refusal| refusal.to_string())
        .unwrap();
    let error = run.write(&output).await.unwrap_err();
    assert!(error.contains("ESA WorldCover"), "{error}");

    let mut twice = storm;
    let row = json!({ "class": 40, "a": 50, "b": 60, "c": 70, "d": 80 });
    twice["curve_numbers"] = json!([row, row]);
    assert!(refusal(&cover, &request(twice)).contains("twice"));
}

#[tokio::test]
async fn roughness_from_land_cover_has_chows_values() {
    let directory = tempfile::tempdir().unwrap();
    let cover = world_cover(directory.path());
    let op = request(json!({ "kind": "manning_roughness" }));
    let raster = written(&cover, &op, &directory.path().join("roughness.tif")).await;
    assert_eq!(raster.get(5, 5), Some(0.035));
    assert_eq!(raster.get(5, 200), Some(0.03));
    assert!(raster.get(5, 299).unwrap().is_nan());
}

#[tokio::test]
async fn a_trend_takes_the_bands_by_date_and_is_shown_where_it_is_significant() {
    let directory = tempfile::tempdir().unwrap();
    let source = dem_with_bands(directory.path(), 5);
    let path = directory.path().join("trend.tif");
    // the bands rise by 1 m each, and their dates by 2 years
    let rising = request(json!({ "kind": "trend", "dates": "2010, 2012, 2014, 2016, 2018" }));
    let summary = summarised(&source, &rising, &path).await;
    let RasterOpSummary::Values {
        bands,
        shown: Some(shown),
    } = summary
    else {
        panic!("{summary:?}");
    };
    // 2 of the 120 orders of five values rise or fall throughout
    for (band, expected) in bands.iter().zip([0.5, 0.5, 2.0 / 120.0]) {
        let band = band.unwrap();
        assert!((band.lowest - expected).abs() < 1e-4, "{band:?}");
        assert!((band.highest - expected).abs() < 1e-4, "{band:?}");
    }
    assert_eq!(shown.band_names.len(), 3);

    // in the order of these dates the heights are 4, 1, 2, 3 and 0, which has no significant trend
    let mixed = request(json!({ "kind": "trend", "dates": "2018, 2012, 2014, 2016, 2010" }));
    let summary = summarised(&source, &mixed, &path).await;
    let RasterOpSummary::Values { bands, .. } = summary else {
        panic!("{summary:?}");
    };
    assert_eq!(bands[0], None);
    assert!(bands[2].unwrap().lowest > 0.05);
}

#[test]
fn the_memory_of_a_trend_grows_with_the_dates_and_not_more_than_with_bands_that_are_kept() {
    let directory = tempfile::tempdir().unwrap();
    let with_dates = |bands: usize| {
        let layout = Layout { bands, ..ONE_BAND };
        let source = laid_out_dem(directory.path(), &UTM_32, &layout);
        let dates: Vec<String> = (0..bands).map(|year| (2001 + year).to_string()).collect();
        let trend = json!({ "kind": "trend", "dates": dates.join(",") });
        let focal = json!({ "kind": "focal" });
        (memory_of(&source, trend), memory_of(&source, focal))
    };
    let (of_ten, _) = with_dates(10);
    let (of_twenty, of_twenty_kept) = with_dates(20);
    assert!(of_twenty as f64 > 1.5 * of_ten as f64);
    assert!(of_twenty <= of_twenty_kept);
}
