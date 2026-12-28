use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::classifier::TRAINING_CLASS_CODES;
use geoplumb::elements::Polygonize;
use geoplumb::export::{TiffOptions, write_geotiff};
use geoplumb::labels::labels_from_features;
use geoplumb::segmentation::{
    SegmentClasses, SegmentationParameters, Segments, classified_segments, segment_class_source,
    segment_number_source, segments,
};
use geoplumb::{Caps, Engine, Graph, VectorFeature, WindowReq};
use serde_json::Value;
use topoi_core::geojson::FeatureGeometry;

use crate::classifier::{class_accuracies, overall_accuracy, read_label_layer};
use crate::cli::read_layer_file;
use crate::config::default_trees;
use crate::output::{
    OutputFormat, output_directory, output_format, replace_output, temporary_output,
    write_vector_output,
};
use crate::{
    DEFAULT_CACHE_BYTES, DEFAULT_GPU_CACHE_BYTES, build_layer_graph, open_cuda_graphs, parse_time,
};

const TILE_PIXELS: usize = 512;
const FOREST_SEED: u64 = 0;

pub struct SegmentLabels {
    pub layer: String,
    pub property: String,
}

pub struct SegmentQuery {
    pub layer: String,
    pub radius: u32,
    pub range: f64,
    pub min_size: u32,
    pub labels: Option<SegmentLabels>,
    pub t: Option<String>,
}

fn segment_properties(
    segments: &Segments,
    classes: Option<&SegmentClasses>,
    segment: usize,
) -> HashMap<String, Value> {
    let mut properties =
        HashMap::from([("pixels".to_string(), Value::from(segments.pixels(segment)))]);
    let statistics = segments
        .means(segment)
        .into_iter()
        .zip(segments.variances(segment));
    for (index, (mean, variance)) in statistics.enumerate() {
        let band = index + 1;
        properties.insert(format!("mean_b{band}"), Value::from(mean));
        properties.insert(format!("variance_b{band}"), Value::from(variance));
    }
    if let Some(classes) = classes {
        let class = classes.classes[segment - 1];
        properties.insert("class".to_string(), Value::from(class));
    }
    properties
}

async fn segment_polygons(
    segments: &Arc<Segments>,
    classes: Option<&SegmentClasses>,
) -> geoplumb::Result<Vec<VectorFeature>> {
    let mut graph = Graph::new();
    let numbers = graph.add_source(segment_number_source(Arc::clone(segments)));
    let polygons = graph.add_transform(numbers, Box::new(Polygonize::default()));
    let engine = Engine::new(graph, DEFAULT_CACHE_BYTES)?;
    let image = segments.image();
    let request = WindowReq {
        bbox: image.bbox(),
        resolution: image.pixel_size,
        time: None,
    };
    let pulled = engine.pull(polygons, request).await?.into_vector()?;
    let features = pulled.dissolve().features;
    Ok(features
        .into_iter()
        .map(|feature| {
            let segment = feature.properties["value"]
                .as_u64()
                .expect("polygonize writes the segment number");
            // dissolve leaves a feature inside one chunk as the multipolygon polygonize writes
            let geometry = match feature.geometry {
                FeatureGeometry::MultiPolygon(parts) if parts.polygons().len() == 1 => {
                    FeatureGeometry::Polygon(parts.polygons()[0].clone())
                }
                geometry => geometry,
            };
            VectorFeature {
                id: segment,
                geometry,
                properties: segment_properties(segments, classes, segment as usize),
            }
        })
        .collect())
}

pub async fn write_segments(
    layers: &Path,
    query: SegmentQuery,
    output: &Path,
) -> Result<String, String> {
    let format = output_format(output)?;
    if !matches!(format, OutputFormat::Tiff | OutputFormat::Vector(_)) {
        return Err(format!(
            "{}: segments go to a .tif, .geojson, .gpkg, .fgb, .parquet or .kml",
            output.display()
        ));
    }
    let time = parse_time(query.t.as_deref())?;
    let (layer_config, layer_file) = read_layer_file(layers, &query.layer)?;
    let label_layer = match query.labels {
        Some(labels) => Some((read_layer_file(layers, &labels.layer)?.0, labels.property)),
        None => None,
    };
    // opening sources blocks: a stac layer searches its anchor bbox and a cog layer reads a file header
    let layer = query.layer.clone();
    let (engine, node, labels) = tokio::task::spawn_blocking(move || {
        let cuda_graphs = open_cuda_graphs(&layer_file, DEFAULT_GPU_CACHE_BYTES)?;
        let layer_graph = build_layer_graph(&layer_config, &layer_file, None, cuda_graphs.as_ref())
            .map_err(|e| format!("layer {layer}: {e}"))?;
        let engine =
            Engine::new(layer_graph.graph, DEFAULT_CACHE_BYTES).map_err(|e| e.to_string())?;
        let Caps::Raster(caps) = engine.caps(layer_graph.node) else {
            return Err(format!("layer {layer} does not end in a raster"));
        };
        let categorical = (0..usize::from(caps.bands))
            .any(|band| caps.value_kinds.band(band) == ValueKind::Categorical);
        if categorical {
            return Err(format!(
                "layer {layer} has a categorical band, and segments are cut by the distance \
                 between band values"
            ));
        }
        if let OutputFormat::Vector(vector_format) = format {
            vector_format.check_crs(&caps.crs)?;
        }
        let labels = match label_layer {
            Some((label_layer, property)) => {
                let (collection, labels_crs) = read_label_layer(&label_layer)?;
                let labels = labels_from_features(
                    &collection,
                    &property,
                    TRAINING_CLASS_CODES,
                    &labels_crs,
                    &caps.crs,
                );
                Some(labels.map_err(|e| e.to_string())?)
            }
            None => None,
        };
        Ok((engine, layer_graph.node, labels))
    })
    .await
    .map_err(|e| e.to_string())??;

    let directory = output_directory(output);
    let part_file = tempfile::tempfile_in(directory).map_err(|e| {
        format!(
            "no temp file for the segments in {}: {e}",
            directory.display()
        )
    })?;
    let parameters = SegmentationParameters {
        radius: query.radius,
        range: query.range,
        min_size: query.min_size,
        tile_pixels: TILE_PIXELS,
        most_segments: u32::MAX,
    };
    let segments = segments(&engine, node, time, parameters, part_file)
        .await
        .map_err(|e| e.to_string())?;
    drop(engine);
    let segments = Arc::new(segments);
    let classes = match labels {
        Some(labels) => {
            let mut graph = Graph::new();
            let numbers = graph.add_source(segment_number_source(Arc::clone(&segments)));
            let engine = Engine::new(graph, DEFAULT_CACHE_BYTES).map_err(|e| e.to_string())?;
            let classes = classified_segments(
                &engine,
                numbers,
                &segments,
                labels,
                default_trees(),
                FOREST_SEED,
            );
            Some(classes.await.map_err(|e| e.to_string())?)
        }
        None => None,
    };

    let crs = segments.crs();
    if let OutputFormat::Vector(vector_format) = format {
        let polygons = segment_polygons(&segments, classes.as_ref())
            .await
            .map_err(|e| e.to_string())?;
        write_vector_output(output, vector_format, &query.layer, polygons, crs).await?;
    } else {
        let source = match &classes {
            Some(classes) => segment_class_source(Arc::clone(&segments), &classes.classes),
            None => segment_number_source(Arc::clone(&segments)),
        };
        let mut graph = Graph::new();
        let node = graph.add_source(source);
        let engine = Engine::new(graph, DEFAULT_CACHE_BYTES).map_err(|e| e.to_string())?;
        let written = write_geotiff(
            Arc::new(engine),
            node,
            segments.image(),
            None,
            TiffOptions::DEFLATE_COG,
            temporary_output(output)?,
        )
        .await
        .map_err(|e| e.to_string())?;
        replace_output(output, written.tiff, written.aux_xml)?;
    }
    let count = segments.count();
    Ok(match classes {
        Some(classes) => format!(
            "{count} segments, {} with labels, out-of-bag accuracy {}: {}",
            classes.labelled_segments,
            overall_accuracy(&classes.out_of_bag),
            class_accuracies(&classes.out_of_bag, "segments")
        ),
        None => format!("{count} segments"),
    })
}
