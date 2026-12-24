use std::num::NonZeroUsize;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use geoplumb::caps::{CapsSet, Constraint, ValueKind};
use geoplumb::element::Transform;
use geoplumb::elements::RasterSrc;
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, Raster};

const CHUNK_PX: usize = 256;

#[derive(Clone, Default)]
struct Computes {
    running: Arc<AtomicUsize>,
    most_running: Arc<AtomicUsize>,
    finished: Arc<AtomicUsize>,
}

struct SlowHaloCopy {
    input_extent: Bbox,
    computes: Computes,
    duration: Duration,
}

impl Transform for SlowHaloCopy {
    fn identity(&self) -> String {
        "SlowHaloCopy".into()
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::any_raster())
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        let halo = out.bbox.expand(out.resolution);
        let window = halo.intersection(&self.input_extent).unwrap();
        Ok(out.with_window(window, out.resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        let running = self.computes.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.computes
            .most_running
            .fetch_max(running, Ordering::SeqCst);
        std::thread::sleep(self.duration);
        self.computes.running.fetch_sub(1, Ordering::SeqCst);
        self.computes.finished.fetch_add(1, Ordering::SeqCst);
        Ok(Chunk::Raster(input.raster()?.crop_to(&out.bbox)))
    }
}

struct Chain {
    engine: Arc<Engine>,
    last: NodeId,
    window: WindowReq,
    computes: Computes,
}

fn cell_value(index: usize) -> f64 {
    index as f64
}

fn chain(depth: usize, chunks_per_side: usize, duration: Duration, cache_bytes: usize) -> Chain {
    let side = chunks_per_side * CHUNK_PX;
    let extent = Bbox::new(0.0, 0.0, side as f64, side as f64);
    let values = (0..side * side).map(cell_value).collect();
    let raster = Raster::from_vec(side, side, values, 1.0, f64::NAN).unwrap();
    let computes = Computes::default();
    let mut graph = Graph::new();
    let mut last = graph.add_source(Box::new(RasterSrc::new(
        BandedRaster::new(vec![raster]).unwrap(),
        0.0,
        side as f64,
        Crs::web_mercator(),
        ValueKind::Continuous,
    )));
    for _ in 0..depth {
        last = graph.add_transform(
            last,
            Box::new(SlowHaloCopy {
                input_extent: extent,
                computes: computes.clone(),
                duration,
            }),
        );
    }
    Chain {
        engine: Arc::new(Engine::new(graph, cache_bytes).unwrap()),
        last,
        window: WindowReq {
            bbox: extent,
            resolution: 1.0,
            time: None,
        },
        computes,
    }
}

fn cores() -> usize {
    std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_pull_computes_no_more_chunks_at_once_than_there_are_cores() {
    let chunks_per_side = (4 * cores()).isqrt() + 1;
    let chain = chain(1, chunks_per_side, Duration::from_millis(500), usize::MAX);
    chain.engine.pull(chain.last, chain.window).await.unwrap();
    assert_eq!(
        chain.computes.finished.load(Ordering::SeqCst),
        chunks_per_side * chunks_per_side
    );
    let most_running = chain.computes.most_running.load(Ordering::SeqCst);
    assert!(
        most_running <= cores(),
        "{most_running} chunks computed at once on {} cores",
        cores()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_pulls_finish_through_a_graph_deeper_than_the_bound() {
    let depth = cores() + 4;
    let chunks_per_side = 3;
    let chain = chain(depth, chunks_per_side, Duration::from_millis(1), usize::MAX);
    let pulls = (0..2 * cores()).map(|_| {
        let engine = Arc::clone(&chain.engine);
        let (last, window) = (chain.last, chain.window);
        tokio::spawn(async move { engine.pull(last, window).await })
    });
    let pulled = tokio::time::timeout(
        Duration::from_secs(120),
        futures::future::try_join_all(pulls),
    )
    .await
    .expect("the pulls wait on each other forever")
    .unwrap();
    for chunk in pulled {
        let raster = chunk.unwrap().into_raster().unwrap();
        let values = raster.bands.band(0).unwrap().to_raster().unwrap();
        assert!(
            values
                .data()
                .iter()
                .enumerate()
                .all(|(index, value)| *value == cell_value(index))
        );
    }
    assert_eq!(
        chain.computes.finished.load(Ordering::SeqCst),
        depth * chunks_per_side * chunks_per_side
    );
}

#[tokio::test]
async fn a_waiting_pull_gets_a_chunk_the_cache_has_no_room_for() {
    let chain = chain(1, 1, Duration::from_millis(100), 0);
    let pull = || chain.engine.pull(chain.last, chain.window);
    let (first, waiting) = tokio::join!(pull(), pull());
    first.unwrap();
    waiting.unwrap();
    assert_eq!(chain.computes.finished.load(Ordering::SeqCst), 1);
}
