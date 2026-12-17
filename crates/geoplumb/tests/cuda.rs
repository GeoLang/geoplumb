#![cfg(feature = "cuda")]

use std::sync::Arc;

use geoplumb::caps::{
    CapsPattern, CapsSet, Constraint, Domain, SetField, TensorPattern, ValueKind,
};
use geoplumb::cuda::CudaDevice;
use geoplumb::element::Transform;
use geoplumb::elements::{ClassRule, RasterSrc, ToClasses, ToRaster, ToTensor};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, Raster};

const W: usize = 128;
const H: usize = 96;
const CELL: f64 = 1.0 / 1024.0;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;
const CHANNELS: usize = 3;
const TILE_PX: u32 = 16;

fn device() -> Option<Arc<CudaDevice>> {
    match CudaDevice::open(0) {
        Ok(device) => Some(Arc::new(device)),
        Err(e) if std::env::var("GEOPLUMB_REQUIRE_CUDA").is_ok_and(|value| value == "1") => {
            panic!("GEOPLUMB_REQUIRE_CUDA is set: {e}")
        }
        Err(_) => None,
    }
}

fn holed_src(band_count: usize) -> RasterSrc {
    let bands: Vec<Raster> = (0..band_count)
        .map(|b| {
            let mut data = Vec::with_capacity(W * H);
            for row in 0..H {
                for col in 0..W {
                    let hole = (col + 3 * row) % 41 == 0;
                    data.push(if hole {
                        f64::NAN
                    } else {
                        (b * W * H + row * W + col) as f64
                    });
                }
            }
            Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap()
        })
        .collect();
    RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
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

struct HaloCrop {
    domain: Domain,
}

impl Transform for HaloCrop {
    fn identity(&self) -> String {
        format!("HaloCrop domain={:?}", self.domain)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::one(CapsPattern::Tensor(TensorPattern {
            chunk_px: SetField::one(TILE_PX),
            domain: SetField::one(self.domain),
            ..TensorPattern::default()
        })))
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        Ok(out.with_window(out.bbox.expand(out.resolution), out.resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        Ok(Chunk::Tensor(input.tensor()?.crop_to(&out.bbox)?))
    }
}

struct Chain {
    crop: NodeId,
    raster: NodeId,
}

fn chain(graph: &mut Graph, domain: Domain) -> Chain {
    let source = graph.add_source(Box::new(holed_src(CHANNELS)));
    let tensor = graph.add_transform(
        source,
        Box::new(ToTensor {
            scales: vec![1.0; CHANNELS],
            offsets: vec![0.0; CHANNELS],
        }),
    );
    let crop = graph.add_transform(tensor, Box::new(HaloCrop { domain }));
    let raster = graph.add_transform(crop, Box::new(ToRaster));
    Chain { crop, raster }
}

fn seam_request() -> WindowReq {
    WindowReq {
        bbox: window(8, 8, 88, 72),
        resolution: CELL,
        time: None,
    }
}

async fn pulled_bands(engine: &Engine, node: NodeId) -> Vec<Vec<f64>> {
    let raster = engine
        .pull(node, seam_request())
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    (0..CHANNELS)
        .map(|c| {
            raster
                .bands
                .band(c)
                .unwrap()
                .to_raster()
                .unwrap()
                .data()
                .to_vec()
        })
        .collect()
}

#[tokio::test]
async fn device_crop_and_stitch_match_the_system_path_bit_for_bit() {
    let Some(device) = device() else {
        return;
    };
    let mut g = Graph::new();
    let system_nodes = chain(&mut g, Domain::System);
    let system = Engine::new(g, 64 << 20).unwrap();
    let mut g = Graph::with_cuda(device, 64 << 20);
    let cuda_nodes = chain(&mut g, Domain::Cuda);
    let cuda = Engine::new(g, 64 << 20).unwrap();
    assert_eq!(cuda.caps(cuda_nodes.crop).tensor().domain, Domain::Cuda);

    let want = pulled_bands(&system, system_nodes.raster).await;
    let got = pulled_bands(&cuda, cuda_nodes.raster).await;
    let mut nan_cells = 0;
    for (c, (got, want)) in got.iter().zip(&want).enumerate() {
        for (i, (x, y)) in got.iter().zip(want).enumerate() {
            assert!(
                x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()),
                "channel {c} cell {i}: cuda {x} vs system {y}"
            );
            nan_cells += usize::from(y.is_nan());
        }
    }
    assert!(nan_cells > 0, "the holes never reached the window");
}

#[tokio::test]
async fn cuda_chunks_count_against_the_gpu_budget() {
    let Some(device) = device() else {
        return;
    };
    let tile_bytes = CHANNELS * (TILE_PX * TILE_PX) as usize * size_of::<f32>();
    let budget = 4 * tile_bytes;
    let mut g = Graph::with_cuda(device, budget);
    let nodes = chain(&mut g, Domain::Cuda);
    let engine = Engine::new(g, 64 << 20).unwrap();
    engine.pull(nodes.raster, seam_request()).await.unwrap();
    let gpu_bytes = engine.gpu_bytes();
    assert!(
        gpu_bytes > 0 && gpu_bytes <= budget,
        "{gpu_bytes} gpu bytes cached against a {budget} byte budget"
    );
}

fn classes_chain(
    graph: &mut Graph,
    domain: Domain,
    to_tensor: ToTensor,
    rule: ClassRule,
) -> NodeId {
    let source = graph.add_source(Box::new(holed_src(to_tensor.scales.len())));
    let tensor = graph.add_transform(source, Box::new(to_tensor));
    let crop = graph.add_transform(tensor, Box::new(HaloCrop { domain }));
    graph.add_transform(crop, Box::new(ToClasses { rule }))
}

async fn pulled_classes(engine: &Engine, node: NodeId) -> Vec<f64> {
    let raster = engine
        .pull(node, seam_request())
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    raster
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .to_vec()
}

#[tokio::test]
async fn classes_on_the_device_match_the_system_path_without_a_download() {
    let Some(device) = device() else {
        return;
    };
    let cells = (W * H) as f32;
    // band b has the value b * W * H plus the cell index
    let cases = || {
        [
            (
                ToTensor {
                    scales: vec![1.0, -1.0, 0.0],
                    offsets: vec![0.0, 2.0 * cells, cells / 2.0],
                },
                ClassRule::Argmax,
            ),
            (
                ToTensor {
                    scales: vec![-1.0],
                    offsets: vec![cells / 2.0],
                },
                ClassRule::SigmoidThreshold(0.5),
            ),
            (
                ToTensor {
                    scales: vec![0.0],
                    offsets: vec![7.0],
                },
                ClassRule::Codes,
            ),
        ]
    };
    for ((system_tensor, rule), (cuda_tensor, _)) in cases().into_iter().zip(cases()) {
        let mut g = Graph::new();
        let system_classes = classes_chain(&mut g, Domain::System, system_tensor, rule);
        let system = Engine::new(g, 64 << 20).unwrap();
        let mut g = Graph::with_cuda(device.clone(), 64 << 20);
        let cuda_classes = classes_chain(&mut g, Domain::Cuda, cuda_tensor, rule);
        let cuda = Engine::new(g, 64 << 20).unwrap();
        assert_eq!(
            cuda.node_count(),
            system.node_count() + 1,
            "{rule:?}: the cuda graph splices more than its upload"
        );

        let want = pulled_classes(&system, system_classes).await;
        let got = pulled_classes(&cuda, cuda_classes).await;
        for (i, (x, y)) in got.iter().zip(&want).enumerate() {
            assert!(
                x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan()),
                "{rule:?} cell {i}: cuda {x} vs system {y}"
            );
        }
        assert!(
            want.iter().any(|class| class.is_nan()),
            "{rule:?}: no holes"
        );
        let expected: &[f64] = match rule {
            ClassRule::Codes => &[7.0],
            _ => &[0.0, 1.0],
        };
        for class in expected {
            assert!(want.contains(class), "{rule:?}: no class {class}");
        }
    }
}
