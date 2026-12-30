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
use geoplumb_server::raster_op::{
    OpRasters, OtherSource, RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpRun,
    RasterOpSummary,
};
use geoplumb_server::{Layer, router};
use projicio_core::{Coord3d, Transform};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CellSpacing, ClassFuel, CogParams, CogReader, FireWeather, FuelMoisture,
    GeoKeyDirectory, Raster, SampleFormat, fire_spread, write_cog_bands,
};
use tower::ServiceExt;

const COLUMNS: usize = 120;
const ROWS: usize = 80;
const CELL: f64 = 30.0;
const WEST: f64 = 400_020.0;
const NORTH: f64 = 5_200_020.0;
const GRASSLAND: f64 = 30.0;
const LAKE: f64 = 80.0;
const LAKE_COLUMNS: std::ops::Range<usize> = 100..110;
const ALMOST_FASTEST: &str = "Rate not exceeded on 99 % of the area that burns";
const PLENTY: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};

fn write_raster(path: &Path, west: f64, value: impl Fn(usize) -> f64) {
    let cells = (0..COLUMNS * ROWS).map(|index| value(index % COLUMNS));
    let raster = Raster::from_vec(COLUMNS, ROWS, cells.collect(), CELL, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: west,
        origin_y: NORTH,
        pixel_width: CELL,
        pixel_height: CELL,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

struct Site {
    directory: tempfile::TempDir,
}

impl Site {
    // level grassland with a lake across it
    fn new() -> Site {
        Site::with_cover(WEST, |column| match LAKE_COLUMNS.contains(&column) {
            true => LAKE,
            false => GRASSLAND,
        })
    }

    fn with_cover(west: f64, class: impl Fn(usize) -> f64) -> Site {
        let directory = tempfile::tempdir().unwrap();
        write_raster(&directory.path().join("dem.tif"), WEST, |_| 500.0);
        write_raster(&directory.path().join("cover.tif"), west, class);
        Site { directory }
    }

    async fn error(&self, op: &Value) -> String {
        let run = self.open(op, PLENTY).map_err(|e| e.to_string()).unwrap();
        let output = self.directory.path().join("refused");
        run.write(&output).await.unwrap_err()
    }

    fn source(&self, name: &str, kind: ValueKind) -> Arc<dyn Source> {
        let path = self.directory.path().join(name);
        Arc::new(CogSrc::open_file(&path, kind, None).unwrap())
    }

    fn open(&self, op: &Value, limits: RasterOpLimits) -> Result<RasterOpRun, RasterOpRefusal> {
        let cover = OtherSource {
            source: self.source("cover.tif", ValueKind::Categorical),
            metres_per_height_unit: None,
        };
        let others = HashMap::from([("cover".to_string(), cover)]);
        let dem = self.source("dem.tif", ValueKind::Continuous);
        let request = RasterOpRequest {
            op: op.clone(),
            region: None,
            cell_size_metres: None,
            metres_per_height_unit: None,
        };
        RasterOpRun::open(OpRasters::new(dem, others), &request, limits)
    }

    fn refusal(&self, op: &Value) -> String {
        match self.open(op, PLENTY) {
            Ok(_) => panic!("{op} was not refused"),
            Err(refusal) => refusal.to_string(),
        }
    }

    async fn report(&self, op: &Value, output: &Path) -> (HashMap<String, f64>, String) {
        let run = self.open(op, PLENTY).map_err(|e| e.to_string()).unwrap();
        let RasterOpSummary::Report { values, notes, .. } = run.write(output).await.unwrap() else {
            panic!("{op} has no report");
        };
        let values = values.into_iter().map(|row| (row.name, row.value));
        (values.collect(), notes.join(" "))
    }
}

fn cell(column: f64, row: f64) -> [f64; 2] {
    let to_lonlat = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let x = WEST + (column + 0.5) * CELL;
    let y = NORTH - (row + 0.5) * CELL;
    let point = to_lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap();
    [point.x, point.y]
}

// five miles an hour at the flames of short grass with 3 percent moisture
fn grass_fire(kind: &str, further: Value) -> Value {
    let mut op = json!({
        "kind": kind,
        "fuel": "cover",
        "fuel_models": [{ "class": GRASSLAND, "fuel_model": 1 }],
        "wind_kmh": 8.04672,
        "wind_from": 270,
        "wind_at_flames_percent": 100,
        "dead_moisture_percent": 3,
    });
    let further = further.as_object().unwrap().clone();
    op.as_object_mut().unwrap().extend(further);
    op
}

fn raster(path: &Path, band: usize) -> Raster {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let window = reader.read_window_bands(0, 0, 0, COLUMNS, ROWS).unwrap();
    window.bands()[band].clone()
}

#[tokio::test]
async fn a_fire_in_short_grass_has_the_rate_rothermel_prints() {
    let site = Site::new();
    let output = site.directory.path().join("rate.tif");
    let (values, notes) = site
        .report(&grass_fire("fire_spread_rate", json!({})), &output)
        .await;
    // exercise 14 on page 58 of int-gtr-143, 119 chains of 66 feet an hour
    let metres_per_minute = 119.0 * 66.0 * 0.3048 / 60.0;
    let rate = raster(&output, 0).get(40, 40).unwrap();
    assert!((rate / metres_per_minute - 1.0).abs() < 0.005, "{rate}");
    assert!((raster(&output, 1).get(40, 40).unwrap() - 90.0).abs() < 1e-9);
    assert!((values[ALMOST_FASTEST] / rate - 1.0).abs() < 1e-3);
    let lake_square_metres = 10.0 * ROWS as f64 * CELL * CELL;
    for name in ["Area that stops the fire", "Class 80, without a fuel model"] {
        assert!(
            (values[name] / lake_square_metres - 1.0).abs() < 1e-9,
            "{name}"
        );
    }
    assert!(notes.contains("stops the fire"), "{notes}");
    assert!(notes.contains("One share of the wind"), "{notes}");
    // without the border and the lake
    let square_metres = (78 * (118 - 10)) as f64 * CELL * CELL;
    assert!((values["Area with fuel"] / square_metres - 1.0).abs() < 1e-9);
    assert!(
        notes.contains("planning") && notes.contains("tree crowns"),
        "{notes}"
    );
    assert!(!notes.contains("open ground"), "{notes}");

    // 30 percent of the wind at 10 m reaches the flames of open grass a foot deep, less than all
    let mut open_ground = grass_fire("fire_spread_rate", json!({}));
    let settings = open_ground.as_object_mut().unwrap();
    settings.remove("wind_at_flames_percent");
    let (values, notes) = site.report(&open_ground, &output).await;
    assert!(values[ALMOST_FASTEST] < 0.3 * rate, "{values:?}");
    assert!(notes.contains("open ground"), "{notes}");
}

#[tokio::test]
async fn hours_and_way_of_a_fire_are_those_of_its_layers() {
    let site = Site::new();
    let start = json!({ "starts": [cell(20.0, 40.0)], "hours": 1.0 });
    let arrival = grass_fire("fire_arrival_time", start);
    let hours_file = site.directory.path().join("hours.tif");
    let (values, notes) = site.report(&arrival, &hours_file).await;
    let hours = raster(&hours_file, 0);
    // 60 cells at the 40.02 m a minute of short grass
    let at_60_cells = 60.0 * CELL / 40.02 / 60.0;
    let found = hours.get(40, 80).unwrap();
    assert!((found / at_60_cells - 1.0).abs() < 1e-3, "{found}");
    assert_eq!(hours.get(40, 20), Some(0.0));
    assert!(hours.get(40, 105).unwrap().is_nan());
    let burnt = hours.data().iter().filter(|hours| !hours.is_nan()).count();
    let square_metres = burnt as f64 * CELL * CELL;
    assert!((values["Burnt area"] / square_metres - 1.0).abs() < 1e-9);
    assert!(
        values["Last arrival"] <= 1.0 && !notes.contains("edge"),
        "{notes}"
    );

    let ends = json!({ "starts": [cell(20.0, 40.0)], "destination": cell(80.0, 40.0) });
    let path = grass_fire("fire_path", ends);
    let path_file = site.directory.path().join("path.geojson");
    let (values, notes) = site.report(&path, &path_file).await;
    assert!(!notes.contains("reaches the edge"), "{notes}");
    assert!((values["Time until the fire is there"] / found - 1.0).abs() < 1e-6);
    assert!((values["Length of the way"] / (60.0 * CELL) - 1.0).abs() < 1e-9);

    let layers = site.directory.path().join("layers.toml");
    std::fs::write(&layers, layer_file(&site, cell(20.0, 40.0))).unwrap();
    let of_layer = site.directory.path().join("layer.tif");
    let east = WEST + COLUMNS as f64 * CELL;
    let south = NORTH - ROWS as f64 * CELL;
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "hours"])
        .args(["--bbox", &format!("{WEST},{south},{east},{NORTH}")])
        .args(["--crs", "EPSG:32632", "--resolution", "30"])
        .args(["-o", of_layer.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let same = raster(&of_layer, 0);
    assert_eq!(format!("{:?}", same.data()), format!("{:?}", hours.data()));
}

fn layer_file(site: &Site, start: [f64; 2]) -> String {
    let path = |name: &str| site.directory.path().join(name).display().to_string();
    let east = WEST + COLUMNS as f64 * CELL;
    let south = NORTH - ROWS as f64 * CELL;
    let mut text = format!(
        "[[layer]]\nname = \"cover\"\n\
         source = {{ kind = \"cog\", path = {:?}, value_kind = \"categorical\" }}\n",
        path("cover.tif")
    );
    let settings = "fuel = \"cover\"\nfuel_models = [{ class = 30, fuel_model = 1 }]\n\
                    wind_kmh = 8.04672\nwind_from = 270\nwind_at_flames_percent = 100\ndead_moisture_percent = 3\n";
    for (name, gray, op) in [
        (
            "hours",
            "gray = { min = 0.0, max = 1.0 }",
            "kind = \"fire_arrival_time\"\nhours = 1.0",
        ),
        (
            "way",
            "",
            "kind = \"fire_path\"\ndestination = [7.7, 46.94]",
        ),
    ] {
        text += &format!(
            "[[layer]]\nname = \"{name}\"\nsource = {{ kind = \"cog\", path = {:?} }}\n{gray}\n\
             work_area = {{ crs = \"EPSG:32632\", region = [{WEST:?}, {south:?}, {east:?}, {NORTH:?}], resolution = 30.0 }}\n\
             [[layer.op]]\n{op}\nstarts = [{start:?}]\n{settings}",
            path("dem.tif")
        );
    }
    text
}

async fn answer(layers: &str, uri: &str) -> (StatusCode, String) {
    let config = Config::parse(layers).unwrap();
    let layers = Layer::build_all(config, 64 << 20, None, None).unwrap();
    let request = Request::builder().uri(uri).body(Body::empty()).unwrap();
    let response = router(layers, None).oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 24).await;
    (status, String::from_utf8_lossy(&body.unwrap()).into_owned())
}

fn hours_tile_at([longitude, latitude]: [f64; 2]) -> String {
    let tiles = f64::from(1 << 13);
    let x = ((longitude + 180.0) / 360.0 * tiles).floor();
    let y =
        ((1.0 - latitude.to_radians().tan().asinh() / std::f64::consts::PI) / 2.0 * tiles).floor();
    format!("/tiles/hours/13/{x}/{y}.tif")
}

#[tokio::test]
async fn a_fire_that_starts_in_a_lake_answers_400_with_the_reason() {
    let site = Site::new();
    let uri = hours_tile_at(cell(20.0, 40.0));
    let (status, _) = answer(&layer_file(&site, cell(20.0, 40.0)), &uri).await;
    assert_eq!(status, StatusCode::OK);
    let (status, reason) = answer(&layer_file(&site, cell(105.0, 40.0)), &uri).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{reason}");
    assert!(reason.contains("does not burn"), "{reason}");
}

#[test]
fn a_missing_start_a_wrong_fuel_model_and_too_little_memory_are_refused() {
    let site = Site::new();
    let nowhere = grass_fire("fire_arrival_time", json!({ "hours": 1.0 }));
    assert!(site.refusal(&nowhere).contains("a point or an area"));
    let start = json!({ "starts": [cell(20.0, 40.0)], "hours": 1.0 });
    let mut wrong_model = grass_fire("fire_arrival_time", start.clone());
    wrong_model["fuel_models"][0]["fuel_model"] = json!(14);
    assert!(site.refusal(&wrong_model).contains("fuel model 14"));
    let mut calm_hurricane = grass_fire("fire_arrival_time", start.clone());
    calm_hurricane["wind_kmh"] = json!(200);
    assert!(site.refusal(&calm_hurricane).contains("the most is 100"));
    let mut misspelt = grass_fire("fire_arrival_time", start.clone());
    misspelt["wind_speed"] = json!(10);
    assert!(site.refusal(&misspelt).contains("no setting wind_speed"));

    let little_memory = RasterOpLimits {
        memory_bytes: 50 << 20,
        ..PLENTY
    };
    let refused = site.open(&grass_fire("fire_arrival_time", start), little_memory);
    assert!(matches!(refused, Err(RasterOpRefusal::TooLarge { .. })));
}

#[tokio::test]
async fn a_fire_starts_from_a_burning_area_and_says_when_it_reaches_the_edge() {
    let site = Site::new();
    let corners = [
        (20.0, 30.0),
        (30.0, 30.0),
        (30.0, 50.0),
        (20.0, 50.0),
        (20.0, 30.0),
    ];
    let ring = corners.map(|(column, row)| cell(column - 0.4, row - 0.4));
    let area = json!({ "burning_area": [[ring]], "hours": 24.0 });
    let output = site.directory.path().join("hours.tif");
    let burning = grass_fire("fire_arrival_time", area);
    let (values, notes) = site.report(&burning, &output).await;
    let hours = raster(&output, 0);
    let at_start = hours.data().iter().filter(|hours| **hours == 0.0).count();
    // 21 rows of 11 cells, of which it touches the outer ones
    assert_eq!(at_start, 231);
    assert!(notes.contains("reaches the edge"), "{notes}");
    assert!(values["Burnt area"] > 231.0 * CELL * CELL);
}

#[tokio::test]
async fn a_fire_beside_any_edge_is_reported_with_its_hours_and_its_way() {
    let site = Site::with_cover(WEST, |_| GRASSLAND);
    let output = site.directory.path().join("result");
    for [column, row] in [[2.0, 40.0], [117.0, 40.0], [60.0, 2.0], [60.0, 77.0]] {
        let settings = json!({ "starts": [cell(column, row)], "hours": 0.1, "wind_kmh": 0 });
        let mut hours = grass_fire("fire_arrival_time", settings);
        let (_, notes) = site.report(&hours, &output).await;
        assert!(!notes.contains("edge"), "{column} {row}: {notes}");
        hours["hours"] = json!(2);
        let (_, notes) = site.report(&hours, &output).await;
        assert!(
            notes.contains("reaches the edge"),
            "{column} {row}: {notes}"
        );
        let ends = json!({
            "starts": [cell(column, row)], "destination": cell(60.0, 40.0), "wind_kmh": 0
        });
        let (_, notes) = site.report(&grass_fire("fire_path", ends), &output).await;
        assert!(
            notes.contains("reaches the edge"),
            "{column} {row}: {notes}"
        );
    }
}

#[tokio::test]
async fn without_a_table_a_map_of_land_cover_is_refused_and_one_of_fuel_models_is_read() {
    let settings = json!({ "starts": [cell(20.0, 40.0)], "hours": 1.0 });
    let path = json!({ "starts": [cell(20.0, 40.0)], "destination": cell(80.0, 40.0) });
    let ops = [
        ("fire_spread_rate", json!({})),
        ("fire_arrival_time", settings),
        ("fire_path", path),
    ];
    let without_table = |(kind, settings): &(&str, Value)| {
        let mut op = grass_fire(kind, settings.clone());
        op.as_object_mut().unwrap().remove("fuel_models");
        op
    };
    // class 10 is a fuel model too, and trees in esa worldcover
    let land_cover = Site::with_cover(WEST, |column| match column {
        0..100 => 10.0,
        100..110 => 40.0,
        _ => LAKE,
    });
    let of_fuel_models = Site::with_cover(WEST, |column| if column < 100 { 1.0 } else { 98.0 });
    for op in ops.iter().map(without_table) {
        let error = land_cover.error(&op).await;
        assert!(error.contains("such as 40, 80"), "{error}");
        assert!(error.contains("Fuel model of each class"), "{error}");

        let output = of_fuel_models.directory.path().join("result");
        let (values, notes) = of_fuel_models.report(&op, &output).await;
        let square_metres = 20.0 * ROWS as f64 * CELL * CELL;
        let of_water = values["Class 98, without a fuel model"];
        assert!((of_water / square_metres - 1.0).abs() < 1e-9, "{of_water}");
        assert!(notes.contains("There is no table"), "{notes}");
    }

    let mut wrong_table = grass_fire("fire_spread_rate", json!({}));
    wrong_table["fuel_models"][0]["class"] = json!(7);
    let error = land_cover.error(&wrong_table).await;
    assert!(
        error.contains("no cell has a class with a fuel model"),
        "{error}"
    );
}

#[tokio::test]
async fn the_class_in_the_middle_of_a_cell_is_its_fuel_and_not_a_mean() {
    // each cell of the heights lies over a strip of grassland and one of rock
    const ROCK: f64 = 60.0;
    let site = Site::with_cover(WEST + 0.3 * CELL, |column| match column % 2 {
        0 => GRASSLAND,
        _ => ROCK,
    });
    let output = site.directory.path().join("rate.tif");
    let (values, _) = site
        .report(&grass_fire("fire_spread_rate", json!({})), &output)
        .await;
    let square_metres = (78 * 118 / 2) as f64 * CELL * CELL;
    assert!((values["Area with fuel"] / square_metres - 1.0).abs() < 1e-9);

    // a layer of classes is not put on the cells of the heights before it is read
    for (column, expected) in [(20.0, StatusCode::OK), (21.0, StatusCode::BAD_REQUEST)] {
        let start = cell(column, 40.0);
        let (status, reason) = answer(&layer_file(&site, start), &hours_tile_at(start)).await;
        assert_eq!(status, expected, "{column}: {reason}");
    }
}

#[tokio::test]
async fn moistures_and_shares_of_the_wind_reach_the_fuel_they_are_for() {
    // TU1 has dead fuel of every thickness, living grass and living shrubs
    let site = Site::new();
    let output = site.directory.path().join("rate.tif");
    let level = Raster::from_vec(3, 3, vec![500.0; 9], CELL, f64::NAN).unwrap();
    let classes = Raster::from_vec(3, 3, vec![GRASSLAND; 9], CELL, f64::NAN).unwrap();
    let expected = |living_grass: f64, living_shrubs: f64, share: Option<f64>| {
        let weather = FireWeather {
            wind_metres_per_second: 5.0,
            wind_from_degrees: 270.0,
            moisture: FuelMoisture {
                dead: [0.06, 0.07, 0.08],
                living_grass,
                living_shrubs,
            },
        };
        let fuel = ClassFuel {
            class: GRASSLAND,
            fuel_model: 161.0,
            share_of_wind_at_flames: share,
        };
        let spacing = CellSpacing { x: CELL, y: CELL };
        let spread = fire_spread(&level, &classes, &[fuel], spacing, &weather).unwrap();
        spread.metres_per_minute.get(1, 1).unwrap()
    };
    let mut op = json!({
        "kind": "fire_spread_rate",
        "fuel": "cover",
        "fuel_models": [{ "class": GRASSLAND, "fuel_model": 161 }],
        "wind_kmh": 18,
        "wind_from": 270,
        "dead_moisture_percent": 6,
    });
    let shares = json!([{ "class": GRASSLAND, "percent": 15 }]);
    for (setting, value, expected) in [
        ("wind_kmh", json!(18), expected(0.6, 0.9, None)),
        (
            "grass_moisture_percent",
            json!(35),
            expected(0.35, 0.9, None),
        ),
        (
            "shrub_moisture_percent",
            json!(120),
            expected(0.35, 1.2, None),
        ),
        (
            "wind_at_flames_percent",
            json!(50),
            expected(0.35, 1.2, Some(0.5)),
        ),
        (
            "wind_at_flames_of_classes",
            shares,
            expected(0.35, 1.2, Some(0.15)),
        ),
    ] {
        op[setting] = value;
        site.report(&op, &output).await;
        let rate = raster(&output, 0).get(40, 40).unwrap();
        assert!(
            (rate / expected - 1.0).abs() < 1e-9,
            "{setting}: {rate} {expected}"
        );
    }
    op["wind_at_flames_of_classes"] = json!([{ "class": LAKE, "percent": 15 }]);
    let refusal = site.refusal(&op);
    assert!(refusal.contains("class 80 has a share of the wind and no fuel model"));
}

#[test]
fn a_fire_layer_is_read_again_as_often_as_its_layer_of_fuel() {
    let site = Site::new();
    let text = layer_file(&site, cell(20.0, 40.0));
    let polled = text.replacen(
        "value_kind = \"categorical\" }",
        "value_kind = \"categorical\", poll_seconds = 60 }",
        1,
    );
    for (text, seconds) in [(text, None), (polled, Some(60))] {
        let config = Config::parse(&text).unwrap();
        let fire = config.layers.iter().find(|layer| layer.name == "hours");
        assert_eq!(fire.unwrap().poll_seconds(&config.layers), seconds);
    }
}
