use geoplumb::caps::ValueKind;
use geoplumb::elements::RasterSrc;
use geoplumb::pca::{PrincipalComponentAnalysis, principal_components};
use geoplumb::{Bbox, Crs, Engine, Graph, WindowReq};
use terrano_core::{BandedRaster, Raster};

// wider than one chunk
const SIZE: usize = 300;
const NODATA_PIXEL: usize = 5 * SIZE + 7;

fn source(bands: Vec<Vec<f64>>) -> Box<RasterSrc> {
    let bands = bands
        .into_iter()
        .map(|values| Raster::from_vec(SIZE, SIZE, values, 1.0, f64::NAN).unwrap())
        .collect();
    Box::new(RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        0.0,
        SIZE as f64,
        Crs::from_epsg(32632).unwrap(),
        ValueKind::Continuous,
    ))
}

fn left_half() -> Bbox {
    Bbox::new(0.0, 0.0, (SIZE / 2) as f64, SIZE as f64)
}

// independent over the left half, where each column pair and row pair holds both signs
fn first_factor(pixel: usize) -> f64 {
    if pixel.is_multiple_of(2) { 3.0 } else { -3.0 }
}

fn second_factor(pixel: usize) -> f64 {
    if (pixel / SIZE).is_multiple_of(2) {
        1.0
    } else {
        -1.0
    }
}

fn two_factor_bands() -> Vec<Vec<f64>> {
    let band = |sign: f64, mean: f64| -> Vec<f64> {
        (0..SIZE * SIZE)
            .map(|pixel| match pixel % SIZE < SIZE / 2 {
                true => mean + first_factor(pixel) + sign * second_factor(pixel),
                false => 1.0e6,
            })
            .collect()
    };
    vec![band(1.0, 500.0), band(-1.0, 20.0)]
}

async fn analysis(
    bands: Vec<Vec<f64>>,
    components: usize,
) -> geoplumb::Result<PrincipalComponentAnalysis> {
    let mut graph = Graph::new();
    let node = graph.add_source(source(bands));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    principal_components(&engine, node, left_half(), components).await
}

#[tokio::test]
async fn components_are_the_whitened_factors_of_the_region() {
    let analysis = analysis(two_factor_bands(), 2).await.unwrap();
    let pixels = (SIZE / 2 * SIZE) as f64;
    assert_eq!(analysis.pixels, pixels as u64);
    let unbiased = pixels / (pixels - 1.0);
    // the bands are the sum and difference of the factors, so each eigenvalue is twice a factor's variance
    for (eigenvalue, expected) in analysis
        .eigenvalues
        .iter()
        .zip([18.0 * unbiased, 2.0 * unbiased])
    {
        assert!((eigenvalue - expected).abs() < 1e-9, "{eigenvalue}");
    }

    let mut bands = two_factor_bands();
    bands[1][NODATA_PIXEL] = f64::NAN;
    let mut graph = Graph::new();
    let image = graph.add_source(source(bands));
    let node = graph.add_transform(image, Box::new(analysis.components));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let window = WindowReq {
        bbox: left_half(),
        resolution: 1.0,
        time: None,
    };
    let chunk = engine.pull(node, window).await.unwrap();
    let components = chunk
        .raster()
        .unwrap()
        .bands
        .clone()
        .into_rasters()
        .unwrap();
    assert_eq!(components.len(), 2);
    let scale = unbiased.sqrt();
    for row in 0..SIZE {
        for column in 0..SIZE / 2 {
            let pixel = row * SIZE + column;
            let first = components[0].data()[row * (SIZE / 2) + column];
            let second = components[1].data()[row * (SIZE / 2) + column];
            if pixel == NODATA_PIXEL {
                assert!(first.is_nan() && second.is_nan(), "{first} {second}");
                continue;
            }
            assert!(
                (first - first_factor(pixel) / 3.0 / scale).abs() < 1e-6,
                "{first}"
            );
            assert!((second.abs() - 1.0 / scale).abs() < 1e-6, "{second}");
        }
    }
}

#[tokio::test]
async fn a_component_without_variance_fails() {
    let bands = vec![two_factor_bands().remove(0); 2];
    assert!(analysis(bands.clone(), 1).await.is_ok());
    let Err(error) = analysis(bands, 2).await else {
        panic!("two equal bands gave two components");
    };
    let message = error.to_string();
    assert!(message.contains("component 2 has no variance"), "{message}");
}
