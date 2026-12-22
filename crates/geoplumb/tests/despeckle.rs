use geoplumb::caps::{CapsPattern, CapsSet, Constraint, RasterPattern, SetField, ValueKind};
use geoplumb::element::Transform;
use geoplumb::elements::{Despeckle, RasterSrc};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId, RasterChunk, WindowReq};
use terrano_core::{BandedRaster, DespeckleFilter, Raster, despeckle};

const SIDE: usize = 192;
const PIXEL: f64 = 10.0;
const LEFT: f64 = 400_000.0;
const TOP: f64 = 5_200_000.0;

const FILTERS: [DespeckleFilter; 4] = [
    DespeckleFilter::Lee { looks: 4.0 },
    DespeckleFilter::Kuan { looks: 4.0 },
    DespeckleFilter::Frost { deramp: 0.5 },
    DespeckleFilter::GammaMap { looks: 4.0 },
];

fn power(col: usize, row: usize) -> f64 {
    let (x, y) = (col as f64, row as f64);
    0.1 * (1.0 + 0.8 * (x * 2.3 + y * 1.7).sin() * (x * 0.9 - y * 3.1).cos())
}

fn source() -> RasterSrc {
    let cells = (0..SIDE * SIDE)
        .map(|index| power(index % SIDE, index / SIDE))
        .collect();
    let raster = Raster::from_vec(SIDE, SIDE, cells, PIXEL, f64::NAN).unwrap();
    RasterSrc::new(
        BandedRaster::new(vec![raster]).unwrap(),
        LEFT,
        TOP,
        Crs::parse("EPSG:32632").unwrap(),
        ValueKind::Continuous,
    )
}

fn window(first: usize, end: usize, resolution: f64) -> WindowReq {
    WindowReq {
        bbox: Bbox::new(
            LEFT + first as f64 * resolution,
            TOP - end as f64 * resolution,
            LEFT + end as f64 * resolution,
            TOP - first as f64 * resolution,
        ),
        resolution,
        time: None,
    }
}

fn despeckled(filter: DespeckleFilter, radius: u32) -> (Graph, NodeId) {
    let mut graph = Graph::new();
    let source = graph.add_source(Box::new(source()));
    let node = graph.add_transform(source, Box::new(Despeckle::new(filter, radius).unwrap()));
    (graph, node)
}

async fn cells((graph, node): (Graph, NodeId), req: WindowReq) -> Vec<f64> {
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let chunk: RasterChunk = engine.pull(node, req).await.unwrap().into_raster().unwrap();
    let raster = chunk.bands.band(0).unwrap().to_raster().unwrap();
    raster.data().to_vec()
}

#[tokio::test]
async fn looks_grow_by_the_number_of_pixels_each_coarser_level_averages() {
    const COARSE_SIDE: usize = SIDE / 4;
    let averaged = (0..COARSE_SIDE * COARSE_SIDE)
        .map(|index| {
            let (first_col, first_row) = (index % COARSE_SIDE * 4, index / COARSE_SIDE * 4);
            let block = (0..16).map(|i| power(first_col + i % 4, first_row + i / 4));
            block.sum::<f64>() / 16.0
        })
        .collect();
    let averaged =
        Raster::from_vec(COARSE_SIDE, COARSE_SIDE, averaged, 4.0 * PIXEL, f64::NAN).unwrap();
    for (filter, filter_at_level_2) in [
        (
            DespeckleFilter::Lee { looks: 4.0 },
            DespeckleFilter::Lee { looks: 64.0 },
        ),
        (
            DespeckleFilter::Kuan { looks: 4.0 },
            DespeckleFilter::Kuan { looks: 64.0 },
        ),
        (
            DespeckleFilter::GammaMap { looks: 4.0 },
            DespeckleFilter::GammaMap { looks: 64.0 },
        ),
        (
            DespeckleFilter::Frost { deramp: 0.5 },
            DespeckleFilter::Frost { deramp: 0.5 },
        ),
    ] {
        let got = cells(despeckled(filter, 1), window(0, COARSE_SIDE, 4.0 * PIXEL)).await;
        let expected = despeckle(&averaged, 1, filter_at_level_2).unwrap();
        for (index, (got, expected)) in got.iter().zip(expected.data()).enumerate() {
            assert!(
                (got - expected).abs() < 1e-12,
                "{filter:?} cell {index}: {got}, expected {expected}"
            );
        }
    }
}

struct SmallChunks;

impl Transform for SmallChunks {
    fn identity(&self) -> String {
        "SmallChunks".into()
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::one(CapsPattern::Raster(RasterPattern {
            chunk_px: SetField::one(16),
            ..RasterPattern::default()
        })))
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        Ok(Chunk::Raster(input.raster()?.crop_to(&out.bbox)))
    }
}

#[tokio::test]
async fn small_tiles_equal_the_kernel_over_the_whole_raster() {
    const RADIUS: u32 = 3;
    let (first, end) = (32, 112);
    let whole = (0..SIDE * SIDE)
        .map(|index| power(index % SIDE, index / SIDE))
        .collect();
    let whole = Raster::from_vec(SIDE, SIDE, whole, PIXEL, f64::NAN).unwrap();
    for filter in FILTERS {
        let (mut graph, node) = despeckled(filter, RADIUS);
        graph.add_transform(node, Box::new(SmallChunks));
        let tiled = cells((graph, node), window(first, end, PIXEL)).await;
        let kernel = despeckle(&whole, RADIUS as usize, filter).unwrap();
        let expected: Vec<f64> = (first..end)
            .flat_map(|row| (first..end).map(move |col| (row, col)))
            .map(|(row, col)| kernel.get(row, col).unwrap())
            .collect();
        assert_eq!(tiled, expected, "{filter:?}");
    }
}

#[test]
fn looks_and_deramp_of_zero_are_refused_before_any_tile() {
    for (filter, name) in [
        (DespeckleFilter::Lee { looks: 0.0 }, "looks"),
        (DespeckleFilter::Frost { deramp: 0.0 }, "deramp"),
    ] {
        let error = Despeckle::new(filter, 1).err().unwrap().to_string();
        assert!(error.contains(name), "{error}");
    }
}
