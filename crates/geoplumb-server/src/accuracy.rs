use std::path::Path;

use geoplumb::accuracy::{ClassPair, ConfusionMatrix, confusion_matrix};
use geoplumb::labels::labels_from_features;
use geoplumb::{Caps, Engine};

use crate::chips::check_class_band;
use crate::classifier::read_labels;
use crate::cli::read_layer_file;
use crate::config::LayerShape;
use crate::{
    DEFAULT_CACHE_BYTES, DEFAULT_GPU_CACHE_BYTES, build_layer_graph, open_cuda_graphs, parse_time,
};

pub struct AccuracyQuery {
    pub layer: String,
    pub reference: String,
    pub property: String,
    pub t: Option<String>,
}

fn comma_separated(values: impl IntoIterator<Item = impl ToString>) -> String {
    let values: Vec<String> = values.into_iter().map(|value| value.to_string()).collect();
    values.join(",")
}

fn report_text(matrix: &ConfusionMatrix) -> String {
    let reference_classes = matrix.reference_classes();
    let classified_classes = matrix.classified_classes();
    let mut lines = vec![
        format!(
            "reference classes (rows): {}",
            comma_separated(&reference_classes)
        ),
        format!(
            "classified classes (columns): {}",
            comma_separated(&classified_classes)
        ),
    ];
    lines.extend(reference_classes.iter().map(|&reference| {
        comma_separated(classified_classes.iter().map(|&classified| {
            matrix.pixels(ClassPair {
                reference,
                classified,
            })
        }))
    }));
    let measures = matrix.measures();
    lines.extend(measures.per_class.iter().map(|measures| {
        format!(
            "class {}: precision {}, recall {}, f-score {}",
            measures.class, measures.precision, measures.recall, measures.f_score
        )
    }));
    lines.push(format!("kappa: {}", measures.kappa));
    lines.push(format!("overall accuracy: {}", measures.overall_accuracy));
    let left_out = matrix.pixels_outside_reference_classes();
    if left_out > 0 {
        lines.push(format!(
            "left out of the measures: {left_out} pixels classified as a class no reference has"
        ));
    }
    lines.join("\n") + "\n"
}

pub async fn accuracy_report(layers: &Path, query: AccuracyQuery) -> Result<String, String> {
    let time = parse_time(query.t.as_deref())?;
    let (layer_config, layer_file) = read_layer_file(layers, &query.layer)?;
    let (reference_config, _) = read_layer_file(layers, &query.reference)?;
    // opening sources blocks: a stac layer searches its anchor bbox and a cog layer reads a file header
    let (engine, node, labels) = tokio::task::spawn_blocking(move || {
        let LayerShape::Single(source) = reference_config.shape()? else {
            return Err(format!(
                "the reference layer {} is a fan-in, and labels come from one source",
                query.reference
            ));
        };
        if !reference_config.ops.is_empty() {
            return Err(format!(
                "the reference layer {} has ops, and labels are read from its source alone",
                query.reference
            ));
        }
        let cuda_graphs = open_cuda_graphs(&layer_file, DEFAULT_GPU_CACHE_BYTES)?;
        let layer_graph = build_layer_graph(&layer_config, &layer_file, None, cuda_graphs.as_ref())
            .map_err(|e| format!("layer {}: {e}", query.layer))?;
        let engine =
            Engine::new(layer_graph.graph, DEFAULT_CACHE_BYTES).map_err(|e| e.to_string())?;
        let Caps::Raster(caps) = engine.caps(layer_graph.node) else {
            return Err(format!("layer {} does not end in a raster", query.layer));
        };
        check_class_band(&query.layer, caps)?;
        let (collection, labels_crs) = read_labels(source)?;
        let labels = labels_from_features(
            &collection,
            &query.property,
            i32::MIN..=i32::MAX,
            &labels_crs,
            &caps.crs,
        )
        .map_err(|e| e.to_string())?;
        Ok((engine, layer_graph.node, labels))
    })
    .await
    .map_err(|e| e.to_string())??;
    let matrix = confusion_matrix(&engine, node, &labels, time)
        .await
        .map_err(|e| e.to_string())?;
    Ok(report_text(&matrix))
}
