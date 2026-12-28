use std::collections::{BTreeMap, BTreeSet};
use std::ops::RangeInclusive;

use terrano_core::Raster;

use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, FieldMask, RasterPattern, SetField,
    ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::tensor::CLASS_DTYPE;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::forest::{Forest, ForestSamples, GrownForest};
use crate::graph::NodeId;
use crate::labels::{Label, for_each_labelled_chunk};
use crate::spill::Fnv1a;
use crate::training::PixelSample;
use crate::window::WindowReq;

fn classifier_error(message: impl std::fmt::Display) -> Error {
    Error::Classifier(message.to_string())
}

pub const TRAINING_CLASS_CODES: RangeInclusive<i32> = 0..=254;

pub struct TrainingSamples {
    pub values: Vec<f64>,
    pub classes: Vec<u8>,
    // the index of the label over each sample
    pub labels: Vec<usize>,
    pub bands: usize,
    pub resolution: f64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PixelsUnderLabel {
    pub with_values: u64,
    pub without_values: u64,
}

pub struct LabelledSamples {
    pub samples: TrainingSamples,
    // for each label
    pub pixels: Vec<PixelsUnderLabel>,
}

pub async fn labelled_samples(
    engine: &Engine,
    node: NodeId,
    labels: &[Label],
    max_samples_per_class: usize,
    seed: u64,
) -> Result<LabelledSamples> {
    let grid = *engine.grid(node);
    let mut kept: BTreeMap<u8, PixelSample<(usize, Vec<f64>)>> = BTreeMap::new();
    let mut pixels = vec![PixelsUnderLabel::default(); labels.len()];
    let mut bands = 0;
    for_each_labelled_chunk(engine, node, labels, None, |tile, mut label_of_pixel| {
        bands = tile.bands.band_count();
        let valid = tile.valid_pixels()?;
        for (pixel, values) in valid
            .pixels
            .iter()
            .zip(valid.values_by_pixel.chunks_exact(bands))
        {
            let Some(label) = label_of_pixel[*pixel].take() else {
                continue;
            };
            pixels[label].with_values += 1;
            let class = labels[label].class;
            let class = u8::try_from(class).map_err(|_| {
                classifier_error(format!("class {class} is not a class code from 0 to 254"))
            })?;
            kept.entry(class)
                .or_insert_with(|| PixelSample::new(max_samples_per_class, seed))
                .offer(&grid, tile, *pixel, || (label, values.to_vec()));
        }
        for label in label_of_pixel.into_iter().flatten() {
            pixels[label].without_values += 1;
        }
        Ok(())
    })
    .await?;
    let mut samples = TrainingSamples {
        values: Vec::new(),
        classes: Vec::new(),
        labels: Vec::new(),
        bands,
        resolution: grid.base_resolution,
    };
    for (class, sample) in kept {
        for (label, values) in sample.into_kept() {
            samples.classes.push(class);
            samples.labels.push(label);
            samples.values.extend(values);
        }
    }
    Ok(LabelledSamples { samples, pixels })
}

pub async fn training_samples(
    engine: &Engine,
    node: NodeId,
    labels: &[Label],
    max_samples_per_class: usize,
    seed: u64,
) -> Result<TrainingSamples> {
    let LabelledSamples { samples, pixels } =
        labelled_samples(engine, node, labels, max_samples_per_class, seed).await?;
    let classes: BTreeSet<i32> = labels.iter().map(|label| label.class).collect();
    for class in classes {
        let of_class = labels.iter().zip(&pixels);
        let of_class = of_class.filter(|(label, _)| label.class == class);
        let (features, with_values) = of_class.fold((0, 0), |(features, sum), (_, pixels)| {
            (features + 1, sum + pixels.with_values)
        });
        if with_values == 0 {
            return Err(classifier_error(format!(
                "class {class}: {features} features, 0 pixels with image values"
            )));
        }
    }
    Ok(samples)
}

pub struct ClassAccuracy {
    pub class: u8,
    pub samples: usize,
    pub accuracy: f64,
}

pub struct TrainingAccuracy {
    // none when no sample was classified by trees grown without it
    pub overall: Option<f64>,
    // without the classes that have no such sample
    pub per_class: Vec<ClassAccuracy>,
}

pub struct TrainedForest {
    pub classifier: ForestClassifier,
    pub out_of_bag: TrainingAccuracy,
}

fn training_accuracy(classes: &[u8], predicted: &[Option<u8>]) -> TrainingAccuracy {
    let mut tallies: BTreeMap<u8, (usize, usize)> = BTreeMap::new();
    for (class, prediction) in classes.iter().zip(predicted) {
        let Some(prediction) = prediction else {
            continue;
        };
        let (samples, correct) = tallies.entry(*class).or_default();
        *samples += 1;
        *correct += usize::from(class == prediction);
    }
    let predicted: usize = tallies.values().map(|(samples, _)| samples).sum();
    let correct: usize = tallies.values().map(|(_, correct)| correct).sum();
    TrainingAccuracy {
        overall: (predicted > 0).then_some(correct as f64 / predicted as f64),
        per_class: tallies
            .into_iter()
            .map(|(class, (samples, correct))| ClassAccuracy {
                class,
                samples,
                accuracy: correct as f64 / samples as f64,
            })
            .collect(),
    }
}

fn check_classes(samples: &TrainingSamples) -> Result<()> {
    let Some(first) = samples.classes.first() else {
        return Err(classifier_error("no sample to train on"));
    };
    if samples.classes.iter().all(|class| class == first) {
        return Err(classifier_error(format!(
            "every sample has class {first}, and a classifier needs two classes"
        )));
    }
    Ok(())
}

pub fn train_forest(samples: TrainingSamples, trees: u16, seed: u64) -> Result<TrainedForest> {
    check_classes(&samples)?;
    let mut digest = Fnv1a::new();
    for value in &samples.values {
        digest.update(&value.to_le_bytes());
    }
    digest.update(&samples.classes);
    let of_forest = ForestSamples {
        values: &samples.values,
        classes: &samples.classes,
        bands: samples.bands,
    };
    let GrownForest { forest, out_of_bag } = Forest::grow(&of_forest, usize::from(trees), seed);
    Ok(TrainedForest {
        out_of_bag: training_accuracy(&samples.classes, &out_of_bag),
        classifier: ForestClassifier {
            forest,
            bands: samples.bands,
            resolution: samples.resolution,
            trees,
            seed,
            training_digest: digest.finish(),
        },
    })
}

// pixels under one label are alike, so each label is classified by a forest grown without it
pub fn accuracy_on_held_out_labels(
    samples: &TrainingSamples,
    trees: u16,
    seed: u64,
) -> Result<TrainingAccuracy> {
    const PARTS: usize = 5;
    check_classes(samples)?;
    let mut labels_of_class: BTreeMap<u8, BTreeSet<usize>> = BTreeMap::new();
    for (class, label) in samples.classes.iter().zip(&samples.labels) {
        labels_of_class.entry(*class).or_default().insert(*label);
    }
    let part_of_label: BTreeMap<usize, usize> = labels_of_class
        .into_values()
        .filter(|labels| labels.len() > 1)
        .flat_map(|labels| labels.into_iter().zip((0..PARTS).cycle()))
        .collect();
    let mut predicted = vec![None; samples.classes.len()];
    for part in 0..PARTS {
        let is_held_out =
            |sample: &usize| part_of_label.get(&samples.labels[*sample]) == Some(&part);
        let (held_out, grown_on): (Vec<usize>, Vec<usize>) =
            (0..samples.classes.len()).partition(is_held_out);
        if held_out.is_empty() {
            continue;
        }
        let values = |of: &[usize]| -> Vec<f64> {
            let values = of.iter().flat_map(|sample| {
                &samples.values[sample * samples.bands..(sample + 1) * samples.bands]
            });
            values.copied().collect()
        };
        let classes: Vec<u8> = grown_on.iter().map(|&of| samples.classes[of]).collect();
        let grown = Forest::grow(
            &ForestSamples {
                values: &values(&grown_on),
                classes: &classes,
                bands: samples.bands,
            },
            usize::from(trees),
            seed,
        );
        let classes = grown.forest.classes_of(&values(&held_out));
        for (sample, class) in held_out.into_iter().zip(classes) {
            predicted[sample] = Some(class);
        }
    }
    Ok(training_accuracy(&samples.classes, &predicted))
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct ForestClassifier {
    forest: Forest,
    bands: usize,
    resolution: f64,
    trees: u16,
    seed: u64,
    training_digest: u64,
}

impl ForestClassifier {
    pub(crate) fn predict(&self, values: &[f64]) -> Vec<u8> {
        self.forest.classes_of(values)
    }

    // an image for an overview has larger cells than those of the training
    pub fn at_every_resolution(self) -> ForestClassifier {
        ForestClassifier {
            resolution: f64::INFINITY,
            ..self
        }
    }
}

pub(crate) fn class_constraint(bands: usize) -> Constraint {
    Constraint::Derived {
        input: CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(bands as u16),
            ..RasterPattern::default()
        })),
        passthrough: FieldMask {
            bands: false,
            dtypes: false,
            value_kinds: false,
            ..FieldMask::ALL
        },
        output: CapsPattern::Raster(RasterPattern {
            bands: SetField::one(1),
            dtypes: SetField::one(BandDtypes::from(CLASS_DTYPE)),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Categorical)),
            ..RasterPattern::default()
        }),
    }
}

pub(crate) fn classified(
    out: &WindowReq,
    input: &Chunk,
    training_resolution: f64,
    predict: impl FnOnce(Vec<f64>) -> Result<Vec<u8>>,
) -> Result<Chunk> {
    let input = input.raster()?.crop_to(&out.bbox);
    let (columns, rows) = (input.width(), input.height());
    let mut classes = vec![f64::NAN; columns * rows];
    if out.resolution <= 2.0 * training_resolution {
        let valid = input.valid_pixels()?;
        if !valid.pixels.is_empty() {
            for (pixel, class) in valid
                .pixels
                .into_iter()
                .zip(predict(valid.values_by_pixel)?)
            {
                classes[pixel] = f64::from(class);
            }
        }
    }
    let classes = Raster::from_vec(columns, rows, classes, input.resolution, f64::NAN)?;
    Ok(Chunk::Raster(RasterChunk {
        bands: RasterBands::new(vec![narrowed_raster(CLASS_DTYPE, &classes)?])?,
        bbox: input.bbox,
        resolution: input.resolution,
        crs: input.crs.clone(),
    }))
}

impl Transform for ForestClassifier {
    fn identity(&self) -> String {
        format!(
            "ForestClassifier bands={} resolution={:?} trees={} seed={} training={:016x}",
            self.bands, self.resolution, self.trees, self.seed, self.training_digest
        )
    }

    fn constraint(&self) -> Constraint {
        class_constraint(self.bands)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        classified(out, input, self.resolution, |values| {
            Ok(self.predict(&values))
        })
    }
}
