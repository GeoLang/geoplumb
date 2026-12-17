use std::collections::{BTreeMap, BTreeSet};

use topoi_core::geojson::FeatureGeometry;

use super::{Segments, segmentation_error};
use crate::bands::f64_cells;
use crate::classifier::{OutOfBagAccuracy, TrainingSamples, train_forest};
use crate::engine::Engine;
use crate::error::Result;
use crate::graph::NodeId;
use crate::labels::{Label, for_each_labelled_chunk};

pub struct SegmentClasses {
    pub classes: Vec<u8>,
    pub labelled_segments: usize,
    pub out_of_bag: OutOfBagAccuracy,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct LabelledSegment {
    segment: usize,
    class: u8,
}

async fn labelled_pixels(
    engine: &Engine,
    segment_numbers: NodeId,
    labels: &[Label],
) -> Result<BTreeMap<LabelledSegment, u64>> {
    let mut pixels = BTreeMap::new();
    for_each_labelled_chunk(engine, segment_numbers, labels, None, |tile, classes| {
        let numbers = f64_cells(&tile.bands.bands()[0])?;
        for (pixel, class) in classes.iter().enumerate() {
            let Some(segment) = numbers.finite_value(pixel) else {
                continue;
            };
            if class.is_nan() {
                continue;
            }
            let labelled = LabelledSegment {
                segment: segment as usize,
                class: *class as u8,
            };
            *pixels.entry(labelled).or_default() += 1;
        }
        Ok(())
    })
    .await?;
    Ok(pixels)
}

async fn training_classes(
    engine: &Engine,
    segment_numbers: NodeId,
    segments: &Segments,
    labels: Vec<Label>,
) -> Result<BTreeMap<usize, u8>> {
    let label_classes: BTreeSet<u8> = labels
        .iter()
        .map(|label| {
            u8::try_from(label.class)
                .ok()
                .filter(|class| *class != u8::MAX)
                .ok_or_else(|| {
                    segmentation_error(format!(
                        "class {} is not a class code from 0 to 254",
                        label.class
                    ))
                })
        })
        .collect::<Result<_>>()?;
    let (points, polygons): (Vec<Label>, Vec<Label>) = labels.into_iter().partition(|label| {
        matches!(
            label.geometry,
            FeatureGeometry::Point(_) | FeatureGeometry::MultiPoint(_)
        )
    });
    let under_points = labelled_pixels(engine, segment_numbers, &points).await?;
    let under_polygons = labelled_pixels(engine, segment_numbers, &polygons).await?;
    let mostly_covered = under_polygons
        .into_iter()
        .filter(|(labelled, pixels)| 2 * pixels > segments.pixels(labelled.segment));
    let mut classes: BTreeMap<usize, u8> = BTreeMap::new();
    for (LabelledSegment { segment, class }, _) in under_points.into_iter().chain(mostly_covered) {
        let first = *classes.entry(segment).or_insert(class);
        if first != class {
            let (x, y) = segments.first_pixel_centre(segment);
            return Err(segmentation_error(format!(
                "segment {segment}, whose first pixel is at {x}, {y}, has labels of the classes \
                 {first} and {class}, take a smaller range or move a label"
            )));
        }
    }
    for class in label_classes {
        if !classes.values().any(|labelled| *labelled == class) {
            return Err(segmentation_error(format!(
                "class {class}: no segment has a label point in it or most of its pixels under a \
                 label polygon"
            )));
        }
    }
    Ok(classes)
}

fn statistics(segments: &Segments, segment: usize) -> Vec<f64> {
    let mut values = vec![segments.pixels(segment) as f64];
    values.extend(segments.means(segment));
    values.extend(segments.variances(segment));
    values
}

pub async fn classified_segments(
    engine: &Engine,
    segment_numbers: NodeId,
    segments: &Segments,
    labels: Vec<Label>,
    trees: u16,
    seed: u64,
) -> Result<SegmentClasses> {
    let training = training_classes(engine, segment_numbers, segments, labels).await?;
    let samples = TrainingSamples {
        values: training
            .keys()
            .flat_map(|segment| statistics(segments, *segment))
            .collect(),
        classes: training.values().copied().collect(),
        bands: 1 + 2 * segments.bands(),
        resolution: engine.grid(segment_numbers).base_resolution,
    };
    let trained = train_forest(samples, trees, seed)?;
    let every_segment = (1..=segments.count())
        .flat_map(|segment| statistics(segments, segment))
        .collect();
    Ok(SegmentClasses {
        classes: trained.classifier.predict(every_segment)?,
        labelled_segments: training.len(),
        out_of_bag: trained.out_of_bag,
    })
}
