use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    ClassName, KnownClasses, OpRasters, RasterOpLimits, RasterOpRefusal, RasterOpRequest,
    RasterOpRun, RasterOpSummary,
};
use geoplumb_server::{Layer, config::Config, router};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, Raster, SampleFormat,
    write_cog_bands,
};
use tower::ServiceExt;

const PLENTY: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};
const SIDE: usize = 300;

struct Placed {
    epsg: u16,
    west: f64,
    north: f64,
    cell: f64,
    side: usize,
}

const SITE: Placed = Placed {
    epsg: 32632,
    west: 400_000.0,
    north: 5_200_000.0,
    cell: 10.0,
    side: SIDE,
};

fn write_classes(path: &Path, placed: &Placed, class: fn(usize, usize) -> f64) {
    write_cells(path, placed, SampleFormat::U8, class);
}

fn write_cells(path: &Path, placed: &Placed, format: SampleFormat, class: fn(usize, usize) -> f64) {
    let side = placed.side;
    let cells = (0..side * side).map(|index| class(index % side, index / side));
    let raster = Raster::from_vec(side, side, cells.collect(), placed.cell, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: match placed.epsg {
            4326 => GeoKeyDirectory::geographic(4326),
            code => GeoKeyDirectory::projected(code),
        },
        origin_x: placed.west,
        origin_y: placed.north,
        pixel_width: placed.cell,
        pixel_height: placed.cell,
        overview_levels: 0,
        compression: Compression::Deflate,
        format,
        nodata: None,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn opened(path: &Path) -> Arc<dyn Source> {
    Arc::new(CogSrc::open_file(path, ValueKind::Categorical, None).unwrap())
}

fn request(op: Value) -> RasterOpRequest {
    RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    }
}

struct Report {
    values: HashMap<String, f64>,
    notes: Vec<String>,
    features: Vec<Value>,
}

impl Report {
    async fn of(rasters: impl Into<OpRasters>, op: Value, output: &Path) -> Report {
        let run = RasterOpRun::open(rasters, &request(op), PLENTY)
            .unwrap_or_else(|refusal| panic!("{refusal}"));
        let RasterOpSummary::Report { values, notes, .. } = run.write(output).await.unwrap() else {
            panic!("no report");
        };
        Report {
            values: values
                .into_iter()
                .map(|row| (row.name, row.value))
                .collect(),
            notes,
            features: features(output),
        }
    }

    fn assert_near(&self, expected: &[(&str, f64)]) {
        for (name, expected) in expected {
            let value = self.values.get(*name).unwrap_or_else(|| {
                panic!("no {name} in {:?}", self.values.keys());
            });
            assert!(
                (value - expected).abs() < 1e-9 * expected.abs().max(1.0),
                "{name}: {value}"
            );
        }
    }
}

fn features(path: &Path) -> Vec<Value> {
    let written: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    written["features"].as_array().unwrap().clone()
}

fn landscape(column: usize, row: usize) -> f64 {
    match (column, row) {
        // two woods in fields, beside a lake
        (30..50, 30..50) | (100..110, 30..40) => 1.0,
        (200.., _) => 7.0,
        _ => 4.0,
    }
}

#[tokio::test]
async fn the_report_has_the_numbers_of_a_landscape_worked_out_by_hand() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("classes.tif");
    write_classes(&path, &SITE, landscape);
    let known = KnownClasses {
        names: vec![ClassName {
            value: 1.0,
            name: "woods".to_string(),
        }],
        ..KnownClasses::default()
    };
    let rasters = OpRasters::from(opened(&path)).with_known_classes(known);
    let output = directory.path().join("patches.geojson");
    let report = Report::of(rasters, json!({ "kind": "patches" }), &output).await;

    let square_metres = 9e6;
    // the woods have 120 sides, the lake 300 and the fields both
    let shares = [500.0, 59_500.0, 30_000.0].map(|cells: f64| cells / 90_000.0);
    let shannon: f64 = shares.iter().map(|share| -share * share.ln()).sum();
    let simpson: f64 = 1.0 - shares.iter().map(|share| share * share).sum::<f64>();
    let of_fields = 1120.0 / (4.0 * 59_500f64.sqrt());
    let of_lake = 800.0 / (4.0 * 30_000f64.sqrt());
    report.assert_near(&[
        ("Area with a class", square_metres),
        ("Classes", 3.0),
        ("Shannon diversity", shannon),
        ("Simpson diversity", simpson),
        ("Pielou evenness", shannon / 3f64.ln()),
        ("Whole map: patches", 4.0),
        ("Whole map: patches per km²", 4.0 / 9.0),
        (
            "Whole map: largest patch, share of the map",
            100.0 * shares[1],
        ),
        ("Whole map: mean patch size", square_metres / 4.0),
        ("Whole map: mean shape", (2.0 + of_fields + of_lake) / 4.0),
        ("Whole map: length of edges", 4200.0),
        ("Whole map: edges per hectare", 4200.0 / 900.0),
        (
            "Whole map: mean distance to the nearest patch of the class",
            510.0,
        ),
        ("woods: area", 50_000.0),
        ("woods: share of the map", 100.0 * shares[0]),
        ("woods: patches", 2.0),
        ("woods: patches per km²", 2.0 / 9.0),
        ("woods: largest patch, share of the map", 4.0 / 9.0),
        ("woods: mean patch size", 25_000.0),
        ("woods: standard deviation of patch size", 15_000.0),
        ("woods: mean shape", 1.0),
        ("woods: length of edges", 1200.0),
        (
            "woods: mean distance to the nearest patch of the class",
            510.0,
        ),
        ("Class 4: length of edges", 4200.0),
        ("Class 4: mean shape weighted by area", of_fields),
        ("Class 7: length of edges", 3000.0),
        ("Class 7: edges per hectare", 3000.0 / 900.0),
    ]);
    let lake_distance = "Class 7: mean distance to the nearest patch of the class";
    assert!(!report.values.contains_key(lake_distance));

    let woods = |feature: &&Value| feature["properties"]["name"] == "woods";
    let woods: Vec<&Value> = report.features.iter().filter(woods).collect();
    assert_eq!((report.features.len(), woods.len()), (4, 2));
    assert_eq!(woods[0]["properties"]["square_metres"], 40_000.0);
    assert_eq!(woods[0]["properties"]["perimeter_metres"], 800.0);
    assert_eq!(woods[0]["properties"]["shape_index"], 1.0);
    assert_eq!(woods[0]["properties"]["nearest_metres"], 510.0);
}

#[tokio::test]
async fn small_patches_are_in_the_report_and_not_on_the_map() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("classes.tif");
    write_classes(&path, &SITE, landscape);
    let output = directory.path().join("patches.geojson");
    let larger_than = |square_metres: f64| json!({ "kind": "patches", "smallest_drawn_square_metres": square_metres });
    let all = Report::of(opened(&path), larger_than(5000.0), &output).await;
    let large = Report::of(opened(&path), larger_than(20_000.0), &output).await;
    assert_eq!((all.features.len(), large.features.len()), (4, 3));
    assert_eq!(all.values, large.values);
    assert_eq!(large.notes.len(), all.notes.len() + 1);
    let run = RasterOpRun::open(opened(&path), &request(larger_than(1e9)), PLENTY).ok();
    let error = run.unwrap().write(&output).await.unwrap_err();
    assert!(error.contains("choose a smaller one"), "{error}");
}

#[tokio::test]
async fn a_raster_in_degrees_gets_no_class_at_its_slanted_border_in_utm() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("classes.tif");
    let in_degrees = Placed {
        epsg: 4326,
        west: 6.1,
        north: 47.0,
        cell: 0.0002,
        side: SIDE,
    };
    write_classes(
        &path,
        &in_degrees,
        |column, _| if column < 150 { 5.0 } else { 6.0 },
    );
    let output = directory.path().join("patches.geojson");
    let report = Report::of(opened(&path), json!({ "kind": "patches" }), &output).await;
    report.assert_near(&[("Classes", 2.0), ("Whole map: patches", 2.0)]);
    // 0.06 degrees a side at 46.97 degrees north
    let square_metres = report.values["Area with a class"];
    assert!(
        (square_metres / (6671.0 * 4567.0) - 1.0).abs() < 0.01,
        "{square_metres}"
    );

    // a cell size puts the raster into utm for an op that needs no metres
    let richness = RasterOpRequest {
        cell_size_metres: Some(20.0),
        ..request(json!({ "kind": "class_diversity", "measure": "richness" }))
    };
    let run = RasterOpRun::open(opened(&path), &richness, PLENTY).ok();
    let summary = run.unwrap().write(&output).await.unwrap();
    let RasterOpSummary::Values { bands, .. } = summary else {
        panic!("{summary:?}");
    };
    assert_eq!(bands[0].unwrap().highest, 2.0);
}

fn run_layer(classes: &Path, op: &str, output: &Path) {
    let side = SIDE as f64 * SITE.cell;
    let edges = [SITE.west, SITE.north - side, SITE.west + side, SITE.north];
    let layers = classes.with_file_name("layers.toml");
    let text = format!(
        "[[layer]]\nname = \"result\"\ngray = {{ min = 0.0, max = 6.0 }}\n\
         source = {{ kind = \"cog\", path = {:?}, value_kind = \"categorical\" }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = 10.0 }}\n\
         [[layer.op]]\n{op}\n",
        classes.display().to_string()
    );
    std::fs::write(&layers, text).unwrap();
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "result"])
        .args(["--bbox", &edges.map(|edge| edge.to_string()).join(",")])
        .args(["--crs", "EPSG:32632", "--resolution", "10"])
        .args(["-o", output.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
}

#[tokio::test]
async fn a_layer_with_patches_has_the_features_of_the_op() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("classes.tif");
    write_classes(&path, &SITE, landscape);
    let of_op = directory.path().join("op.geojson");
    Report::of(opened(&path), json!({ "kind": "patches" }), &of_op).await;
    let of_layer = directory.path().join("layer.geojson");
    run_layer(&path, "kind = \"patches\"\nconnectedness = 4", &of_layer);
    let measured = |path: &Path| -> Vec<Value> {
        let features = features(path).into_iter();
        features
            .map(|mut feature| feature["properties"].take())
            .collect()
    };
    assert_eq!(measured(&of_op).len(), 4);
    assert_eq!(measured(&of_layer), measured(&of_op));
}

fn cells(path: &Path) -> Vec<Option<f64>> {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let window = reader.read_window_bands(0, 0, 0, SIDE, SIDE).unwrap();
    let band = &window.bands()[0];
    let value = |value: &f64| (!band.is_nodata(*value)).then_some(*value);
    band.data().iter().map(value).collect()
}

#[tokio::test]
async fn a_layer_has_the_forest_breakup_and_the_diversity_of_the_op() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("classes.tif");
    write_classes(&path, &SITE, landscape);
    let [of_op, of_layer] = ["op.tif", "layer.tif"].map(|name| directory.path().join(name));
    // 5 of the 25 cells around the edge of a wood are fields
    let (field, wood) = (0.2f64, 0.8f64);
    let shannon = -(field * field.ln() + wood * wood.ln());
    let diversity = |measure: &str, in_a_wood: f64, at_its_edge: f64| {
        (
            json!({ "kind": "class_diversity", "measure": measure, "radius": 2 }),
            format!("kind = \"focal\"\nop = \"{measure}\"\nradius = 2"),
            [Some(in_a_wood), Some(at_its_edge), Some(in_a_wood)],
        )
    };
    for (op, layer_op, expected) in [
        (
            json!({ "kind": "forest_fragmentation", "forest_classes": [{ "value": 1 }], "radius": 2 }),
            "kind = \"forest_fragmentation\"\nforest_classes = [1.0]\nradius = 2".to_string(),
            [Some(1.0), Some(3.0), None],
        ),
        diversity("richness", 1.0, 2.0),
        diversity("shannon", 0.0, shannon),
        diversity("simpson", 0.0, 1.0 - field * field - wood * wood),
        diversity("pielou", 0.0, shannon / 2f64.ln()),
    ] {
        let run = RasterOpRun::open(opened(&path), &request(op), PLENTY).ok();
        run.unwrap().write(&of_op).await.unwrap();
        run_layer(&path, &layer_op, &of_layer);
        let found = cells(&of_op);
        // in a wood, at its edge and in the fields
        let places = [(40, 40), (31, 40), (20, 40)];
        for ((column, row), expected) in places.into_iter().zip(expected) {
            let found = found[row * SIDE + column];
            assert_eq!(found.is_some(), expected.is_some(), "{layer_op}");
            let difference = found.unwrap_or_default() - expected.unwrap_or_default();
            assert!(
                difference.abs() < 1e-12,
                "{layer_op} {found:?} {expected:?}"
            );
        }
        assert_eq!(cells(&of_layer), found, "{layer_op}");
    }
}

#[tokio::test]
async fn cells_that_touch_at_a_corner_are_one_patch_when_the_op_is_asked_for_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("classes.tif");
    write_classes(&path, &SITE, |column, row| {
        match (column / 100, row / 100) {
            (across, down) if across == down => 2.0,
            _ => 1.0,
        }
    });
    let output = directory.path().join("patches.geojson");
    for (touching, squares) in [("sides", 3.0), ("sides_and_corners", 1.0)] {
        let op = json!({ "kind": "patches", "connectedness": touching });
        let report = Report::of(opened(&path), op, &output).await;
        report.assert_near(&[("Class 2: patches", squares)]);
    }
}

#[tokio::test]
async fn a_raster_that_is_not_one_of_few_classes_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("patches.geojson");
    type Cells = fn(usize, usize) -> f64;
    let heights: [(Cells, &str); 2] = [
        (|column, _| column as f64, "more than 256 classes"),
        (|_, _| 4.5, "has the value 4.5"),
    ];
    for (height, reason) in heights {
        let path = directory.path().join("heights.tif");
        write_cells(&path, &SITE, SampleFormat::F32, height);
        let run = RasterOpRun::open(
            opened(&path),
            &request(json!({ "kind": "patches" })),
            PLENTY,
        );
        let error = run.ok().unwrap().write(&output).await.unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

#[tokio::test]
async fn a_tile_of_a_layer_with_too_many_points_answers_400_with_the_reason() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("classes.tif");
    let site = Placed { side: 800, ..SITE };
    write_classes(&path, &site, |column, row| ((column + row) % 2) as f64);
    let side = site.side as f64 * site.cell;
    let edges = [site.west, site.north - side, site.west + side, site.north];
    let layers = format!(
        "[[layer]]\nname = \"patches\"\n\
         source = {{ kind = \"cog\", path = {:?}, value_kind = \"categorical\" }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = 10.0 }}\n\
         [[layer.op]]\nkind = \"patches\"\n",
        path.display().to_string()
    );
    let config = Config::parse(&layers).unwrap();
    let app = router(
        Layer::build_all(config, 64 << 20, None, None).unwrap(),
        None,
    );
    let uri = "/tiles/patches/14/8544/5768.mvt";
    let response = app.oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap());
    let response = response.await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let message = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.contains("points, which is the most"), "{message}");
}

#[test]
fn land_cover_of_20_km_is_accepted_on_a_small_server_and_refused_with_less_memory() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("classes.tif");
    let large = Placed { side: 2000, ..SITE };
    write_classes(&path, &large, |_, _| 1.0);
    let open_with = |mebibytes: u64| {
        let limits = RasterOpLimits {
            memory_bytes: mebibytes << 20,
            ..PLENTY
        };
        RasterOpRun::open(
            opened(&path),
            &request(json!({ "kind": "patches" })),
            limits,
        )
    };
    // the default of tiletopia for one job
    assert!(open_with(1024).is_ok());
    assert!(matches!(
        open_with(700).err(),
        Some(RasterOpRefusal::TooLarge { .. })
    ));
}
