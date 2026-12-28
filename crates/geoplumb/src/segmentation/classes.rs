use std::collections::{BTreeMap, BTreeSet};

use topoi_core::geojson::FeatureGeometry;

use super::{Segments, segmentation_error};
use crate::bands::f64_cells;
use crate::classifier::{TrainingAccuracy, TrainingSamples, train_forest};
use crate::engine::Engine;
use crate::error::Result;
use crate::graph::NodeId;
use crate::labels::{Label, for_each_labelled_chunk};

pub struct SegmentClasses {
    pub classes: Vec<u8>,
    pub labelled_segments: usize,
    pub out_of_bag: TrainingAccuracy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LabelOfSegment {
    pub class: u8,
    // the first label over the segment
    pub label: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SegmentOfTwoClasses {
    pub segment: usize,
    pub classes: [u8; 2],
}

#[derive(Debug, Default)]
pub struct LabelledSegments {
    pub segments: BTreeMap<usize, LabelOfSegment>,
    pub of_two_classes: Vec<SegmentOfTwoClasses>,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SegmentAndClass {
    segment: usize,
    class: u8,
}

struct PixelsOfClass {
    pixels: u64,
    first_label: usize,
}

async fn labelled_pixels(
    engine: &Engine,
    segment_numbers: NodeId,
    labels: &[Label],
    is_point: bool,
) -> Result<BTreeMap<SegmentAndClass, PixelsOfClass>> {
    let kept: Vec<usize> = (0..labels.len())
        .filter(|label| {
            let point = matches!(
                labels[*label].geometry,
                FeatureGeometry::Point(_) | FeatureGeometry::MultiPoint(_)
            );
            point == is_point
        })
        .collect();
    let of_kind: Vec<Label> = kept.iter().map(|label| labels[*label].clone()).collect();
    let mut found = BTreeMap::new();
    for_each_labelled_chunk(
        engine,
        segment_numbers,
        &of_kind,
        None,
        |tile, label_of_pixel| {
            let numbers = f64_cells(&tile.bands.bands()[0])?;
            for (pixel, label) in label_of_pixel.into_iter().enumerate() {
                let (Some(segment), Some(label)) = (numbers.finite_value(pixel), label) else {
                    continue;
                };
                let class = of_kind[label].class;
                let labelled = SegmentAndClass {
                    segment: segment as usize,
                    class: u8::try_from(class)
                        .ok()
                        .filter(|class| *class != u8::MAX)
                        .ok_or_else(|| {
                            segmentation_error(format!(
                                "class {class} is not a class code from 0 to 254"
                            ))
                        })?,
                };
                let label = kept[label];
                let of_class = found.entry(labelled).or_insert(PixelsOfClass {
                    pixels: 0,
                    first_label: label,
                });
                of_class.pixels += 1;
                of_class.first_label = of_class.first_label.min(label);
            }
            Ok(())
        },
    )
    .await?;
    Ok(found)
}

// a point labels the segment it is in, and polygons one that they cover more than half of
pub async fn labelled_segments(
    engine: &Engine,
    segment_numbers: NodeId,
    segments: &Segments,
    labels: &[Label],
) -> Result<LabelledSegments> {
    let under_points = labelled_pixels(engine, segment_numbers, labels, true).await?;
    let under_polygons = labelled_pixels(engine, segment_numbers, labels, false).await?;
    let mostly_covered = under_polygons
        .into_iter()
        .filter(|(labelled, under)| 2 * under.pixels > segments.pixels(labelled.segment));
    let mut classes: BTreeMap<usize, BTreeMap<u8, usize>> = BTreeMap::new();
    for (SegmentAndClass { segment, class }, under) in
        under_points.into_iter().chain(mostly_covered)
    {
        let label = classes.entry(segment).or_default().entry(class);
        let label = label.or_insert(under.first_label);
        *label = under.first_label.min(*label);
    }
    let mut labelled = LabelledSegments::default();
    for (segment, classes) in classes {
        let mut classes = classes.into_iter();
        let (class, label) = classes.next().expect("a segment is there with a class");
        match classes.next() {
            None => {
                let label = LabelOfSegment { class, label };
                labelled.segments.insert(segment, label);
            }
            Some((second, _)) => labelled.of_two_classes.push(SegmentOfTwoClasses {
                segment,
                classes: [class, second],
            }),
        }
    }
    Ok(labelled)
}

fn check_labels(labels: &[Label], labelled: &LabelledSegments, segments: &Segments) -> Result<()> {
    if let Some(SegmentOfTwoClasses {
        segment,
        classes: [first, second],
    }) = labelled.of_two_classes.first()
    {
        let (x, y) = segments.first_pixel_centre(*segment);
        return Err(segmentation_error(format!(
            "segment {segment}, whose first pixel is at {x}, {y}, has labels of the classes \
             {first} and {second}, take a smaller range or move a label"
        )));
    }
    let label_classes: BTreeSet<i32> = labels.iter().map(|label| label.class).collect();
    for class in label_classes {
        let mut of_segments = labelled.segments.values().map(|label| label.class);
        if !of_segments.any(|labelled| i32::from(labelled) == class) {
            return Err(segmentation_error(format!(
                "class {class}: no segment has a label point in it or most of its pixels under a \
                 label polygon"
            )));
        }
    }
    Ok(())
}

fn statistics(segments: &Segments, segment: usize) -> Vec<f64> {
    let mut values = vec![segments.pixels(segment) as f64];
    values.extend(segments.means(segment));
    values.extend(segments.variances(segment));
    values
}

pub fn samples_of_segments(segments: &Segments, labelled: &LabelledSegments) -> TrainingSamples {
    let labelled = &labelled.segments;
    TrainingSamples {
        values: labelled
            .keys()
            .flat_map(|segment| statistics(segments, *segment))
            .collect(),
        classes: labelled.values().map(|label| label.class).collect(),
        labels: labelled.values().map(|label| label.label).collect(),
        bands: 1 + 2 * segments.bands(),
        resolution: segments.image().pixel_size,
    }
}

pub fn classify_segments(
    segments: &Segments,
    samples: TrainingSamples,
    trees: u16,
    seed: u64,
) -> Result<SegmentClasses> {
    let labelled_segments = samples.classes.len();
    let trained = train_forest(samples, trees, seed)?;
    let every_segment: Vec<f64> = (1..=segments.count())
        .flat_map(|segment| statistics(segments, segment))
        .collect();
    Ok(SegmentClasses {
        classes: trained.classifier.predict(&every_segment),
        labelled_segments,
        out_of_bag: trained.out_of_bag,
    })
}

pub async fn classified_segments(
    engine: &Engine,
    segment_numbers: NodeId,
    segments: &Segments,
    labels: Vec<Label>,
    trees: u16,
    seed: u64,
) -> Result<SegmentClasses> {
    let labelled = labelled_segments(engine, segment_numbers, segments, &labels).await?;
    check_labels(&labels, &labelled, segments)?;
    classify_segments(
        segments,
        samples_of_segments(segments, &labelled),
        trees,
        seed,
    )
}
