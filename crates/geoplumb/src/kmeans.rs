use smartcore::cluster::kmeans::{KMeans, KMeansParameters};
use smartcore::linalg::basic::matrix::DenseMatrix;

use crate::caps::Constraint;
use crate::chunk::Chunk;
use crate::classifier::{class_constraint, classified};
use crate::element::Transform;
use crate::elements::hydrology::check_region;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::training::PixelSample;
use crate::window::{Bbox, WindowReq};
use crate::zonal::for_each_tile;

fn kmeans_error(message: impl std::fmt::Display) -> Error {
    Error::KMeans(message.to_string())
}

pub struct RegionSample {
    pub values: Vec<f64>,
    pub bands: usize,
    pub resolution: f64,
}

pub async fn region_sample(
    engine: &Engine,
    node: NodeId,
    region: Bbox,
    max_samples: usize,
    seed: u64,
) -> Result<RegionSample> {
    check_region("kmeans", &region)?;
    let grid = *engine.grid(node);
    let window = WindowReq {
        bbox: region,
        resolution: grid.base_resolution,
        time: None,
    };
    let mut sample = PixelSample::new(max_samples, seed);
    let mut bands = 0;
    for_each_tile(engine, node, &window, |tile| {
        bands = tile.bands.band_count();
        let valid = tile.valid_pixels()?;
        for (pixel, values) in valid
            .pixels
            .iter()
            .zip(valid.values_by_pixel.chunks_exact(bands))
        {
            sample.offer(&grid, tile, *pixel, || values.to_vec());
        }
        Ok(())
    })
    .await?;
    Ok(RegionSample {
        values: sample.into_kept().flatten().collect(),
        bands,
        resolution: grid.base_resolution,
    })
}

fn standard_deviation(values: impl Iterator<Item = f64> + Clone) -> f64 {
    let count = values.clone().count() as f64;
    let mean = values.clone().sum::<f64>() / count;
    let squares: f64 = values.map(|value| (value - mean).powi(2)).sum();
    (squares / (count - 1.0)).sqrt()
}

pub struct TrainedKMeans {
    pub classifier: KMeansClassifier,
    pub cluster_samples: Vec<usize>,
}

// otb's KMeansClassification stops after its maxit of 1000
const MAXIMUM_ITERATIONS: usize = 1000;

pub fn train_kmeans(sample: RegionSample, clusters: usize, seed: u64) -> Result<TrainedKMeans> {
    let RegionSample {
        values,
        bands,
        resolution,
    } = sample;
    let samples = values.len() / bands;
    if samples < clusters {
        return Err(kmeans_error(format!(
            "the region has {samples} pixels with every band, fewer than {clusters} clusters"
        )));
    }
    let standard_deviations: Vec<f64> = (0..bands)
        .map(|band| standard_deviation(values.iter().skip(band).step_by(bands).copied()))
        .collect();
    if let Some(band) = standard_deviations.iter().position(|value| *value == 0.0) {
        return Err(kmeans_error(format!(
            "band {} has one value over the whole region",
            band + 1
        )));
    }
    let scaled = values
        .chunks_exact(bands)
        .flat_map(|pixel| pixel.iter().zip(&standard_deviations))
        .map(|(value, deviation)| value / deviation)
        .collect();
    let matrix = DenseMatrix::new(samples, bands, scaled, false).map_err(kmeans_error)?;
    let parameters = KMeansParameters {
        k: clusters,
        max_iter: MAXIMUM_ITERATIONS,
        seed: Some(seed),
    };
    let memberships: Vec<u8> = KMeans::fit(&matrix, parameters)
        .and_then(|model| model.predict(&matrix))
        .map_err(kmeans_error)?;
    let mut cluster_samples = vec![0; clusters];
    let mut centroids = vec![vec![0.0; bands]; clusters];
    for (cluster, pixel) in memberships.iter().zip(values.chunks_exact(bands)) {
        cluster_samples[usize::from(*cluster)] += 1;
        for (sum, value) in centroids[usize::from(*cluster)].iter_mut().zip(pixel) {
            *sum += value;
        }
    }
    let filled = cluster_samples.iter().filter(|count| **count > 0).count();
    if filled < clusters {
        return Err(kmeans_error(format!(
            "{samples} sampled pixels fill {filled} of {clusters} clusters"
        )));
    }
    for (centroid, count) in centroids.iter_mut().zip(&cluster_samples) {
        for sum in centroid {
            *sum /= *count as f64;
        }
    }
    Ok(TrainedKMeans {
        classifier: KMeansClassifier {
            centroids,
            standard_deviations,
            resolution,
        },
        cluster_samples,
    })
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct KMeansClassifier {
    pub centroids: Vec<Vec<f64>>,
    standard_deviations: Vec<f64>,
    resolution: f64,
}

impl KMeansClassifier {
    pub fn at_every_resolution(self) -> KMeansClassifier {
        KMeansClassifier {
            resolution: f64::INFINITY,
            ..self
        }
    }

    fn nearest_cluster(&self, values: &[f64]) -> u8 {
        let distances = self.centroids.iter().map(|centroid| {
            values
                .iter()
                .zip(centroid)
                .zip(&self.standard_deviations)
                .map(|((value, center), deviation)| ((value - center) / deviation).powi(2))
                .sum::<f64>()
        });
        distances
            .enumerate()
            .min_by(|(_, a), (_, b)| a.total_cmp(b))
            .map(|(cluster, _)| cluster as u8)
            .expect("kmeans has two clusters or more")
    }
}

impl Transform for KMeansClassifier {
    fn identity(&self) -> String {
        format!(
            "KMeansClassifier resolution={:?} centroids={:?} deviations={:?}",
            self.resolution, self.centroids, self.standard_deviations
        )
    }

    fn constraint(&self) -> Constraint {
        class_constraint(self.standard_deviations.len())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        classified(out, input, self.resolution, |values| {
            Ok(values
                .chunks_exact(self.standard_deviations.len())
                .map(|pixel| self.nearest_cluster(pixel))
                .collect())
        })
    }
}
