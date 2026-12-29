#![cfg(feature = "onnx")]

use std::path::PathBuf;
#[cfg(feature = "cuda")]
use std::sync::Arc;

use futures::future::BoxFuture;
use geoplumb::caps::Constraint;
#[cfg(feature = "cuda")]
use geoplumb::caps::Domain;
use geoplumb::caps::ValueKind;
use geoplumb::chunk::VectorFeature;
#[cfg(feature = "cuda")]
use geoplumb::cuda::CudaDevice;
use geoplumb::element::Source;
use geoplumb::elements::{
    BoxOutputs, ModelHead, OnnxModel, OnnxModelConfig, Provider, RasterSrc, ToRaster,
};
use geoplumb::window::GridSpec;
use geoplumb::{
    Bbox, Chunk, Crs, Engine, Graph, NodeId, RasterBands, RasterChunk, TimeInterval, WindowReq,
};
use terrano_core::{BandedRaster, Raster};
use topoi_core::geojson::FeatureGeometry;

const W: usize = 64;
const H: usize = 48;
// binary exact, so pixel-aligned windows survive outward alignment
const CELL: f64 = 1.0 / 1024.0;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;
const MEAN: f32 = 0.5;
const STANDARD_DEVIATION: f32 = 2.0;
// the fixture models take 16 by 16 pixels
const MODEL_PX: usize = 16;

fn value(col: usize, row: usize) -> f64 {
    0.5 + 0.25 * (col as f64 * 0.31).sin() * (row as f64 * 0.17).cos()
}

fn second_value(col: usize, row: usize) -> f64 {
    (col as f64 * 0.07).cos() - row as f64 * 0.01
}

fn band(cell_value: impl Fn(usize, usize) -> f64) -> Raster {
    let data = (0..H)
        .flat_map(|row| (0..W).map(move |col| (row, col)))
        .map(|(row, col)| cell_value(col, row))
        .collect();
    Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap()
}

fn raster_src(bands: Vec<Raster>) -> RasterSrc {
    RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    )
}

fn src() -> RasterSrc {
    raster_src(vec![band(value)])
}

fn two_band_src() -> RasterSrc {
    raster_src(vec![band(second_value), band(|col, row| value(row, col))])
}

fn window(px0: usize, py0: usize, px1: usize, py1: usize) -> Bbox {
    Bbox {
        min_x: ORIGIN_X + px0 as f64 * CELL,
        max_x: ORIGIN_X + px1 as f64 * CELL,
        max_y: ORIGIN_Y - py0 as f64 * CELL,
        min_y: ORIGIN_Y - py1 as f64 * CELL,
    }
}

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/onnx_fixture")
        .join(name)
}

fn config(name: &str, halo: u32, overlap: u32, provider: Provider) -> OnnxModelConfig {
    OnnxModelConfig {
        path: fixture(name),
        provider,
        mean: vec![MEAN],
        standard_deviation: vec![STANDARD_DEVIATION],
        halo,
        overlap,
        resolution: CELL,
        head: ModelHead::Raster { output_name: None },
        most_sessions: None,
    }
}

fn two_inputs_config(provider: Provider) -> OnnxModelConfig {
    OnnxModelConfig {
        mean: vec![MEAN, 0.25, -1.0],
        standard_deviation: vec![STANDARD_DEVIATION, 0.5, 4.0],
        ..config("two_inputs.onnx", 2, 0, provider)
    }
}

fn boxes_config(provider: Provider) -> OnnxModelConfig {
    OnnxModelConfig {
        head: ModelHead::Boxes(BoxOutputs {
            boxes: "boxes".into(),
            scores: "scores".into(),
            labels: "labels".into(),
            masks: None,
            threshold: 0.5,
        }),
        ..config("boxes.onnx", 2, 0, provider)
    }
}

fn instances_config(provider: Provider) -> OnnxModelConfig {
    OnnxModelConfig {
        head: ModelHead::Boxes(BoxOutputs {
            boxes: "boxes".into(),
            scores: "scores".into(),
            labels: "labels".into(),
            masks: Some("masks".into()),
            threshold: 0.5,
        }),
        ..config("instances.onnx", 2, 0, provider)
    }
}

fn open(config: OnnxModelConfig) -> Option<OnnxModel> {
    match OnnxModel::open(config) {
        Ok(model) => Some(model),
        Err(e) if std::env::var("GEOPLUMB_REQUIRE_ONNX").is_ok_and(|value| value == "1") => {
            panic!("GEOPLUMB_REQUIRE_ONNX is set: {e}")
        }
        Err(e) if e.to_string().contains("loading onnxruntime") => None,
        Err(e) => panic!("{e}"),
    }
}

fn model(name: &str, halo: u32, overlap: u32) -> Option<OnnxModel> {
    open(config(name, halo, overlap, Provider::Cpu))
}

fn engine_over(sources: Vec<RasterSrc>, model: OnnxModel) -> (Engine, NodeId) {
    let mut g = Graph::new();
    let inputs: Vec<NodeId> = sources
        .into_iter()
        .map(|source| g.add_source(Box::new(source)))
        .collect();
    let scores = model.add_to(&mut g, &inputs).unwrap();
    let out = g.add_transform(scores, Box::new(ToRaster));
    (Engine::new(g, 64 << 20).unwrap(), out)
}

fn engine(model: OnnxModel) -> (Engine, NodeId) {
    engine_over(vec![src()], model)
}

fn request(bbox: Bbox, resolution: f64) -> WindowReq {
    WindowReq {
        bbox,
        resolution,
        time: None,
    }
}

async fn pull(engine: &Engine, node: NodeId, bbox: Bbox, resolution: f64) -> Vec<f64> {
    first_band(engine.pull(node, request(bbox, resolution)).await.unwrap())
}

fn first_band(chunk: Chunk) -> Vec<f64> {
    chunk
        .raster()
        .unwrap()
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .to_vec()
}

fn normalized(col: isize, row: isize) -> f64 {
    let inside = (0..W as isize).contains(&col) && (0..H as isize).contains(&row);
    if !inside {
        return 0.0;
    }
    (value(col as usize, row as usize) - f64::from(MEAN)) / f64::from(STANDARD_DEVIATION)
}

fn assert_close(got: &[f64], cols: usize, expected: impl Fn(usize, usize) -> f64) {
    for (i, cell) in got.iter().enumerate() {
        let (col, row) = (i % cols, i / cols);
        let expected = expected(col, row);
        assert!(
            (cell - expected).abs() < 1e-5,
            "pixel {col}, {row}: {cell} against {expected}"
        );
    }
}

async fn assert_box_sum(engine: &Engine, out: NodeId) {
    let (px0, py0, px1, py1) = (3usize, 5usize, 61usize, 47usize);
    let got = pull(engine, out, window(px0, py0, px1, py1), CELL).await;
    assert_close(&got, px1 - px0, |col, row| {
        let (c, r) = ((col + px0) as isize, (row + py0) as isize);
        (-1..=1)
            .flat_map(|dy| (-1..=1).map(move |dx| normalized(c + dx, r + dy)))
            .sum()
    });
}

#[tokio::test]
async fn cropped_windows_match_the_box_sum_across_chunk_seams() {
    let Some(model) = model("box_sum.onnx", 2, 0) else {
        return;
    };
    let (engine, out) = engine(model);
    assert_eq!(engine.caps(out).raster().chunk_px, (MODEL_PX - 4) as u32);
    assert_box_sum(&engine, out).await;
}

#[tokio::test]
async fn blended_windows_match_the_box_sum_across_chunk_seams() {
    let Some(model) = model("box_sum.onnx", 1, 4) else {
        return;
    };
    let (engine, out) = engine(model);
    assert_eq!(
        engine.caps(out).raster().chunk_px,
        (MODEL_PX - 2 - 4) as u32
    );
    assert_box_sum(&engine, out).await;
}

#[tokio::test]
async fn blended_output_is_the_same_however_it_is_pulled() {
    let Some(whole_model) = model("window_column.onnx", 1, 4) else {
        return;
    };
    let (engine, out) = engine(whole_model);
    let whole = pull(&engine, out, window(4, 4, 60, 44), CELL).await;

    let (engine, out) = engine_with("window_column.onnx", 1, 4);
    let cols = 56;
    for (x0, y0, x1, y1) in [
        (4, 4, 31, 23),
        (31, 4, 60, 23),
        (4, 23, 31, 44),
        (31, 23, 60, 44),
    ] {
        let part = pull(&engine, out, window(x0, y0, x1, y1), CELL).await;
        for row in y0..y1 {
            for col in x0..x1 {
                let from_part = part[(row - y0) * (x1 - x0) + (col - x0)];
                let from_whole = whole[(row - 4) * cols + (col - 4)];
                assert_eq!(
                    from_part.to_bits(),
                    from_whole.to_bits(),
                    "pixel {col}, {row}"
                );
            }
        }
    }
}

fn engine_with(name: &str, halo: u32, overlap: u32) -> (Engine, NodeId) {
    engine(model(name, halo, overlap).unwrap())
}

fn largest_step_along_rows(values: &[f64], cols: usize) -> f64 {
    values
        .chunks(cols)
        .flat_map(|row| row.windows(2).map(|pair| (pair[1] - pair[0]).abs()))
        .fold(0.0, f64::max)
}

#[tokio::test]
async fn blending_removes_the_jump_at_window_edges() {
    let Some(cropped_model) = model("window_column.onnx", 1, 0) else {
        return;
    };
    let bbox = window(8, 8, 56, 40);
    let cols = 48;

    let (engine, out) = engine(cropped_model);
    let cropped = pull(&engine, out, bbox, CELL).await;
    let (engine, out) = engine_with("window_column.onnx", 1, 4);
    let blended = pull(&engine, out, bbox, CELL).await;

    assert!(largest_step_along_rows(&cropped, cols) > 10.0);
    assert!(largest_step_along_rows(&blended, cols) < 2.0);
}

#[tokio::test]
async fn pulls_coarser_than_twice_the_model_resolution_are_nodata() {
    for overlap in [0, 4] {
        let Some(model) = model("box_sum.onnx", 1, overlap) else {
            return;
        };
        let (engine, out) = engine(model);
        let coarse = pull(&engine, out, window(0, 0, W, H), 4.0 * CELL).await;
        assert!(coarse.iter().all(|v| v.is_nan()), "overlap {overlap}");
        let at_limit = pull(&engine, out, window(8, 8, 56, 40), 2.0 * CELL).await;
        assert!(at_limit.iter().all(|v| v.is_finite()), "overlap {overlap}");
    }
}

#[tokio::test]
async fn a_model_with_two_inputs_reads_each_from_its_own_source() {
    let Some(model) = open(two_inputs_config(Provider::Cpu)) else {
        return;
    };
    let (engine, out) = engine_over(vec![src(), two_band_src()], model);
    let (px0, py0, px1, py1) = (5usize, 3usize, 59usize, 45usize);
    let got = pull(&engine, out, window(px0, py0, px1, py1), CELL).await;
    assert_close(&got, px1 - px0, |col, row| {
        let (col, row) = (col + px0, row + py0);
        let first = normalized(col as isize, row as isize);
        let second = (second_value(col, row) - 0.25) / 0.5;
        let third = (value(row, col) + 1.0) / 4.0;
        first + 10.0 * second + 100.0 * third
    });
}

#[tokio::test]
async fn a_model_given_the_wrong_number_of_inputs_fails_to_wire() {
    let Some(model) = open(two_inputs_config(Provider::Cpu)) else {
        return;
    };
    let mut g = Graph::new();
    let raster = g.add_source(Box::new(src()));
    let error = model.add_to(&mut g, &[raster]).unwrap_err();
    assert!(error.to_string().contains("takes 2 inputs"), "{error}");
}

#[tokio::test]
async fn an_upscaling_model_serves_a_finer_grid() {
    for overlap in [0, 4] {
        let Some(model) = model("upscale.onnx", 2, overlap) else {
            return;
        };
        let (engine, out) = engine(model);
        let stride_px = 2 * (MODEL_PX - 4 - overlap as usize);
        assert_eq!(engine.caps(out).raster().chunk_px, stride_px as u32);
        let got = pull(&engine, out, window(4, 4, 60, 44), CELL / 2.0).await;
        assert_eq!(got.len(), 112 * 80);
        assert_close(&got, 112, |col, row| {
            normalized((col / 2 + 4) as isize, (row / 2 + 4) as isize)
        });
    }
}

#[tokio::test]
async fn a_downscaling_model_serves_a_coarser_grid() {
    let Some(model) = model("downscale.onnx", 4, 0) else {
        return;
    };
    let (engine, out) = engine(model);
    assert_eq!(engine.caps(out).raster().chunk_px, 2);
    let got = pull(&engine, out, window(8, 8, 56, 40), 4.0 * CELL).await;
    assert_eq!(got.len(), 12 * 8);
    assert_close(&got, 12, |col, row| {
        let (x0, y0) = (8 + 4 * col as isize, 8 + 4 * row as isize);
        let sum: f64 = (0..4)
            .flat_map(|dy| (0..4).map(move |dx| normalized(x0 + dx, y0 + dy)))
            .sum();
        sum / 16.0
    });
}

#[tokio::test]
async fn a_halo_that_is_no_whole_number_of_output_pixels_is_refused() {
    let opened = OnnxModel::open(config("downscale.onnx", 2, 0, Provider::Cpu));
    let Err(error) = opened else {
        panic!("a 2 px halo over a 4 px output cell opened");
    };
    if error.to_string().contains("loading onnxruntime") {
        return;
    }
    assert!(error.to_string().contains("no whole number"), "{error}");
}

#[tokio::test]
async fn a_scene_model_gives_one_value_per_window() {
    let Some(model) = model("scene.onnx", 0, 0) else {
        return;
    };
    let (engine, out) = engine(model);
    let got = pull(&engine, out, window(0, 0, W, H), 16.0 * CELL).await;
    assert_eq!(got.len(), 4 * 3);
    assert_close(&got, 4, |col, row| {
        let (x0, y0) = (16 * col as isize, 16 * row as isize);
        let sum: f64 = (0..16)
            .flat_map(|dy| (0..16).map(move |dx| normalized(x0 + dx, y0 + dy)))
            .sum();
        sum / 256.0
    });
}

#[tokio::test]
async fn a_model_with_several_outputs_serves_the_named_one() {
    let unnamed = OnnxModel::open(config("two_outputs.onnx", 1, 0, Provider::Cpu));
    let Err(error) = unnamed else {
        panic!("a model with two outputs opened without an output name");
    };
    if error.to_string().contains("loading onnxruntime") {
        return;
    }
    assert!(
        error.to_string().contains("name the one to serve"),
        "{error}"
    );

    let Some(model) = open(OnnxModelConfig {
        head: ModelHead::Raster {
            output_name: Some("minus".into()),
        },
        ..config("two_outputs.onnx", 1, 0, Provider::Cpu)
    }) else {
        return;
    };
    let (engine, out) = engine(model);
    let got = pull(&engine, out, window(4, 4, 60, 44), CELL).await;
    assert_close(&got, 56, |col, row| {
        normalized((col + 4) as isize, (row + 4) as isize) - 1.0
    });
}

fn boxes_engine(model: OnnxModel, source: RasterSrc) -> (Engine, NodeId) {
    let mut g = Graph::new();
    let raster = g.add_source(Box::new(source));
    let boxes = model.add_to(&mut g, &[raster]).unwrap();
    (Engine::new(g, 64 << 20).unwrap(), boxes)
}

async fn pull_features(
    engine: &Engine,
    node: NodeId,
    bbox: Bbox,
    resolution: f64,
) -> Vec<VectorFeature> {
    let chunk = engine.pull(node, request(bbox, resolution)).await.unwrap();
    chunk.vector().unwrap().features.clone()
}

fn class_and_pixel_bounds(features: &[VectorFeature]) -> Vec<(i64, [i64; 4])> {
    let mut extents: Vec<(i64, [i64; 4])> = features
        .iter()
        .map(|feature| {
            let FeatureGeometry::Polygon(polygon) = &feature.geometry else {
                panic!("a box is a polygon, got {:?}", feature.geometry);
            };
            let coords = polygon.exterior().coords();
            let col = |x: f64| ((x - ORIGIN_X) / CELL).round() as i64;
            let row = |y: f64| ((ORIGIN_Y - y) / CELL).round() as i64;
            let cols = coords.iter().map(|c| col(c.x));
            let rows = coords.iter().map(|c| row(c.y));
            let class = feature.properties["class"].as_i64().unwrap();
            (
                class,
                [
                    cols.clone().min().unwrap(),
                    rows.clone().min().unwrap(),
                    cols.max().unwrap(),
                    rows.max().unwrap(),
                ],
            )
        })
        .collect();
    extents.sort();
    extents
}

#[tokio::test]
async fn boxes_are_kept_by_the_window_holding_their_centre_and_cut_at_chunk_edges() {
    let Some(model) = open(boxes_config(Provider::Cpu)) else {
        return;
    };
    let (engine, boxes) = boxes_engine(model, src());
    let chunk = pull_features(&engine, boxes, window(12, 12, 24, 24), CELL).await;
    assert_eq!(
        class_and_pixel_bounds(&chunk),
        vec![
            (1, [12, 12, 16, 16]),
            (4, [12, 14, 14, 18]),
            (4, [20, 14, 24, 18]),
        ]
    );
    let west = pull_features(&engine, boxes, window(0, 12, 12, 24), CELL).await;
    let west_piece = west
        .iter()
        .find(|feature| {
            class_and_pixel_bounds(std::slice::from_ref(feature)) == vec![(4, [8, 14, 12, 18])]
        })
        .expect("the west chunk keeps the box crossing into its east neighbour");
    let east_piece = chunk
        .iter()
        .find(|feature| {
            class_and_pixel_bounds(std::slice::from_ref(feature)) == vec![(4, [12, 14, 14, 18])]
        })
        .unwrap();
    assert_eq!(west_piece.id, east_piece.id);

    let coarse = pull_features(&engine, boxes, window(0, 0, W, H), 4.0 * CELL).await;
    assert!(coarse.is_empty());
}

#[cfg(feature = "cuda")]
fn cuda_device() -> Option<Arc<CudaDevice>> {
    match CudaDevice::open(0) {
        Ok(device) => Some(Arc::new(device)),
        Err(e) if std::env::var("GEOPLUMB_REQUIRE_CUDA").is_ok_and(|value| value == "1") => {
            panic!("GEOPLUMB_REQUIRE_CUDA is set: {e}")
        }
        Err(_) => None,
    }
}

#[cfg(feature = "cuda")]
fn holed(source: impl Fn(usize, usize) -> f64) -> Raster {
    band(|col, row| match (col + 3 * row) % 23 {
        0 => f64::NAN,
        _ => source(col, row),
    })
}

#[cfg(feature = "cuda")]
fn holed_sources(count: usize) -> Vec<RasterSrc> {
    let first = raster_src(vec![holed(value)]);
    let second = raster_src(vec![holed(second_value), holed(|col, row| value(row, col))]);
    [first, second].into_iter().take(count).collect()
}

#[cfg(feature = "cuda")]
fn cuda_engine(
    device: &Arc<CudaDevice>,
    config: OnnxModelConfig,
    inputs: usize,
) -> (Engine, NodeId, NodeId) {
    let model = OnnxModel::open(OnnxModelConfig {
        provider: Provider::Cuda(device.clone()),
        ..config
    })
    .unwrap();
    let mut g = Graph::with_cuda(device.clone(), 64 << 20);
    let sources: Vec<NodeId> = holed_sources(inputs)
        .into_iter()
        .map(|source| g.add_source(Box::new(source)))
        .collect();
    let windows = model.add_to(&mut g, &sources).unwrap();
    let out = g.add_transform(windows, Box::new(ToRaster));
    (Engine::new(g, 64 << 20).unwrap(), windows, out)
}

#[cfg(feature = "cuda")]
#[tokio::test]
async fn models_on_the_cuda_device_match_the_cpu_provider() {
    let Some(device) = cuda_device() else {
        return;
    };
    let cases = [
        (config("box_sum.onnx", 2, 0, Provider::Cpu), 1, 1.0),
        (config("box_sum.onnx", 1, 4, Provider::Cpu), 1, 1.0),
        (config("window_column.onnx", 1, 4, Provider::Cpu), 1, 1.0),
        (config("class_codes.onnx", 1, 0, Provider::Cpu), 1, 1.0),
        (config("upscale.onnx", 2, 4, Provider::Cpu), 1, 0.5),
        (config("downscale.onnx", 4, 0, Provider::Cpu), 1, 4.0),
        (config("scene.onnx", 0, 0, Provider::Cpu), 1, 16.0),
        (two_inputs_config(Provider::Cpu), 2, 1.0),
    ];
    for (config, inputs, scale) in cases {
        let name = config.path.display().to_string();
        let (cuda_engine, windows, cuda_out) = cuda_engine(&device, config.clone(), inputs);
        assert_eq!(cuda_engine.caps(windows).tensor().domain, Domain::Cuda);

        let mut g = Graph::new();
        let sources: Vec<NodeId> = holed_sources(inputs)
            .into_iter()
            .map(|source| g.add_source(Box::new(source)))
            .collect();
        let scores = open(config).unwrap().add_to(&mut g, &sources).unwrap();
        let cpu_out = g.add_transform(scores, Box::new(ToRaster));
        let cpu_engine = Engine::new(g, 64 << 20).unwrap();

        for (bbox, resolution) in [
            (window(16, 16, 48, 32), CELL * scale),
            (window(0, 0, W, H), 4.0 * CELL * scale),
        ] {
            let on_cuda = pull(&cuda_engine, cuda_out, bbox, resolution).await;
            let on_cpu = pull(&cpu_engine, cpu_out, bbox, resolution).await;
            for (i, (a, b)) in on_cuda.iter().zip(&on_cpu).enumerate() {
                assert!(
                    (a - b).abs() < 1e-4 || (a.is_nan() && b.is_nan()),
                    "{name} pixel {i}: cuda {a} against cpu {b}"
                );
            }
        }
    }
}

#[cfg(feature = "cuda")]
#[tokio::test]
async fn boxes_on_the_cuda_device_match_the_cpu_provider() {
    let Some(device) = cuda_device() else {
        return;
    };
    let model = OnnxModel::open(boxes_config(Provider::Cuda(device.clone()))).unwrap();
    let mut g = Graph::with_cuda(device, 64 << 20);
    let raster = g.add_source(Box::new(holed_sources(1).remove(0)));
    let on_device = model.add_to(&mut g, &[raster]).unwrap();
    let cuda_engine = Engine::new(g, 64 << 20).unwrap();
    let (cpu_engine, on_cpu) = boxes_engine(
        open(boxes_config(Provider::Cpu)).unwrap(),
        holed_sources(1).remove(0),
    );

    let bbox = window(0, 0, W, H);
    let from_cuda = pull_features(&cuda_engine, on_device, bbox, CELL).await;
    let from_cpu = pull_features(&cpu_engine, on_cpu, bbox, CELL).await;
    assert!(!from_cpu.is_empty());
    assert_eq!(
        class_and_pixel_bounds(&from_cuda),
        class_and_pixel_bounds(&from_cpu)
    );
}

fn class_parts_and_pixel_area(features: &[VectorFeature]) -> Vec<(i64, usize, i64)> {
    let mut parts: Vec<(i64, usize, i64)> = features
        .iter()
        .map(|feature| {
            let (parts, area) = match &feature.geometry {
                FeatureGeometry::Polygon(polygon) => (1, polygon.area()),
                FeatureGeometry::MultiPolygon(polygons) => {
                    (polygons.polygons().len(), polygons.area())
                }
                other => panic!("an instance is a polygon or multipolygon, got {other:?}"),
            };
            let class = feature.properties["class"].as_i64().unwrap();
            (class, parts, (area / (CELL * CELL)).round() as i64)
        })
        .collect();
    parts.sort();
    parts
}

#[tokio::test]
async fn instances_are_their_mask_outlines_kept_by_the_centre_window_and_cut_at_chunk_edges() {
    let Some(model) = open(instances_config(Provider::Cpu)) else {
        return;
    };
    let (engine, instances) = boxes_engine(model, src());
    let chunk = pull_features(&engine, instances, window(12, 12, 24, 24), CELL).await;
    assert_eq!(
        class_parts_and_pixel_area(&chunk),
        vec![(1, 1, 20), (2, 2, 5), (3, 1, 8), (3, 1, 16)]
    );
    let west = pull_features(&engine, instances, window(0, 12, 12, 24), CELL).await;
    let piece_with_area = |features: &[VectorFeature], area: i64| {
        features
            .iter()
            .find(|feature| {
                class_parts_and_pixel_area(std::slice::from_ref(feature)) == vec![(3, 1, area)]
            })
            .unwrap()
            .id
    };
    assert_eq!(piece_with_area(&west, 16), piece_with_area(&chunk, 8));
}

#[cfg(feature = "cuda")]
#[tokio::test]
async fn instances_on_the_cuda_device_match_the_cpu_provider() {
    let Some(device) = cuda_device() else {
        return;
    };
    let model = OnnxModel::open(instances_config(Provider::Cuda(device.clone()))).unwrap();
    let mut g = Graph::with_cuda(device, 64 << 20);
    let raster = g.add_source(Box::new(holed_sources(1).remove(0)));
    let on_device = model.add_to(&mut g, &[raster]).unwrap();
    let cuda_engine = Engine::new(g, 64 << 20).unwrap();
    let (cpu_engine, on_cpu) = boxes_engine(
        open(instances_config(Provider::Cpu)).unwrap(),
        holed_sources(1).remove(0),
    );

    let bbox = window(0, 0, W, H);
    let from_cuda = pull_features(&cuda_engine, on_device, bbox, CELL).await;
    let from_cpu = pull_features(&cpu_engine, on_cpu, bbox, CELL).await;
    assert!(!from_cpu.is_empty());
    assert_eq!(
        class_parts_and_pixel_area(&from_cuda),
        class_parts_and_pixel_area(&from_cpu)
    );
}

const DAY_MS: i64 = 86_400_000;

fn dated_value(col: usize, row: usize, day: i64) -> f64 {
    value(col, row) + 0.25 * day as f64
}

struct PullDayOffsetSrc(RasterSrc);

impl Source for PullDayOffsetSrc {
    fn identity(&self) -> String {
        format!("PullDayOffsetSrc {}", self.0.identity())
    }

    fn constraint(&self) -> Constraint {
        self.0.constraint()
    }

    fn grid(&self) -> GridSpec {
        self.0.grid()
    }

    fn time_varying(&self) -> bool {
        true
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        Box::pin(async move {
            let day = req.time.expect("a dated pull has a time").start_ms / DAY_MS;
            let chunk = self.0.read(req).await?.into_raster()?;
            let mut band = chunk
                .bands
                .band(0)
                .unwrap()
                .to_raster()
                .unwrap()
                .into_owned();
            for v in band.data_mut() {
                *v += 0.25 * day as f64;
            }
            Ok(Chunk::Raster(RasterChunk {
                bands: RasterBands::from_rasters(vec![band])?,
                ..chunk
            }))
        })
    }
}

fn dates_engine(graph: Graph, model: OnnxModel, source: RasterSrc) -> (Engine, NodeId) {
    let mut graph = graph;
    let dated = graph.add_source(Box::new(PullDayOffsetSrc(source)));
    let scores = model.add_to(&mut graph, &[dated]).unwrap();
    let out = graph.add_transform(scores, Box::new(ToRaster));
    (Engine::new(graph, 64 << 20).unwrap(), out)
}

async fn pull_three_days(engine: &Engine, node: NodeId) -> Vec<f64> {
    let req = WindowReq {
        time: Some(TimeInterval::new(0, 3 * DAY_MS)),
        ..request(window(4, 4, 60, 44), CELL)
    };
    first_band(engine.pull(node, req).await.unwrap())
}

#[tokio::test]
async fn a_model_over_dates_gets_one_pull_per_date() {
    let Some(model) = model("dates.onnx", 2, 0) else {
        return;
    };
    let (engine, out) = dates_engine(Graph::new(), model, src());
    let got = pull_three_days(&engine, out).await;
    assert_close(&got, 56, |col, row| {
        let (col, row) = (col + 4, row + 4);
        let normalized = |day: i64| {
            (dated_value(col, row, day) - f64::from(MEAN)) / f64::from(STANDARD_DEVIATION)
        };
        normalized(0) + 10.0 * normalized(1) + 100.0 * normalized(2)
    });
}

#[cfg(feature = "cuda")]
#[tokio::test]
async fn a_model_over_dates_on_the_cuda_device_matches_the_cpu_provider() {
    let Some(device) = cuda_device() else {
        return;
    };
    let on_device =
        OnnxModel::open(config("dates.onnx", 2, 0, Provider::Cuda(device.clone()))).unwrap();
    let source = || holed_sources(1).remove(0);
    let (cuda_engine, cuda_out) =
        dates_engine(Graph::with_cuda(device, 64 << 20), on_device, source());
    let (cpu_engine, cpu_out) = dates_engine(
        Graph::new(),
        open(config("dates.onnx", 2, 0, Provider::Cpu)).unwrap(),
        source(),
    );
    let on_cuda = pull_three_days(&cuda_engine, cuda_out).await;
    let on_cpu = pull_three_days(&cpu_engine, cpu_out).await;
    assert!(on_cpu.iter().any(|v| v.is_nan()) && on_cpu.iter().any(|v| v.is_finite()));
    for (i, (a, b)) in on_cuda.iter().zip(&on_cpu).enumerate() {
        assert!(
            (a - b).abs() < 1e-4 || (a.is_nan() && b.is_nan()),
            "pixel {i}: cuda {a} against cpu {b}"
        );
    }
}
