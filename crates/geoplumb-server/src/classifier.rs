use std::path::Path;

use geoplumb::classifier::{
    ForestClassifier, OutOfBagAccuracy, TRAINING_CLASS_CODES, train_forest, training_key,
    training_samples,
};
use geoplumb::elements::{GpkgSrc, Reproject, read_csv, read_shapefile};
use geoplumb::labels::labels_from_features;
use geoplumb::{Crs, Engine, Graph};
use topoi_core::geojson::{FeatureCollection, FeatureGeometry, read_geojson};

use crate::config::{LayerConfig, SourceConfig};
use crate::{ChainFiles, DEFAULT_CACHE_BYTES, add_layer_chain, source_crs};

pub(crate) struct ClassifierTraining<'a> {
    pub labels: &'a SourceConfig,
    pub property: &'a str,
    pub crs: Crs,
    pub resolution: f64,
    pub max_samples_per_class: usize,
    pub trees: u16,
    pub seed: u64,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub(crate) struct TrainedClassifier {
    pub classifier: ForestClassifier,
    pub report: String,
}

pub(crate) fn read_labels(source: &SourceConfig) -> Result<(FeatureCollection, Crs), String> {
    match source {
        SourceConfig::Geojson { path } => {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let collection = read_geojson(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            // rfc 7946 puts geojson coordinates in lon/lat
            Ok((collection, Crs::wgs84()))
        }
        SourceConfig::Gpkg { path, table, crs } => {
            let source = GpkgSrc::open(
                path,
                table.as_deref(),
                crs.as_ref().map(|crs| crs.0.clone()),
            )
            .map_err(|e| e.to_string())?;
            let collection = source.read_features().map_err(|e| e.to_string())?;
            Ok((collection, source_crs(&source)?))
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

fn accuracy_report(out_of_bag: &OutOfBagAccuracy, polygon_labels: bool) -> String {
    let per_class: Vec<String> = out_of_bag
        .per_class
        .iter()
        .map(|class| {
            format!(
                "class {} {:.3} over {} pixels",
                class.class, class.accuracy, class.samples
            )
        })
        .collect();
    let caveat = match polygon_labels {
        true => ", optimistic for polygon labels whose pixels resemble their neighbours",
        false => "",
    };
    format!(
        "classifier out-of-bag accuracy {:.3}{caveat}: {}",
        out_of_bag.overall,
        per_class.join(", ")
    )
}

fn read_saved_forest(path: &Path) -> Result<Option<TrainedClassifier>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let saved: TrainedClassifier =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(TrainedClassifier {
        report: format!("{}, read from {}", saved.report, path.display()),
        classifier: saved.classifier,
    }))
}

fn save_forest(path: &Path, trained: &TrainedClassifier) -> Result<(), String> {
    let named = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let directory = path
        .parent()
        .expect("forest files sit in the disk cache directory");
    std::fs::create_dir_all(directory).map_err(|e| named(&e))?;
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(|e| named(&e))?;
    serde_json::to_writer(&mut file, trained).map_err(|e| named(&e))?;
    file.persist(path).map_err(|e| named(&e.error))?;
    Ok(())
}

pub(crate) fn train_classifier(
    graph: Graph,
    image_layer: &LayerConfig,
    training: &ClassifierTraining<'_>,
    files: ChainFiles<'_>,
) -> Result<TrainedClassifier, String> {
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
    let mut graph = graph;
    let image = add_layer_chain(&mut graph, image_layer, files)?;
    let onto_grid = Reproject::onto_grid(training.crs.clone(), 0.0, 0.0, training.resolution, None);
    let node = graph.add_transform(image.node, Box::new(onto_grid));
    let engine = Engine::new(graph, DEFAULT_CACHE_BYTES).map_err(|e| e.to_string())?;
    let forest_path = files
        .forest_dir
        .filter(|_| !engine.time_varying(node))
        .map(|dir| {
            let key = training_key(
                engine.graph_identity(),
                &labels,
                training.max_samples_per_class,
                training.trees,
                training.seed,
            );
            dir.join(format!("classifier-{key:016x}.json"))
        });
    if let Some(path) = &forest_path
        && let Some(saved) = read_saved_forest(path)?
    {
        return Ok(saved);
    }
    // engine region ops spawn tokio tasks, which a blocked single-threaded runtime never runs
    let samples = std::thread::scope(|scope| {
        scope
            .spawn(|| {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(|e| e.to_string())?;
                runtime
                    .block_on(training_samples(
                        &engine,
                        node,
                        &labels,
                        training.max_samples_per_class,
                        training.seed,
                    ))
                    .map_err(|e| e.to_string())
            })
            .join()
            .expect("classifier training thread panicked")
    })?;
    let forest = train_forest(samples, training.trees, training.seed).map_err(|e| e.to_string())?;
    let trained = TrainedClassifier {
        report: accuracy_report(&forest.out_of_bag, polygon_labels),
        classifier: forest.classifier,
    };
    if let Some(path) = &forest_path {
        save_forest(path, &trained)?;
    }
    Ok(trained)
}
