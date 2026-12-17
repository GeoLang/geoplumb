use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use smartcore::ensemble::random_forest_classifier::{
    RandomForestClassifier, RandomForestClassifierParameters,
};
use smartcore::linalg::basic::matrix::DenseMatrix;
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
use crate::graph::NodeId;
use crate::labels::{Label, for_each_labelled_chunk};
use crate::spill::Fnv1a;
use crate::training::PixelSample;
use crate::window::WindowReq;

type Forest = RandomForestClassifier<f64, u8, DenseMatrix<f64>, Vec<u8>>;

fn classifier_error(message: impl std::fmt::Display) -> Error {
    Error::Classifier(message.to_string())
}

pub const TRAINING_CLASS_CODES: RangeInclusive<i32> = 0..=254;

pub struct TrainingSamples {
    pub values: Vec<f64>,
    pub classes: Vec<u8>,
    pub bands: usize,
    pub resolution: f64,
}

pub async fn training_samples(
    engine: &Engine,
    node: NodeId,
    labels: &[Label],
    max_samples_per_class: usize,
    seed: u64,
) -> Result<TrainingSamples> {
    let grid = *engine.grid(node);
    let resolution = grid.base_resolution;
    let mut kept: BTreeMap<i32, PixelSample> = BTreeMap::new();
    let mut bands = 0;
    for_each_labelled_chunk(engine, node, labels, None, |tile, pixel_classes| {
        bands = tile.bands.band_count();
        let valid = tile.valid_pixels()?;
        for (pixel, values) in valid
            .pixels
            .iter()
            .zip(valid.values_by_pixel.chunks_exact(bands))
        {
            let class = pixel_classes[*pixel];
            if class.is_nan() {
                continue;
            }
            kept.entry(class as i32)
                .or_insert_with(|| PixelSample::new(max_samples_per_class, seed))
                .offer(&grid, tile, *pixel, values);
        }
        Ok(())
    })
    .await?;
    let mut features_per_class: BTreeMap<i32, usize> = BTreeMap::new();
    for label in labels {
        *features_per_class.entry(label.class).or_default() += 1;
    }
    for (class, features) in &features_per_class {
        if !kept.contains_key(class) {
            return Err(classifier_error(format!(
                "class {class}: {features} features, 0 pixels with image values"
            )));
        }
    }
    let mut values = Vec::new();
    let mut classes = Vec::new();
    for (class, sample) in kept {
        let class = u8::try_from(class).map_err(|_| {
            classifier_error(format!("class {class} is not a class code from 0 to 254"))
        })?;
        classes.extend(std::iter::repeat_n(class, sample.len()));
        values.extend(sample.into_values());
    }
    Ok(TrainingSamples {
        values,
        classes,
        bands,
        resolution,
    })
}

pub struct ClassAccuracy {
    pub class: u8,
    pub samples: usize,
    pub accuracy: f64,
}

pub struct OutOfBagAccuracy {
    pub overall: f64,
    pub per_class: Vec<ClassAccuracy>,
}

pub struct TrainedForest {
    pub classifier: ForestClassifier,
    pub out_of_bag: OutOfBagAccuracy,
}

fn out_of_bag_accuracy(classes: &[u8], predicted: &[u8]) -> OutOfBagAccuracy {
    let mut tallies: BTreeMap<u8, (usize, usize)> = BTreeMap::new();
    for (class, prediction) in classes.iter().zip(predicted) {
        let (samples, correct) = tallies.entry(*class).or_default();
        *samples += 1;
        *correct += usize::from(class == prediction);
    }
    let correct: usize = tallies.values().map(|(_, correct)| correct).sum();
    OutOfBagAccuracy {
        overall: correct as f64 / classes.len() as f64,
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

pub fn train_forest(samples: TrainingSamples, trees: u16, seed: u64) -> Result<TrainedForest> {
    let mut digest = Fnv1a::new();
    for value in &samples.values {
        digest.update(&value.to_le_bytes());
    }
    digest.update(&samples.classes);
    let matrix = DenseMatrix::new(samples.classes.len(), samples.bands, samples.values, false)
        .map_err(classifier_error)?;
    let parameters = RandomForestClassifierParameters {
        n_trees: trees,
        seed,
        keep_samples: true,
        ..RandomForestClassifierParameters::default()
    };
    let forest = Forest::fit(&matrix, &samples.classes, parameters).map_err(classifier_error)?;
    let predicted = forest.predict_oob(&matrix).map_err(classifier_error)?;
    Ok(TrainedForest {
        out_of_bag: out_of_bag_accuracy(&samples.classes, &predicted),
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
    pub(crate) fn predict(&self, values: Vec<f64>) -> Result<Vec<u8>> {
        let matrix = DenseMatrix::new(values.len() / self.bands, self.bands, values, false)
            .map_err(classifier_error)?;
        self.forest.predict(&matrix).map_err(classifier_error)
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
        classified(out, input, self.resolution, |values| self.predict(values))
    }
}
