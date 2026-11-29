#![cfg(feature = "onnx")]

use std::path::PathBuf;
#[cfg(feature = "cuda")]
use std::sync::Arc;

#[cfg(feature = "cuda")]
use geoplumb::caps::Domain;
use geoplumb::caps::ValueKind;
#[cfg(feature = "cuda")]
use geoplumb::cuda::CudaDevice;
use geoplumb::elements::{OnnxModel, OnnxModelConfig, Provider, RasterSrc, ToRaster};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, Raster};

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

fn src() -> RasterSrc {
    raster_src(
        (0..H)
            .flat_map(|row| (0..W).map(move |col| value(col, row)))
            .collect(),
    )
}

fn raster_src(data: Vec<f64>) -> RasterSrc {
    let band = Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap();
    RasterSrc::new(
        BandedRaster::new(vec![band]).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::WGS84,
        ValueKind::Continuous,
    )
}

fn window(px0: usize, py0: usize, px1: usize, py1: usize) -> Bbox {
    Bbox {
        min_x: ORIGIN_X + px0 as f64 * CELL,
        max_x: ORIGIN_X + px1 as f64 * CELL,
        max_y: ORIGIN_Y - py0 as f64 * CELL,
        min_y: ORIGIN_Y - py1 as f64 * CELL,
    }
}

fn config(name: &str, halo: u32, overlap: u32, provider: Provider) -> OnnxModelConfig {
    OnnxModelConfig {
        path: PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("tests/onnx_fixture")
            .join(name),
        provider,
        mean: vec![MEAN],
        standard_deviation: vec![STANDARD_DEVIATION],
        halo,
        overlap,
        resolution: CELL,
    }
}

fn model(name: &str, halo: u32, overlap: u32) -> Option<OnnxModel> {
    match OnnxModel::open(config(name, halo, overlap, Provider::Cpu)) {
        Ok(model) => Some(model),
        Err(e) if std::env::var("GEOPLUMB_REQUIRE_ONNX").is_ok_and(|value| value == "1") => {
            panic!("GEOPLUMB_REQUIRE_ONNX is set: {e}")
        }
        Err(e) if e.to_string().contains("loading onnxruntime") => None,
        Err(e) => panic!("{e}"),
    }
}

fn engine(model: OnnxModel) -> (Engine, NodeId) {
    let mut g = Graph::new();
    let raster = g.add_source(Box::new(src()));
    let scores = model.add_to(&mut g, raster);
    let out = g.add_transform(scores, Box::new(ToRaster));
    (Engine::new(g, 64 << 20).unwrap(), out)
}

async fn pull(engine: &Engine, node: NodeId, bbox: Bbox, resolution: f64) -> Vec<f64> {
    let chunk = engine
        .pull(
            node,
            WindowReq {
                bbox,
                resolution,
                time: None,
            },
        )
        .await
        .unwrap();
    chunk
        .raster()
        .unwrap()
        .bands
        .band(0)
        .unwrap()
        .to_raster()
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

async fn assert_box_sum(engine: &Engine, out: NodeId) {
    let (px0, py0, px1, py1) = (3usize, 5usize, 61usize, 47usize);
    let got = pull(engine, out, window(px0, py0, px1, py1), CELL).await;
    let cols = px1 - px0;
    for row in py0..py1 {
        for col in px0..px1 {
            let (c, r) = (col as isize, row as isize);
            let expected: f64 = (-1..=1)
                .flat_map(|dy| (-1..=1).map(move |dx| normalized(c + dx, r + dy)))
                .sum();
            let cell = got[(row - py0) * cols + (col - px0)];
            assert!(
                (cell - expected).abs() < 1e-5,
                "pixel {col}, {row}: {cell} against {expected}"
            );
        }
    }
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

#[cfg(feature = "cuda")]
fn cuda_model(name: &str, halo: u32, overlap: u32) -> Option<(OnnxModel, Arc<CudaDevice>)> {
    let opened = CudaDevice::open(0).map(Arc::new).and_then(|device| {
        let provider = Provider::Cuda(device.clone());
        OnnxModel::open(config(name, halo, overlap, provider)).map(|model| (model, device))
    });
    match opened {
        Ok(opened) => Some(opened),
        Err(e) if std::env::var("GEOPLUMB_REQUIRE_CUDA").is_ok_and(|value| value == "1") => {
            panic!("GEOPLUMB_REQUIRE_CUDA is set: {e}")
        }
        Err(_) => None,
    }
}

#[cfg(feature = "cuda")]
#[tokio::test]
async fn models_on_the_cuda_device_match_the_cpu_provider() {
    let holed = || {
        raster_src(
            (0..H)
                .flat_map(|row| {
                    (0..W).map(move |col| match (col + 3 * row) % 23 {
                        0 => f64::NAN,
                        _ => value(col, row),
                    })
                })
                .collect(),
        )
    };
    for (name, halo, overlap) in [
        ("box_sum.onnx", 2, 0),
        ("box_sum.onnx", 1, 4),
        ("window_column.onnx", 1, 4),
        ("class_codes.onnx", 1, 0),
    ] {
        let Some((on_device, device)) = cuda_model(name, halo, overlap) else {
            return;
        };
        let mut g = Graph::with_cuda(device, 64 << 20);
        let raster = g.add_source(Box::new(holed()));
        let scores = on_device.add_to(&mut g, raster);
        let cuda_out = g.add_transform(scores, Box::new(ToRaster));
        let cuda_engine = Engine::new(g, 64 << 20).unwrap();
        assert_eq!(cuda_engine.caps(scores).tensor().domain, Domain::Cuda);

        let mut g = Graph::new();
        let raster = g.add_source(Box::new(holed()));
        let scores = model(name, halo, overlap).unwrap().add_to(&mut g, raster);
        let cpu_out = g.add_transform(scores, Box::new(ToRaster));
        let cpu_engine = Engine::new(g, 64 << 20).unwrap();

        for (bbox, resolution) in [
            (window(4, 4, 60, 44), CELL),
            (window(0, 0, W, H), 4.0 * CELL),
        ] {
            let on_cuda = pull(&cuda_engine, cuda_out, bbox, resolution).await;
            let on_cpu = pull(&cpu_engine, cpu_out, bbox, resolution).await;
            for (i, (a, b)) in on_cuda.iter().zip(&on_cpu).enumerate() {
                assert!(
                    (a - b).abs() < 1e-4 || (a.is_nan() && b.is_nan()),
                    "{name} overlap {overlap} pixel {i}: cuda {a} against cpu {b}"
                );
            }
        }
        let fine = pull(&cpu_engine, cpu_out, window(4, 4, 60, 44), CELL).await;
        assert!(
            fine.iter().any(|v| v.is_nan()) && fine.iter().any(|v| v.is_finite()),
            "{name}: the holes never reached the window"
        );
    }
}
