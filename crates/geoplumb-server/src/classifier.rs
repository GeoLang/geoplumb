use geoplumb::classifier::{
    ForestClassifier, OutOfBagAccuracy, labels_from_features, train_forest, training_samples,
};
use geoplumb::elements::{GpkgSrc, Reproject, read_csv, read_shapefile};
use geoplumb::{Crs, Engine, Graph};
use topoi_core::geojson::{FeatureCollection, FeatureGeometry, read_geojson};

use crate::config::{LayerConfig, SourceConfig};
use crate::{DEFAULT_CACHE_BYTES, add_layer_chain, source_crs};

pub(crate) struct ClassifierTraining<'a> {
    pub labels: &'a SourceConfig,
    pub property: &'a str,
    pub crs: Crs,
    pub resolution: f64,
    pub max_samples_per_class: usize,
    pub trees: u16,
    pub seed: u64,
}

pub(crate) struct TrainedClassifier {
    pub classifier: ForestClassifier,
    pub report: String,
}

fn read_labels(source: &SourceConfig) -> Result<(FeatureCollection, Crs), String> {
    match source {
        SourceConfig::Geojson { path } => {
            let text =
                std::fs::read_to_string(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let collection = read_geojson(&text).map_err(|e| format!("{}: {e}", path.display()))?;
            // rfc 7946 puts geojson coordinates in lon/lat
            Ok((collection, Crs::WGS84))
        }
        SourceConfig::Gpkg { path, table, crs } => {
            let source =
                GpkgSrc::open(path, table.as_deref(), crs.map(Crs)).map_err(|e| e.to_string())?;
            let collection = source.read_features().map_err(|e| e.to_string())?;
            Ok((collection, source_crs(&source)?))
        }
        SourceConfig::Shapefile { path, crs } => {
            read_shapefile(path, crs.map(Crs)).map_err(|e| e.to_string())
        }
        SourceConfig::Csv { path, x, y, crs } => {
            let collection = read_csv(path, x, y).map_err(|e| e.to_string())?;
            Ok((collection, Crs(*crs)))
        }
        _ => Err("classifier labels come from a geojson, gpkg, shapefile or csv source".into()),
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

pub(crate) fn train_classifier(
    image_layer: &LayerConfig,
    layer_file: &[LayerConfig],
    training: &ClassifierTraining<'_>,
) -> Result<TrainedClassifier, String> {
    let (collection, labels_crs) = read_labels(training.labels)?;
    let labels = labels_from_features(&collection, training.property, labels_crs, training.crs)
        .map_err(|e| e.to_string())?;
    let polygon_labels = labels.iter().any(|label| {
        matches!(
            label.geometry,
            FeatureGeometry::Polygon(_) | FeatureGeometry::MultiPolygon(_)
        )
    });
    let mut graph = Graph::new();
    let image = add_layer_chain(&mut graph, image_layer, layer_file)?;
    let onto_grid = Reproject::onto_grid(training.crs, 0.0, 0.0, training.resolution);
    let node = graph.add_transform(image.node, Box::new(onto_grid));
    let engine = Engine::new(graph, DEFAULT_CACHE_BYTES).map_err(|e| e.to_string())?;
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
    let trained =
        train_forest(samples, training.trees, training.seed).map_err(|e| e.to_string())?;
    Ok(TrainedClassifier {
        report: accuracy_report(&trained.out_of_bag, polygon_labels),
        classifier: trained.classifier,
    })
}
