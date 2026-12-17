use geoplumb::caps::ValueKind;
use geoplumb::elements::RasterSrc;
use geoplumb::kmeans::{TrainedKMeans, region_sample, train_kmeans};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, RasterChunk, WindowReq};
use terrano_core::{BandedRaster, Raster};

// wider than one chunk
const SIZE: usize = 300;
const NODATA_PIXEL: usize = 5 * SIZE + 7;
// reflectance and digital number of each third of the image
const CENTERS: [(f64, f64); 3] = [(0.1, 900.0), (0.5, 100.0), (0.9, 500.0)];

fn third(pixel: usize) -> usize {
    pixel % SIZE / (SIZE / 3)
}

fn graph_with_image() -> (Graph, NodeId) {
    let ripple = |pixel: usize| (pixel % 5) as f64 - 2.0;
    let mut reflectance: Vec<f64> = (0..SIZE * SIZE)
        .map(|pixel| CENTERS[third(pixel)].0 + 0.01 * ripple(pixel))
        .collect();
    reflectance[NODATA_PIXEL] = f64::NAN;
    let digital_number = (0..SIZE * SIZE)
        .map(|pixel| CENTERS[third(pixel)].1 + 10.0 * ripple(pixel))
        .collect();
    let bands = [reflectance, digital_number]
        .into_iter()
        .map(|values| Raster::from_vec(SIZE, SIZE, values, 1.0, f64::NAN).unwrap())
        .collect();
    let source = RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        0.0,
        SIZE as f64,
        Crs::from_epsg(32632).unwrap(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(source));
    (graph, node)
}

fn whole_image() -> Bbox {
    Bbox::new(0.0, 0.0, SIZE as f64, SIZE as f64)
}

async fn trained(clusters: usize, max_samples: usize) -> geoplumb::Result<TrainedKMeans> {
    let (graph, node) = graph_with_image();
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let sample = region_sample(&engine, node, whole_image(), max_samples, 7).await?;
    train_kmeans(sample, clusters, 7)
}

async fn classify(trained: TrainedKMeans, resolution: f64) -> RasterChunk {
    let (mut graph, image) = graph_with_image();
    let node = graph.add_transform(image, Box::new(trained.classifier));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let window = WindowReq {
        bbox: whole_image(),
        resolution,
        time: None,
    };
    let chunk = engine.pull(node, window).await.unwrap();
    chunk.raster().unwrap().clone()
}

#[tokio::test]
async fn each_third_of_the_image_is_one_cluster_at_its_mean() {
    let trained = trained(3, 2000).await.unwrap();
    assert_eq!(trained.cluster_samples.iter().sum::<usize>(), 2000);
    let centroids = trained.classifier.centroids.clone();
    let classes = classify(trained, 1.0).await;
    let band = classes.bands.band(0).unwrap().to_raster().unwrap();
    for (pixel, cluster) in band.data().iter().enumerate() {
        if pixel == NODATA_PIXEL {
            assert!(band.is_nodata(*cluster), "nodata pixel in {cluster}");
            continue;
        }
        let centroid = &centroids[*cluster as usize];
        let (reflectance, digital_number) = CENTERS[third(pixel)];
        assert!((centroid[0] - reflectance).abs() < 0.005, "{centroid:?}");
        assert!((centroid[1] - digital_number).abs() < 5.0, "{centroid:?}");
    }
}

#[tokio::test]
async fn pulls_coarser_than_twice_the_training_resolution_are_nodata() {
    let classes = classify(trained(3, 2000).await.unwrap(), 4.0).await;
    let band = classes.bands.band(0).unwrap().to_raster().unwrap();
    assert!(band.data().iter().all(|value| band.is_nodata(*value)));
}

#[tokio::test]
async fn more_clusters_than_distinct_pixels_fail() {
    let Err(error) = trained(16, 2000).await else {
        panic!("15 distinct pixels filled 16 clusters");
    };
    let message = error.to_string();
    assert!(message.contains("of 16 clusters"), "{message}");
}
