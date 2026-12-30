use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    OpRasters, OtherSource, RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpRun,
    RasterOpSummary, other_rasters_of_op,
};
use projicio_core::{Coord3d, Transform};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, Raster, SampleFormat,
    write_cog_bands,
};

const LIMITS: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};
const COLUMNS: usize = 40;
const ROWS: usize = 30;
const CELL: f64 = 10.0;
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;

struct Files(tempfile::TempDir);

impl Files {
    fn new() -> Files {
        Files(tempfile::tempdir().unwrap())
    }

    fn path(&self, name: &str) -> PathBuf {
        self.0.path().join(format!("{name}.tif"))
    }

    fn write(self, name: &str, cell: f64, value: impl Fn(usize, usize) -> f64) -> Files {
        self.write_bands(name, cell, &[&value])
    }

    fn write_bands(self, name: &str, cell: f64, values: &[&dyn Fn(usize, usize) -> f64]) -> Files {
        let columns = (COLUMNS as f64 * CELL / cell) as usize;
        let rows = (ROWS as f64 * CELL / cell) as usize;
        let band = |value: &&dyn Fn(usize, usize) -> f64| {
            let cells = (0..columns * rows)
                .map(|index| value(index % columns, index / columns))
                .collect();
            Raster::from_vec(columns, rows, cells, cell, f64::NAN).unwrap()
        };
        let bands = BandedRaster::new(values.iter().map(band).collect()).unwrap();
        let params = CogParams {
            geo_keys: GeoKeyDirectory::projected(32632),
            origin_x: WEST,
            origin_y: NORTH,
            pixel_width: cell,
            pixel_height: cell,
            compression: Compression::Deflate,
            format: SampleFormat::F32,
            ..CogParams::default()
        };
        let mut file = std::fs::File::create(self.path(name)).unwrap();
        write_cog_bands(&bands, &params, &mut file).unwrap();
        self
    }

    fn open(&self, first: &str, op: Value) -> Result<RasterOpRun, RasterOpRefusal> {
        self.open_request(first, &request(op))
    }

    fn open_request(
        &self,
        first: &str,
        request: &RasterOpRequest,
    ) -> Result<RasterOpRun, RasterOpRefusal> {
        let opened =
            |name: &str, kind| Arc::new(CogSrc::open_file(&self.path(name), kind, None).unwrap());
        let others: HashMap<String, OtherSource> = other_rasters_of_op(&request.op)?
            .into_iter()
            .map(|needed| {
                let other = OtherSource {
                    source: opened(&needed.id, needed.value_kind),
                    metres_per_height_unit: None,
                };
                (needed.id, other)
            })
            .collect();
        let rasters = OpRasters::new(opened(first, ValueKind::Continuous), others);
        RasterOpRun::open(rasters, request, LIMITS)
    }

    fn refusal(&self, first: &str, op: Value) -> String {
        match self.open(first, op) {
            Ok(_) => panic!("not refused"),
            Err(refusal) => refusal.to_string(),
        }
    }

    async fn run(&self, first: &str, op: Value) -> (PathBuf, RasterOpSummary) {
        let run = self
            .open(first, op)
            .unwrap_or_else(|refusal| panic!("{refusal}"));
        let output = self.0.path().join("result");
        let summary = run.write(&output).await.unwrap();
        (output, summary)
    }
}

fn request(op: Value) -> RasterOpRequest {
    RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    }
}

fn first_band(path: &Path) -> Raster {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let (width, height) = (reader.levels()[0].width, reader.levels()[0].height);
    let window = reader.read_window_bands(0, 0, 0, width, height).unwrap();
    window.bands()[0].clone()
}

fn reported(summary: &RasterOpSummary, name: &str) -> f64 {
    let RasterOpSummary::Report { values, .. } = summary else {
        panic!("{summary:?}");
    };
    let named = values.iter().find(|value| value.name == name);
    named.unwrap_or_else(|| panic!("no {name}")).value
}

fn notes(summary: &RasterOpSummary) -> String {
    let RasterOpSummary::Report { notes, .. } = summary else {
        panic!("{summary:?}");
    };
    notes.join(" ")
}

fn assert_close(found: f64, expected: f64) {
    assert!((found - expected).abs() < 1e-9, "{found} {expected}");
}

fn outline(columns: (f64, f64), rows: (f64, f64)) -> Value {
    let to_lonlat = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let corner = |column: f64, row: f64| {
        let at = Coord3d::new(WEST + column * CELL, NORTH - row * CELL, 0.0);
        let point = to_lonlat.convert(at).unwrap();
        [point.x, point.y]
    };
    let (west, east) = columns;
    let (north, south) = rows;
    let first = corner(west, north);
    json!([[[
        first,
        corner(east, north),
        corner(east, south),
        corner(west, south),
        first
    ]]])
}

fn site() -> Files {
    Files::new()
        .write("slope", CELL, |column, _| column as f64)
        .write("road", CELL, |_, row| 100.0 * row as f64)
        // cells twice as large, forest in the west and water in the east
        .write(
            "cover",
            2.0 * CELL,
            |column, _| if column < 15 { 10.0 } else { 80.0 },
        )
}

fn tables() -> Value {
    json!({
        "kind": "suitability",
        "others": ["road"],
        "class_rasters": ["cover"],
        "lines": [{ "band": 0, "worst": 20, "best": 0 }],
        "ranges": [{ "band": 1, "zero_below": 0, "best_from": 500, "best_to": 1000, "zero_above": 2000 }],
        "classes": [{ "band": 2, "class": 10, "score": 0.5 }],
    })
}

fn with(settings: Value) -> Value {
    let mut op = tables();
    for (name, value) in settings.as_object().unwrap() {
        op[name] = value.clone();
    }
    op
}

fn typed() -> Value {
    json!([{ "band": 0, "weight": 5 }, { "band": 1, "weight": 3 }, { "band": 2, "weight": 2 }])
}

#[tokio::test]
async fn three_rasters_are_scored_and_weighted_on_the_cells_of_the_first() {
    let files = site();
    let steep = json!([{ "band": 0, "from": 15, "to": 90 }]);
    let settings = json!({
        "weights": typed(),
        "ruled_out": steep,
        "ruled_out_areas": outline((1.7, 4.3), (6.7, 8.3)),
    });
    let (output, summary) = files.run("slope", with(settings)).await;
    let scores = first_band(&output);
    assert_eq!((scores.width(), scores.height()), (COLUMNS, ROWS));
    // slope 5 is 0.75, 700 m to the road is 1 and forest is 0.5
    assert_close(scores.get(7, 5).unwrap(), 0.375 + 0.3 + 0.1);
    // slope 10 is 0.5 and 1500 m is 0.5
    assert_close(scores.get(15, 10).unwrap(), 0.25 + 0.15 + 0.1);
    assert!(scores.get(7, 15).unwrap().is_nan());
    assert!(!scores.get(7, 14).unwrap().is_nan());
    assert!(scores.get(7, 2).unwrap().is_nan() && scores.get(7, 3).unwrap().is_nan());
    assert!(!scores.get(6, 3).unwrap().is_nan());
    // 15 columns less the 2 cells of the outline
    assert_close(
        reported(&summary, "Area with a score") / 100.0,
        (15 * ROWS - 2) as f64,
    );
    assert_close(reported(&summary, "Weight of b1"), 30.0);
}

#[tokio::test]
async fn a_class_that_is_not_in_the_table_has_no_score() {
    let files = site();
    let (output, summary) = files
        .run("slope", with(json!({ "weights": typed() })))
        .await;
    let scores = first_band(&output);
    assert!(!scores.get(3, 29).unwrap().is_nan());
    assert!(scores.get(3, 30).unwrap().is_nan());
    assert_close(
        reported(&summary, "Area without a score") / 100.0,
        (10 * ROWS) as f64,
    );
    assert!(notes(&summary).contains("its class is not in the table"));
}

#[tokio::test]
async fn weights_come_from_comparisons_that_agree() {
    let files = site();
    let compared = |last: f64| {
        json!({ "comparisons": [
            { "more_important": 0, "less_important": 1, "times": 2 },
            { "more_important": 1, "less_important": 2, "times": 3 },
            { "more_important": 0, "less_important": 2, "times": last },
        ] })
    };
    let (output, summary) = files.run("slope", with(compared(6.0))).await;
    let score = first_band(&output).get(7, 5).unwrap();
    assert_close(score, 0.6 * 0.75 + 0.3 + 0.1 * 0.5);
    assert_close(reported(&summary, "Weight of b0"), 60.0);
    let ratio = "Consistency ratio of the comparisons, 0.1 is the most";
    assert!(reported(&summary, ratio).abs() < 1e-9);

    let circle = |times: [f64; 3]| {
        let turned = json!({ "comparisons": [
            { "more_important": 0, "less_important": 1, "times": times[0] },
            { "more_important": 1, "less_important": 2, "times": times[1] },
            { "more_important": 2, "less_important": 0, "times": times[2] },
        ] });
        files.refusal("slope", with(turned))
    };
    let refusal = circle([2.0, 3.0, 4.0]);
    assert!(refusal.contains("contradict each other"), "{refusal}");
    for told in [
        "b0 over b1 2 times, and the other two make it b1 over b0 more than 9 times",
        "b2 over b0 4 times, and the other two make it b0 over b2 6 times",
        "b1 over b2 3 times, and the other two make it b2 over b1 8 times",
    ] {
        assert!(refusal.contains(told), "{refusal}");
    }
    assert!(!refusal.contains("12"), "{refusal}");
    assert!(
        refusal.contains("The highest number you can type is 9"),
        "{refusal}"
    );
    let mut two = compared(6.0);
    two["comparisons"].as_array_mut().unwrap().pop();
    let refusal = files.refusal("slope", with(two));
    assert!(refusal.contains("b0 with b2"), "{refusal}");
}

#[test]
fn of_four_comparisons_the_one_that_fits_least_is_named() {
    let files = site();
    let bands = 0..4;
    let lines: Vec<Value> = bands
        .map(|band| json!({ "band": band, "worst": 0, "best": 1000 }))
        .collect();
    let comparisons = [
        (0, 1, 2),
        (0, 2, 3),
        (3, 0, 2),
        (1, 2, 2),
        (1, 3, 3),
        (2, 3, 2),
    ]
    .map(|(more, less, times)| json!({ "more_important": more, "less_important": less, "times": times }));
    let op = json!({
        "kind": "suitability", "others": ["road", "road", "road"],
        "lines": lines, "comparisons": comparisons,
    });
    let refusal = files.refusal("slope", op);
    // numpy has 0.3208
    assert!(refusal.contains("ratio is 0.32"), "{refusal}");
    assert!(refusal.contains("b3 over b0, 2 times"), "{refusal}");
}

#[test]
fn codes_that_are_only_ruled_out_have_to_be_read_as_classes() {
    let files = site();
    let ruled_out = |first: &str, others: Value, codes: usize, road: usize| {
        let op = json!({
            "kind": "suitability", "others": others,
            "ruled_out": [{ "band": codes, "from": 80, "to": 80 }],
            "lines": [{ "band": road, "worst": 0, "best": 1000 }],
            "weights": [{ "band": road, "weight": 1 }],
        });
        files.refusal(first, op)
    };
    for refusal in [
        ruled_out("slope", json!(["cover", "road"]), 1, 2),
        ruled_out("cover", json!(["road"]), 0, 1),
    ] {
        assert!(refusal.contains("read as numbers"), "{refusal}");
        assert!(refusal.contains("rasters of classes"), "{refusal}");
    }
}

#[tokio::test]
async fn codes_of_the_first_raster_are_ruled_out_to_the_shore() {
    let files = site();
    let op = json!({
        "kind": "suitability", "others": ["road"], "class_rasters": ["cover"],
        "lines": [{ "band": 1, "worst": 0, "best": 1000 }],
        "weights": [{ "band": 1, "weight": 1 }],
        "ruled_out": [{ "band": 2, "from": 80, "to": 80 }],
    });
    let request = RasterOpRequest {
        cell_size_metres: Some(12.0),
        ..request(op)
    };
    let run = files.open_request("cover", &request);
    let run = run.unwrap_or_else(|refusal| panic!("{refusal}"));
    let output = files.0.path().join("result");
    run.write(&output).await.unwrap();
    let scores = first_band(&output);
    // the shore is at 300 m, the middle of cell 24 at 294 m
    let water: Vec<usize> = (0..scores.width())
        .filter(|column| scores.get(10, *column).unwrap().is_nan())
        .collect();
    assert_eq!(water, (25..scores.width()).collect::<Vec<_>>());
}

fn outside(zone: &str) -> Value {
    json!({
        "kind": "suitability", "class_rasters": [zone],
        "lines": [{ "band": 0, "worst": 0, "best": 40 }],
        "weights": [{ "band": 0, "weight": 1 }],
        "ruled_out": [{ "band": 1, "from": 10, "to": 10 }],
    })
}

#[tokio::test]
async fn a_raster_that_only_rules_out_has_to_reach_every_scored_cell() {
    let gap = |column: usize, row: usize| match (column, row) {
        (5..15, 3..9) => f64::NAN,
        (20..30, _) => 10.0,
        _ => 0.0,
    };
    let files = site().write("zones", CELL, gap);
    let (output, summary) = files.run("slope", outside("zones")).await;
    let scores = first_band(&output);
    for (index, score) in scores.data().iter().enumerate() {
        let (column, row) = (index % COLUMNS, index / COLUMNS);
        let empty = gap(column, row) != 0.0;
        assert_eq!(score.is_nan(), empty, "{column} {row}");
    }
    assert!(!notes(&summary).contains("Outlines of classes"));

    // 400 m are 11.4 cells of 35 m, so the middle of the twelfth is past the rasters
    let request = RasterOpRequest {
        cell_size_metres: Some(35.0),
        ..request(outside("zones"))
    };
    let run = files.open_request("slope", &request);
    let run = run.unwrap_or_else(|refusal| panic!("{refusal}"));
    run.write(&output).await.unwrap();
    let scores = first_band(&output);
    assert_eq!(scores.width(), 12);
    for row in 0..scores.height() {
        assert!(scores.get(row, 11).unwrap().is_nan(), "{row}");
        assert!(!scores.get(row, 10).unwrap().is_nan(), "{row}");
    }
}

#[tokio::test]
async fn a_mask_without_a_value_outside_is_named_and_the_advice_works() {
    let is_park = |column: usize, row: usize| (4..12).contains(&column) && (6..20).contains(&row);
    let mask = move |column, row| if is_park(column, row) { 10.0 } else { f64::NAN };
    let with_zeros = move |column, row| if is_park(column, row) { 10.0 } else { 0.0 };
    let mostly_empty = |column: usize, _: usize| if column < 5 { 0.0 } else { f64::NAN };
    let files = site()
        .write("park", CELL, mask)
        .write("park-and-zeros", CELL, with_zeros)
        .write("mostly-empty", CELL, mostly_empty);

    let run = files.open("slope", outside("park"));
    let run = run.unwrap_or_else(|refusal| panic!("{refusal}"));
    let output = files.0.path().join("result");
    let failure = run.write(&output).await.unwrap_err();
    // 1200 cells less the 112 of the park
    assert!(
        failure.contains("b1, the raster park, has no value in 90.7 % of the area"),
        "{failure}"
    );
    assert!(failure.contains("such as 0") && failure.contains("Outlines of classes"));

    let (output, _) = files.run("slope", outside("park-and-zeros")).await;
    let of_zeros = first_band(&output);

    let polygonize = json!({ "kind": "polygonize" });
    let source = CogSrc::open_file(&files.path("park"), ValueKind::Categorical, None).unwrap();
    let source: Arc<dyn Source> = Arc::new(source);
    let run = RasterOpRun::open(source, &request(polygonize), LIMITS);
    let run = run.unwrap_or_else(|refusal| panic!("{refusal}"));
    run.write(&output).await.unwrap();
    let polygons = &written_areas(&output)[0]["geometry"]["coordinates"];
    let op = json!({
        "kind": "suitability",
        "lines": [{ "band": 0, "worst": 0, "best": 40 }],
        "weights": [{ "band": 0, "weight": 1 }],
        "ruled_out_areas": polygons,
    });
    let (output, _) = files.run("slope", op).await;
    let of_polygons = first_band(&output);
    for (index, score) in of_zeros.data().iter().enumerate() {
        assert_eq!(
            score.is_nan(),
            is_park(index % COLUMNS, index / COLUMNS),
            "{index}"
        );
        assert_eq!(score.to_bits(), of_polygons.data()[index].to_bits());
    }

    let (_, summary) = files.run("slope", outside("mostly-empty")).await;
    assert!(notes(&summary).contains("Outlines of classes"));
    let missing = "Area where b1, the raster mostly-empty, has no value";
    assert_close(reported(&summary, missing) / 100.0, (35 * ROWS) as f64);
}

#[test]
fn a_layer_file_scores_the_bands_of_its_raster() {
    let files = Files::new().write_bands(
        "bands",
        CELL,
        &[
            &|column, _| column as f64,
            &|_, row| 100.0 * row as f64,
            &|column, _| if column < 30 { 10.0 } else { 80.0 },
        ],
    );
    let layers = files.0.path().join("layers.toml");
    let text = format!(
        "[[layer]]\nname = \"map\"\n\
         source = {{ kind = \"cog\", path = {:?}, value_kind = \"categorical\" }}\n\
         [[layer.op]]\nkind = \"suitability\"\n\
         lines = [{{ band = 0, worst = 20.0, best = 0.0 }}]\n\
         ranges = [{{ band = 1, zero_below = 0.0, best_from = 500.0, best_to = 1000.0, zero_above = 2000.0 }}]\n\
         classes = [{{ band = 2, class = 10.0, score = 0.5 }}, {{ band = 2, class = 80.0, score = 1.0 }}]\n\
         weights = [{{ band = 0, weight = 5.0 }}, {{ band = 1, weight = 3.0 }}, {{ band = 2, weight = 2.0 }}]\n\
         ruled_out = [{{ band = 2, from = 80.0, to = 80.0 }}]\n",
        files.path("bands").display().to_string()
    );
    std::fs::write(&layers, text).unwrap();
    let output = files.path("map");
    let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args([
            "run",
            layers.to_str().unwrap(),
            "map",
            "-o",
            output.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(run.status.success(), "{run:?}");
    let scores = first_band(&output);
    assert_eq!((scores.width(), scores.height()), (COLUMNS, ROWS));
    assert_close(scores.get(7, 5).unwrap(), 0.375 + 0.3 + 0.1);
    assert_close(scores.get(15, 25).unwrap(), 0.15 + 0.1);
    assert!(scores.get(7, 30).unwrap().is_nan());
}

#[test]
fn tables_that_do_not_fit_the_rasters_are_refused_with_the_reason() {
    let files = site();
    let refusals = [
        (json!({}), "no weights yet"),
        (
            json!({ "weights": [{ "band": 0, "weight": 1 }] }),
            "b1 has a score and no weight",
        ),
        (
            json!({ "weights": typed(), "others": ["road", "road"], "class_rasters": [] }),
            "b2 has a table of classes and is read as numbers",
        ),
        (
            json!({ "weights": typed(), "class_rasters": ["cover", "cover"] }),
            "the raster cover, b3, has no score",
        ),
        (
            json!({ "weights": typed(), "others": [] }),
            "there is no band b2",
        ),
        (
            json!({ "weights": typed(), "lines": [{ "band": 1, "worst": 0, "best": 1 }] }),
            "b1 has two scores",
        ),
    ];
    for (settings, reason) in refusals {
        let refusal = files.refusal("slope", with(settings));
        assert!(refusal.contains(reason), "{reason}: {refusal}");
    }
}

fn two_hills() -> Files {
    // 0.9 on 5 x 4 cells, 0.7 on 10 x 6, 0.95 on one cell, a hole of 2 cells in the second
    Files::new().write("scores", CELL, |column, row| match (column, row) {
        (30, 3) => 0.95,
        (12 | 13, 15) => f64::NAN,
        (20..25, 2..6) => 0.9,
        (8..18, 12..18) => 0.7,
        _ => 0.25,
    })
}

fn written_areas(output: &Path) -> Vec<Value> {
    let text = std::fs::read_to_string(output).unwrap();
    let written: Value = serde_json::from_str(&text).unwrap();
    written["features"].as_array().unwrap().clone()
}

#[tokio::test]
async fn best_areas_are_polygons_in_the_order_of_their_mean_score() {
    let files = two_hills();
    let op = json!({ "kind": "best_areas", "smallest_square_metres": 500, "lowest_score": 0.6 });
    let (output, summary) = files.run("scores", op).await;
    let areas = written_areas(&output);
    let numbers = |area: &Value| {
        let of = |name: &str| area["properties"][name].as_f64().unwrap();
        (
            of("rank"),
            (of("mean_score") * 1e6).round() / 1e6,
            of("square_metres"),
        )
    };
    let found: Vec<_> = areas.iter().map(numbers).collect();
    assert_eq!(found, [(1.0, 0.9, 2000.0), (2.0, 0.7, 5800.0)]);
    let polygons = areas[1]["geometry"]["coordinates"].as_array().unwrap();
    assert_eq!(areas[1]["geometry"]["type"], "MultiPolygon");
    // the outline and the hole
    assert_eq!(polygons[0].as_array().unwrap().len(), 2);
    assert_eq!(reported(&summary, "Areas"), 2.0);
    assert_eq!(reported(&summary, "Size of all"), 7800.0);
}

#[tokio::test]
async fn a_limit_equal_to_the_score_of_a_float32_raster_is_met() {
    let files = two_hills();
    let op = json!({ "kind": "best_areas", "smallest_square_metres": 500, "lowest_score": 0.9 });
    let (output, summary) = files.run("scores", op).await;
    assert_eq!(written_areas(&output).len(), 1);
    assert_eq!(reported(&summary, "Score limit"), 0.9);
}

#[tokio::test]
async fn a_total_area_finds_its_score_limit() {
    let files = two_hills();
    let op = |total: f64| json!({ "kind": "best_areas", "smallest_square_metres": 500, "total_square_metres": total });
    let (_, summary) = files.run("scores", op(1900.0)).await;
    assert_eq!(reported(&summary, "Size of all"), 2000.0);
    assert!((reported(&summary, "Score limit") - 0.9).abs() < 1e-6);
    let (_, summary) = files.run("scores", op(3000.0)).await;
    assert_eq!(reported(&summary, "Size of all"), 7800.0);
    assert!(notes(&summary).contains("larger than the total"));
    let (_, summary) = files.run("scores", op(1950.0)).await;
    assert_eq!(notes(&summary), "");
    let (_, summary) = files.run("scores", op(1e6)).await;
    assert!(notes(&summary).contains("not reached"));
}

#[tokio::test]
async fn best_areas_without_a_result_say_why() {
    let files = two_hills();
    let op = json!({ "kind": "best_areas", "smallest_square_metres": 500, "lowest_score": 0.92 });
    let run = files
        .open("scores", op)
        .unwrap_or_else(|refusal| panic!("{refusal}"));
    let failure = run.write(&files.0.path().join("result")).await.unwrap_err();
    assert!(
        failure.contains("no area of 500 m²") && failure.contains("0.9499999"),
        "{failure}"
    );
    let neither = json!({ "kind": "best_areas", "smallest_square_metres": 500 });
    assert!(files.refusal("scores", neither).contains("one of the two"));
}
