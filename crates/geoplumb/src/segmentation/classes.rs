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

// which segments an area labels
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AreaLabels {
    // those it covers more than half of
    MostlyCovered,
    // also the one that more than half of the area is in
    MostlyCoveredOrAround,
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SegmentAndLabel {
    segment: usize,
    label: usize,
}

async fn labelled_pixels(
    engine: &Engine,
    segment_numbers: NodeId,
    labels: &[Label],
    is_point: bool,
) -> Result<BTreeMap<SegmentAndLabel, u64>> {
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
    let mut pixels = BTreeMap::new();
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
                let labelled = SegmentAndLabel {
                    segment: segment as usize,
                    label: kept[label],
                };
                *pixels.entry(labelled).or_default() += 1;
            }
            Ok(())
        },
    )
    .await?;
    Ok(pixels)
}

fn class_code(label: &Label) -> Result<u8> {
    let class = u8::try_from(label.class).ok();
    class.filter(|class| *class != u8::MAX).ok_or_else(|| {
        segmentation_error(format!(
            "class {} is not a class code from 0 to 254",
            label.class
        ))
    })
}

// a point labels the segment it is in
pub async fn labelled_segments(
    engine: &Engine,
    segment_numbers: NodeId,
    segments: &Segments,
    labels: &[Label],
    area_labels: AreaLabels,
) -> Result<LabelledSegments> {
    let codes = labels.iter().map(class_code).collect::<Result<Vec<u8>>>()?;
    let under_points = labelled_pixels(engine, segment_numbers, labels, true).await?;
    let under_areas = labelled_pixels(engine, segment_numbers, labels, false).await?;
    let mut of_class: BTreeMap<(usize, u8), u64> = BTreeMap::new();
    let mut of_label: BTreeMap<usize, u64> = BTreeMap::new();
    for (SegmentAndLabel { segment, label }, pixels) in &under_areas {
        *of_class.entry((*segment, codes[*label])).or_default() += pixels;
        *of_label.entry(*label).or_default() += pixels;
    }
    let by_areas = under_areas.iter().filter(|(labelled, pixels)| {
        let SegmentAndLabel { segment, label } = **labelled;
        let mostly_covered = 2 * of_class[&(segment, codes[label])] > segments.pixels(segment);
        let is_around = 2 * **pixels > of_label[&label];
        mostly_covered || (area_labels == AreaLabels::MostlyCoveredOrAround && is_around)
    });
    let mut classes: BTreeMap<usize, BTreeMap<u8, usize>> = BTreeMap::new();
    let labelled = under_points.keys().chain(by_areas.map(|(of, _)| of));
    for SegmentAndLabel { segment, label } in labelled {
        let of_segment = classes.entry(*segment).or_default();
        let first = of_segment.entry(codes[*label]).or_insert(*label);
        *first = (*first).min(*label);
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
    let labelled = labelled_segments(
        engine,
        segment_numbers,
        segments,
        &labels,
        AreaLabels::MostlyCovered,
    )
    .await?;
    check_labels(&labels, &labelled, segments)?;
    classify_segments(
        segments,
        samples_of_segments(segments, &labelled),
        trees,
        seed,
    )
}
