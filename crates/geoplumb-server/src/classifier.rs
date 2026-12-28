use geoplumb::Crs;
use geoplumb::classifier::{
    ForestClassifier, TRAINING_CLASS_CODES, TrainingAccuracy, train_forest, training_samples,
};
use geoplumb::elements::{GpkgSrc, geojson_crs, read_csv, read_shapefile};
use geoplumb::labels::labels_from_features;
use topoi_core::geojson::{FeatureCollection, FeatureGeometry, read_geojson};

use crate::config::{LayerConfig, LayerShape, SourceConfig};
use crate::source_caps;
use crate::training::{Trained, TrainingChain};

pub(crate) struct ClassifierTraining<'a> {
    pub labels: &'a SourceConfig,
    pub property: &'a str,
    pub crs: Crs,
    pub max_samples_per_class: usize,
    pub trees: u16,
    pub seed: u64,
}

fn read_labels(source: &SourceConfig) -> Result<(FeatureCollection, Crs), String> {
    match source {
        SourceConfig::Geojson { path } => {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let collection = read_geojson(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            let crs = geojson_crs(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            Ok((collection, crs))
        }
        SourceConfig::Gpkg { path, table, crs } => {
            let source = GpkgSrc::open(
                path,
                table.as_deref(),
                crs.as_ref().map(|crs| crs.0.clone()),
            )
            .map_err(|e| e.to_string())?;
            let collection = source.read_features().map_err(|e| e.to_string())?;
            Ok((collection, source_caps(&source)?.crs().clone()))
        }
        SourceConfig::Shapefile { path, crs } => {
            read_shapefile(path, crs.as_ref().map(|crs| crs.0.clone())).map_err(|e| e.to_string())
        }
        SourceConfig::Csv { path, x, y, crs } => {
            let collection = read_csv(path, x, y).map_err(|e| e.to_string())?;
            Ok((collection, crs.0.clone()))
        }
        _ => Err("labels come from a geojson, gpkg, shapefile or csv source".into()),
    }
}

pub(crate) fn read_label_layer(layer: &LayerConfig) -> Result<(FeatureCollection, Crs), String> {
    let LayerShape::Single(source) = layer.shape()? else {
        return Err(format!(
            "the label layer {} is a fan-in, and labels come from one source",
            layer.name
        ));
    };
    if !layer.ops.is_empty() {
        return Err(format!(
            "the label layer {} has ops, and labels are read from its source alone",
            layer.name
        ));
    }
    read_labels(source)
}

pub(crate) fn class_accuracies(out_of_bag: &TrainingAccuracy, samples: &str) -> String {
    let per_class: Vec<String> = out_of_bag
        .per_class
        .iter()
        .map(|class| {
            format!(
                "class {} {:.3} over {} {samples}",
                class.class, class.accuracy, class.samples
            )
        })
        .collect();
    per_class.join(", ")
}

pub(crate) fn overall_accuracy(out_of_bag: &TrainingAccuracy) -> String {
    match out_of_bag.overall {
        Some(accuracy) => format!("{accuracy:.3}"),
        None => "unknown".to_string(),
    }
}

fn accuracy_report(out_of_bag: &TrainingAccuracy, polygon_labels: bool) -> String {
    let caveat = match polygon_labels {
        true => ", optimistic for polygon labels whose pixels resemble their neighbours",
        false => "",
    };
    format!(
        "classifier out-of-bag accuracy {}{caveat}: {}",
        overall_accuracy(out_of_bag),
        class_accuracies(out_of_bag, "pixels")
    )
}

pub(crate) fn train_classifier(
    chain: &TrainingChain,
    training: &ClassifierTraining<'_>,
) -> Result<Trained<ForestClassifier>, String> {
    let (collection, labels_crs) = read_labels(training.labels)?;
    let labels = labels_from_features(
        &collection,
        training.property,
        TRAINING_CLASS_CODES,
        &labels_crs,
        &training.crs,
    )
    .map_err(|e| e.to_string())?;
    let polygon_labels = labels.iter().any(|label| {
        matches!(
            label.geometry,
            FeatureGeometry::Polygon(_) | FeatureGeometry::MultiPolygon(_)
        )
    });
    let (max_samples_per_class, trees, seed) = (
        training.max_samples_per_class,
        training.trees,
        training.seed,
    );
    chain.read_or_train(
        "classifier",
        format_args!("{max_samples_per_class} {trees} {seed} {labels:?}"),
        async |engine, node| {
            let samples =
                training_samples(engine, node, &labels, max_samples_per_class, seed).await?;
            let forest = train_forest(samples, trees, seed)?;
            Ok(Trained {
                report: accuracy_report(&forest.out_of_bag, polygon_labels),
                element: forest.classifier,
            })
        },
    )
}
