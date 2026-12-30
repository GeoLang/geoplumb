use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpRun, RasterOpSummary,
};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, Compression, GeoKeyDirectory, Raster, SampleFormat, write_cog_bands,
};

const SIDE: usize = 300;
const CELL: f64 = 10.0;
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;

// a channel in column 150 falls 0.5 m a cell to the south, and its sides rise 2 m a cell
fn channel(column: usize, row: usize) -> f64 {
    0.5 * (299 - row) as f64 + 2.0 * column.abs_diff(150) as f64
}

fn write_channel(path: &Path) {
    write_dem(path, SIDE, channel);
}

fn write_dem(path: &Path, side: usize, height: impl Fn(usize, usize) -> f64) {
    let heights = (0..side * side).map(|index| height(index % side, index / side));
    let raster = Raster::from_vec(side, side, heights.collect(), CELL, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: WEST,
        origin_y: NORTH,
        pixel_width: CELL,
        pixel_height: CELL,
        compression: Compression::Deflate,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn lon_lat(column: usize, row: usize) -> [f64; 2] {
    let to_lonlat = projicio_core::Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let point = projicio_core::Coord3d::new(
        WEST + (column as f64 + 0.5) * CELL,
        NORTH - (row as f64 + 0.5) * CELL,
        0.0,
    );
    let point = to_lonlat.convert(point).unwrap();
    [point.x, point.y]
}

fn opened(dem: &Path, op: Value, memory_bytes: u64) -> Result<RasterOpRun, RasterOpRefusal> {
    let source = Arc::new(CogSrc::open_file(dem, ValueKind::Continuous, None).unwrap());
    let request = RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    };
    let limits = RasterOpLimits {
        memory_bytes,
        ..RasterOpLimits::NONE
    };
    RasterOpRun::open(source as Arc<dyn geoplumb::Source>, &request, limits)
}

struct Reported {
    values: Vec<(String, f64)>,
    notes: Vec<&'static str>,
}

async fn reported(dem: &Path, op: Value, output: &Path) -> Reported {
    let run = opened(dem, op, 1 << 30).unwrap_or_else(|refusal| panic!("{refusal}"));
    let summary = run.write(output).await.unwrap();
    let RasterOpSummary::Report { values, notes, .. } = summary else {
        panic!("{summary:?}");
    };
    let values = values.into_iter().map(|row| (row.name, row.value));
    Reported {
        values: values.collect(),
        notes,
    }
}

fn properties(path: &Path) -> Vec<Value> {
    let written: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
    let features = written["features"].as_array().unwrap();
    features
        .iter()
        .map(|feature| feature["properties"].clone())
        .collect()
}

#[tokio::test]
async fn the_reports_have_the_length_of_the_channel_and_of_a_raindrop() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    write_channel(&dem);
    let output = directory.path().join("lines.geojson");
    // a row has 300 cells of 100 m2, so the stream starts in the second one
    let streams = json!({ "kind": "stream_lines", "threshold": 45_000 });
    let Reported { values, .. } = reported(&dem, streams, &output).await;
    let expected = [
        ("Pieces of stream", 1.0),
        ("Length of all streams", 2980.0),
        ("Highest Strahler order", 1.0),
    ];
    for ((name, value), expected) in values.iter().zip(expected) {
        assert_eq!((name.as_str(), *value), expected);
    }
    assert_eq!(properties(&output)[0]["fall_metres"], 149.0);

    let raindrop = json!({ "kind": "raindrop_path", "start": lon_lat(250, 50) });
    let Reported { values, .. } = reported(&dem, raindrop, &output).await;
    assert_eq!(values[0], ("Length".to_string(), 3490.0));
    assert_eq!(values[1], ("Fall".to_string(), 324.5));

    let no_streams = json!({ "kind": "stream_lines", "threshold": 1e9 });
    let Reported { values, .. } = reported(&dem, no_streams, &output).await;
    assert_eq!(values[0].1, 0.0);
    assert!(values[1].1 == 0.0 && values[1].1.is_sign_positive());
}

#[tokio::test]
async fn a_raindrop_out_of_a_pit_is_said_to_end_higher() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    write_dem(&dem, SIDE, |column, row| {
        0.1 * column.abs_diff(150).max(row.abs_diff(150)) as f64
    });
    let output = directory.path().join("path.geojson");
    let drop = |row: usize, ends_at: &str| json!({ "kind": "raindrop_path", "start": lon_lat(150, row), "ends_at": ends_at });
    let out = reported(&dem, drop(150, "edge"), &output).await;
    assert!(out.values[1].1 < 0.0 && out.values[2].1 < 0.0);
    assert_eq!(out.notes.len(), 2);
    assert!(out.notes[1].contains("ends higher"), "{:?}", out.notes);

    let into = reported(&dem, drop(100, "first_hollow"), &output).await;
    assert_eq!(into.notes.len(), 1);
    assert!(into.notes[0].contains("in a hollow"), "{:?}", into.notes);
    // 5 m on 500 m
    let slope = into.values[2].1;
    assert!((slope - 1.0).abs() < 1e-4, "{slope}");

    let outside = opened(
        &dem,
        json!({ "kind": "raindrop_path", "start": [9.0, 46.9] }),
        u64::MAX,
    );
    let refused = outside.err().unwrap().to_string();
    assert_eq!(refused, "raindrop path: the start is outside the area");
}

#[tokio::test]
async fn too_many_points_and_corners_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    // every cell of a plane is in a stream of one cell and more, and scattered heights give short pieces
    let output = directory.path().join("refused.geojson");
    let cases = [
        ("stream_lines", false, "more than 500000"),
        ("stream_basins", true, "more than 1000000"),
    ];
    for (kind, is_scattered, reason) in cases {
        write_dem(&dem, 750, |column, row| match is_scattered {
            true => ((column * 7919 + row * 104_729) % 1009) as f64,
            false => 1000.0 - 0.5 * row as f64,
        });
        let op = json!({ "kind": kind, "threshold": 1 });
        let run = opened(&dem, op, u64::MAX).unwrap_or_else(|refusal| panic!("{refusal}"));
        let error = run.write(&output).await.unwrap_err();
        assert!(error.contains(reason), "{error}");
    }
}

#[tokio::test]
async fn more_streams_need_more_memory_and_too_much_is_refused_before_the_run() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    write_channel(&dem);
    let memory = |kind: &str, threshold: f64| {
        let op = json!({ "kind": kind, "threshold": threshold });
        let run = opened(&dem, op.clone(), u64::MAX).unwrap_or_else(|refusal| panic!("{refusal}"));
        let needed = run.memory_bytes();
        assert!(opened(&dem, op, needed / 2).is_err());
        needed
    };
    for kind in ["stream_lines", "stream_basins"] {
        assert!(memory(kind, 1000.0) > memory(kind, 1e6), "{kind}");
    }
}

#[tokio::test]
async fn the_layers_have_the_lines_basins_and_path_of_the_ops() {
    let directory = tempfile::tempdir().unwrap();
    let dem = directory.path().join("dem.tif");
    write_channel(&dem);
    let start = lon_lat(250, 50);
    let ops = [
        ("stream_lines", json!({ "threshold": 45_000.0 })),
        ("stream_basins", json!({ "threshold": 45_000.0 })),
        (
            "raindrop_path",
            json!({ "start": start, "ends_at": "first_hollow" }),
        ),
    ];
    let side = SIDE as f64 * CELL;
    let edges = [WEST, NORTH - side, WEST + side, NORTH];
    for (kind, settings) in ops {
        let toml: String = settings
            .as_object()
            .unwrap()
            .iter()
            .map(|(name, value)| format!("{name} = {value}\n"))
            .collect();
        let layers = directory.path().join("layers.toml");
        let text = format!(
            "[[layer]]\nname = \"layer\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
             work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = 10.0 }}\n\
             [[layer.op]]\nkind = \"{kind}\"\n{toml}",
            dem.display().to_string()
        );
        std::fs::write(&layers, text).unwrap();
        let of_layer = directory.path().join("layer.geojson");
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
            .args(["run", layers.to_str().unwrap(), "layer"])
            .args(["--bbox", &edges.map(|edge| edge.to_string()).join(",")])
            .args(["--crs", "EPSG:32632", "--resolution", "10"])
            .args(["-o", of_layer.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");

        let mut op = settings;
        op["kind"] = json!(kind);
        let of_op = directory.path().join("op.geojson");
        let run = opened(&dem, op, 1 << 30).unwrap_or_else(|refusal| panic!("{refusal}"));
        run.write(&of_op).await.unwrap();
        let of_op = properties(&of_op);
        assert_eq!(of_op.len(), 1, "{kind}");
        assert_eq!(properties(&of_layer), of_op, "{kind}");
    }
}
