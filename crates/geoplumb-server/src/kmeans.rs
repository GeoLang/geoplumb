use geoplumb::Bbox;
use geoplumb::kmeans::{KMeansClassifier, TrainedKMeans, region_sample, train_kmeans};

use crate::training::{Trained, TrainingChain};

pub(crate) struct KMeansTraining {
    pub region: Bbox,
    pub clusters: usize,
    pub max_samples: usize,
    pub seed: u64,
}

fn cluster_report(trained: &TrainedKMeans) -> String {
    let per_cluster: Vec<String> = trained
        .classifier
        .centroids
        .iter()
        .zip(&trained.cluster_samples)
        .enumerate()
        .map(|(cluster, (centroid, samples))| {
            format!("cluster {cluster} at {centroid:?} from {samples} pixels")
        })
        .collect();
    format!("kmeans centroids: {}", per_cluster.join(", "))
}

pub(crate) fn train_kmeans_classifier(
    chain: &TrainingChain,
    training: &KMeansTraining,
) -> Result<Trained<KMeansClassifier>, String> {
    let KMeansTraining {
        region,
        clusters,
        max_samples,
        seed,
    } = *training;
    chain.read_or_train(
        "kmeans",
        format_args!("{region:?} {clusters} {max_samples} {seed}"),
        async |engine, node| {
            let sample = region_sample(engine, node, region, max_samples, seed).await?;
            let trained = train_kmeans(sample, clusters, seed)?;
            Ok(Trained {
                report: cluster_report(&trained),
                element: trained.classifier,
            })
        },
    )
}
