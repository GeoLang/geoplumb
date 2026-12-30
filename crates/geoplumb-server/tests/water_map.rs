use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpResult, RasterOpRun, RasterOpSummary,
};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, Raster, SampleFormat,
    write_cog_bands,
};

const SIDE: usize = 600;
const CELL: f64 = 10.0;
const ORIGIN: (f64, f64) = (400_000.0, 5_200_000.0);
const PLENTY: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};

struct Place {
    columns: std::ops::Range<usize>,
    rows: std::ops::Range<usize>,
}

impl Place {
    fn cells(&self) -> usize {
        self.columns.len() * self.rows.len()
    }
}

const LAKE: Place = Place {
    columns: 100..300,
    rows: 50..150,
};
const POND: Place = Place {
    columns: 400..420,
    rows: 500..520,
};
const SPECK: Place = Place {
    columns: 450..453,
    rows: 300..303,
};
// 1600 m2, and 4 cells of 20 m
const SMALL_POND: Place = Place {
    columns: 200..204,
    rows: 400..404,
};
const EVERY_WATER: [Place; 3] = [LAKE, POND, SPECK];

fn index_at(column: usize, row: usize, water: &[Place]) -> f64 {
    let is_water = |place: &Place| place.columns.contains(&column) && place.rows.contains(&row);
    // steps of 0.02 around the middle of the land and of the water
    let spread = ((column * 7 + row * 13) % 11) as f64 * 0.02 - 0.1;
    match water.iter().any(is_water) {
        true => 0.6 + spread,
        false => -0.5 + spread,
    }
}

fn opened(directory: &Path, bands: Vec<Vec<f64>>) -> Arc<dyn Source> {
    let path = directory.join(format!("{}-bands.tif", bands.len()));
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 2,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: ORIGIN.0,
        origin_y: ORIGIN.1,
        pixel_width: CELL,
        pixel_height: CELL,
        compression: Compression::Deflate,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let bands = bands
        .into_iter()
        .map(|values| Raster::from_vec(SIDE, SIDE, values, CELL, f64::NAN).unwrap())
        .collect();
    let bands = BandedRaster::new(bands).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(&path).unwrap()).unwrap();
    Arc::new(CogSrc::open_file(&path, ValueKind::Continuous, None).unwrap())
}

fn index_values(water: &[Place]) -> Vec<f64> {
    (0..SIDE * SIDE)
        .map(|cell| index_at(cell % SIDE, cell / SIDE, water))
        .collect()
}

fn index(directory: &Path, water: &[Place]) -> Arc<dyn Source> {
    opened(directory, vec![index_values(water)])
}

// red, green and near infrared, with the index of the same place
fn image(directory: &Path, water: &[Place]) -> Arc<dyn Source> {
    let index = index_values(water);
    let green = index.iter().map(|index| 0.1 * (1.0 + index)).collect();
    let infrared = index.iter().map(|index| 0.1 * (1.0 - index)).collect();
    opened(directory, vec![vec![0.05; SIDE * SIDE], green, infrared])
}

async fn run(
    source: &Arc<dyn Source>,
    op: Value,
    output: &Path,
) -> Result<RasterOpSummary, String> {
    let request = RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    };
    let run = RasterOpRun::open(Arc::clone(source), &request, PLENTY)
        .map_err(|refusal| refusal.to_string())?;
    run.write(output).await
}

fn reported(summary: RasterOpSummary) -> (HashMap<String, f64>, Vec<&'static str>) {
    let RasterOpSummary::Report { values, notes, .. } = summary else {
        panic!("{summary:?} is not a report");
    };
    let values = values.into_iter().map(|value| (value.name, value.value));
    (values.collect(), notes)
}

fn assert_close(value: f64, expected: f64) {
    assert!((value / expected - 1.0).abs() < 1e-9, "{value} {expected}");
}

const SQUARE_METRES: f64 = CELL * CELL;

#[tokio::test]
async fn a_water_map_has_the_lakes_of_an_index_and_of_an_image() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("water.tif");
    let of_index = json!({ "kind": "water_map" });
    let of_image = json!({ "kind": "water_map", "green_band": 1, "infrared_band": 2 });
    let places = [LAKE, POND, SPECK, SMALL_POND];
    for (source, op) in [
        (index(directory.path(), &places), of_index),
        (image(directory.path(), &places), of_image),
    ] {
        let (values, notes) = reported(run(&source, op, &output).await.unwrap());
        // the speck has 900 m2 of the 1000 that stay
        let cells = LAKE.cells() + POND.cells() + SMALL_POND.cells();
        let water = cells as f64 * SQUARE_METRES;
        assert_close(values["Water"], water);
        assert_close(values["Land"], (SIDE * SIDE) as f64 * SQUARE_METRES - water);
        assert!((-0.4..0.5).contains(&values["Lowest index of water"]));
        assert!(!values.contains_key("Second limit in the wet cells"));
        assert_eq!(notes.len(), 1);

        let reader = CogReader::open(std::fs::File::open(&output).unwrap()).unwrap();
        for (level, size) in reader.levels().iter().enumerate() {
            let cells = reader
                .read_window_bands(level, 0, 0, size.width, size.height)
                .unwrap();
            let cells = &cells.bands()[0];
            let share = SIDE / size.width;
            let middle_of = |place: &Place| {
                let column = (place.columns.start + place.columns.len() / 2) / share;
                let row = (place.rows.start + place.rows.len() / 2) / share;
                cells.get(row, column).unwrap()
            };
            let water = [&LAKE, &POND, &SMALL_POND, &SPECK].map(middle_of);
            assert_eq!(water, [1.0, 1.0, 1.0, 0.0], "level {level}");
        }
    }
}

#[tokio::test]
async fn water_areas_are_one_polygon_for_each_lake_with_its_area() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("water.geojson");
    let source = index(directory.path(), &EVERY_WATER);
    let every_speck = json!({ "kind": "water_areas", "smallest_area": 0 });
    let (values, _) = reported(run(&source, every_speck, &output).await.unwrap());
    assert_eq!(values["Water areas"], 3.0);

    let (values, _) = reported(
        run(&source, json!({ "kind": "water_areas" }), &output)
            .await
            .unwrap(),
    );
    assert_eq!(values["Water areas"], 2.0);
    assert_close(values["Largest area"], LAKE.cells() as f64 * SQUARE_METRES);
    let written: Value = serde_json::from_slice(&std::fs::read(&output).unwrap()).unwrap();
    let features = written["features"].as_array().unwrap();
    for (feature, lake) in features.iter().zip([&LAKE, &POND]) {
        let area = feature["properties"]["square_metres"].as_f64().unwrap();
        assert_close(area, lake.cells() as f64 * SQUARE_METRES);
        let corner = &feature["geometry"]["coordinates"][0][0][0];
        let [longitude, latitude] = [0, 1].map(|axis| corner[axis].as_f64().unwrap());
        assert!((7.6..7.8).contains(&longitude) && (46.8..47.0).contains(&latitude));
    }
}

#[tokio::test]
async fn an_image_without_water_is_refused_unless_the_limit_is_set() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("water.tif");
    let dry = index(directory.path(), &[]);
    let refused = run(&dry, json!({ "kind": "water_map" }), &output).await;
    assert!(refused.unwrap_err().starts_with("no water was found"));
    let with_limit = json!({ "kind": "water_map", "lowest_index": 0.0 });
    let (values, _) = reported(run(&dry, with_limit, &output).await.unwrap());
    assert_eq!(values["Water"], 0.0);

    let three_bands = image(directory.path(), &EVERY_WATER);
    for (op, said) in [
        (json!({ "kind": "water_map" }), "set the green"),
        (json!({ "kind": "water_map", "green_band": 1 }), "both"),
        (
            json!({ "kind": "water_map", "green_band": 1, "infrared_band": 3 }),
            "no band b3",
        ),
    ] {
        let refused = run(&three_bands, op, &output).await.unwrap_err();
        assert!(refused.contains(said), "{refused}");
    }
    let heights = opened(directory.path(), vec![vec![500.0; SIDE * SIDE]]);
    let refused = run(&heights, json!({ "kind": "water_map" }), &output).await;
    assert!(refused.unwrap_err().contains("from -1 to 1"));
}

#[tokio::test]
async fn a_raster_is_split_where_its_values_have_a_gap() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("split.tif");
    let decibels = index_values(&EVERY_WATER)
        .iter()
        .map(|index| -10.0 - 10.0 * index)
        .collect();
    let radar = opened(directory.path(), vec![decibels]);
    let split = json!({ "kind": "automatic_threshold" });
    let (values, _) = reported(run(&radar, split.clone(), &output).await.unwrap());
    let water: usize = EVERY_WATER.iter().map(Place::cells).sum();
    assert_close(values["Low group"], water as f64 * SQUARE_METRES);
    assert!((-15.0..-6.0).contains(&values["Lowest value of the high group"]));

    let dry = index(directory.path(), &[]);
    let refused = run(&dry, split, &output).await.unwrap_err();
    assert!(refused.contains("two clear groups"), "{refused}");
}

#[test]
fn a_run_over_its_memory_is_refused_before_it_starts() {
    let directory = tempfile::tempdir().unwrap();
    let source = index(directory.path(), &EVERY_WATER);
    let request = RasterOpRequest {
        op: json!({ "kind": "water_map" }),
        region: None,
        cell_size_metres: Some(1.0),
        metres_per_height_unit: None,
    };
    let open = |memory_bytes| {
        let limits = RasterOpLimits {
            memory_bytes,
            ..PLENTY
        };
        RasterOpRun::open(Arc::clone(&source), &request, limits)
    };
    // 36 million cells of 96 bytes
    assert!(matches!(
        open(3 << 30),
        Err(RasterOpRefusal::TooLarge { .. })
    ));
    let Ok(run) = open(5 << 30) else {
        panic!("it fits in 5 GiB");
    };
    assert!(matches!(
        run.result(),
        RasterOpResult::Raster { bands: 1, .. }
    ));
}

#[test]
fn a_layer_file_has_the_limit_of_the_op_at_every_zoom() {
    let directory = tempfile::tempdir().unwrap();
    image(directory.path(), &EVERY_WATER);
    let region = [ORIGIN.0, ORIGIN.1 - 6000.0, ORIGIN.0 + 6000.0, ORIGIN.1];
    let layers = directory.path().join("layers.toml");
    let text = format!(
        "[[layer]]\nname = \"water\"\ngray = {{ min = 0.0, max = 1.0 }}\n\
         source = {{ kind = \"cog\", path = {:?} }}\n\
         [[layer.op]]\nkind = \"bandmath\"\nexpr = \"(b1 - b2) / (b1 + b2)\"\nmin = -1.0\nmax = 1.0\n\
         [[layer.op]]\nkind = \"water_map\"\ncrs = \"EPSG:32632\"\nregion = {region:?}\nresolution = 10.0\n",
        directory.path().join("3-bands.tif").display().to_string()
    );
    std::fs::write(&layers, text).unwrap();
    let bbox = region.map(|edge| edge.to_string()).join(",");
    for resolution in [10, 20] {
        let output = directory.path().join("layer.tif");
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
            .args(["run", layers.to_str().unwrap(), "water", "--bbox", &bbox])
            .args(["--crs", "EPSG:32632", "--resolution"])
            .args([&resolution.to_string(), "-o", output.to_str().unwrap()])
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&run.stderr);
        assert!(run.status.success(), "{log}");
        assert!(log.contains("water_map threshold"), "{log}");
        let reader = CogReader::open(std::fs::File::open(&output).unwrap()).unwrap();
        let size = &reader.levels()[0];
        let cells = reader.read_window_bands(0, 0, 0, size.width, size.height);
        let water = cells.unwrap().bands()[0]
            .data()
            .iter()
            .filter(|value| **value == 1.0)
            .count();
        let square_metres = (water * resolution * resolution) as f64;
        let every_water: usize = EVERY_WATER.iter().map(Place::cells).sum();
        let expected = every_water as f64 * SQUARE_METRES;
        // cells of 20 m at the edge of the speck have half of it
        assert!((square_metres - expected).abs() <= 700.0, "{square_metres}");
    }
}

#[tokio::test]
async fn an_image_with_one_lake_has_one_water_area() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("water.geojson");
    const ISLAND: Place = Place {
        columns: 150..170,
        rows: 90..110,
    };
    let mut values = index_values(&[LAKE]);
    for row in ISLAND.rows {
        values[row * SIDE..][ISLAND.columns].fill(-0.5);
    }
    let source = opened(directory.path(), vec![values]);
    let summary = run(&source, json!({ "kind": "water_areas" }), &output).await;
    let (values, _) = reported(summary.unwrap());
    assert_eq!(values["Water areas"], 1.0);
    assert_close(values["Water"], (LAKE.cells() - 400) as f64 * SQUARE_METRES);
}

#[tokio::test]
async fn the_limit_named_in_a_refusal_finds_a_brown_lake() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("water.tif");
    // brown water, from -0.15 to 0.05
    let values = index_values(&[LAKE]);
    let brown = values
        .iter()
        .map(|index| if *index > 0.0 { index - 0.65 } else { *index });
    let source = opened(directory.path(), vec![brown.collect()]);
    let refused = run(&source, json!({ "kind": "water_map" }), &output)
        .await
        .unwrap_err();
    let (_, rest) = refused.split_once("lowest index of water to ").unwrap();
    let (limit, _) = rest.split_once(". ").unwrap();
    let limit: f64 = limit.parse().unwrap();
    let with_limit = json!({ "kind": "water_map", "lowest_index": limit });
    let (values, _) = reported(run(&source, with_limit, &output).await.unwrap());
    assert_close(values["Water"], LAKE.cells() as f64 * SQUARE_METRES);
}

#[tokio::test]
async fn an_area_that_is_mostly_water_is_reported_as_possible_snow() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("result");
    const SNOW: Place = Place {
        columns: 0..SIDE,
        rows: 0..400,
    };
    let source = index(directory.path(), &[SNOW]);
    for kind in ["water_map", "water_areas"] {
        let summary = run(&source, json!({ "kind": kind }), &output).await;
        let (_, notes) = reported(summary.unwrap());
        assert!(notes.iter().any(|note| note.starts_with("More than half")));
    }
}

#[tokio::test]
async fn snow_beside_a_lake_is_left_out_with_the_second_limit() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("water.tif");
    const SNOW: Place = Place {
        columns: 100..300,
        rows: 300..400,
    };
    let mut values = index_values(&[LAKE, SNOW]);
    for row in SNOW.rows {
        for value in &mut values[row * SIDE..][SNOW.columns] {
            *value -= 0.45;
        }
    }
    let source = opened(directory.path(), vec![values]);
    let summary = run(&source, json!({ "kind": "water_map" }), &output).await;
    let (values, notes) = reported(summary.unwrap());
    let both = (LAKE.cells() + SNOW.cells()) as f64 * SQUARE_METRES;
    assert_close(values["Water"], both);
    assert!((0.1..0.99).contains(&values["How clearly the two groups differ, 1 at most"]));
    assert!(notes.iter().any(|note| note.contains("second limit")));
    let second =
        json!({ "kind": "water_map", "lowest_index": values["Second limit in the wet cells"] });
    let (values, _) = reported(run(&source, second, &output).await.unwrap());
    assert_close(values["Water"], LAKE.cells() as f64 * SQUARE_METRES);
}
