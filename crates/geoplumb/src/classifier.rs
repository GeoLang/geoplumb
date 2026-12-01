use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};
use std::io::Write;

use smartcore::ensemble::random_forest_classifier::{
    RandomForestClassifier, RandomForestClassifierParameters,
};
use smartcore::linalg::basic::matrix::DenseMatrix;
use terrano_core::Raster;
use topoi_core::geojson::{FeatureCollection, FeatureGeometry};

use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::reproject::project_geometry;
use crate::elements::tensor::CLASS_DTYPE;
use crate::elements::vector::geometry_envelope;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::random::cell_hash;
use crate::spill::Fnv1a;
use crate::window::{Bbox, ChunkKey, WindowReq};
use crate::zonal::zone_labels;

type Forest = RandomForestClassifier<f64, u8, DenseMatrix<f64>, Vec<u8>>;

pub struct Label {
    pub geometry: FeatureGeometry,
    pub class: u8,
}

fn classifier_error(message: impl std::fmt::Display) -> Error {
    Error::Classifier(message.to_string())
}

pub fn labels_from_features(
    collection: &FeatureCollection,
    property: &str,
    from: &Crs,
    to: &Crs,
) -> Result<Vec<Label>> {
    if collection.features.is_empty() {
        return Err(classifier_error("the label file holds no features"));
    }
    let transform = projicio_core::Transform::new(&from.transform_input(), &to.transform_input())
        .map_err(|e| Error::Projection(e.to_string()))?;
    let mut labels = Vec::with_capacity(collection.features.len());
    for (index, feature) in collection.features.iter().enumerate() {
        let named = |message: String| classifier_error(format!("label feature {index}: {message}"));
        let geometry = match &feature.geometry {
            Some(
                geometry @ (FeatureGeometry::Point(_)
                | FeatureGeometry::MultiPoint(_)
                | FeatureGeometry::Polygon(_)
                | FeatureGeometry::MultiPolygon(_)),
            ) => geometry,
            Some(_) => return Err(named("labels are points or polygons".into())),
            None => return Err(named("has no geometry".into())),
        };
        let value = feature
            .properties
            .get(property)
            .ok_or_else(|| named(format!("has no {property} property")))?;
        let class = value
            .as_u64()
            .and_then(|code| u8::try_from(code).ok())
            .filter(|code| *code != u8::MAX)
            .ok_or_else(|| {
                named(format!(
                    "{property} = {value} is not a class code from 0 to 254"
                ))
            })?;
        labels.push(Label {
            geometry: project_geometry(geometry, &transform)?,
            class,
        });
    }
    Ok(labels)
}

pub struct TrainingSamples {
    pub values: Vec<f64>,
    pub classes: Vec<u8>,
    pub bands: usize,
    pub resolution: f64,
}

struct Candidate {
    priority: u64,
    values: Vec<f64>,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Candidate) -> bool {
        self.priority == other.priority
    }
}

impl Eq for Candidate {}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Candidate) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Candidate {
    fn cmp(&self, other: &Candidate) -> Ordering {
        self.priority.cmp(&other.priority)
    }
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
    let envelopes: Vec<Bbox> = labels
        .iter()
        .map(|label| {
            let envelope = geometry_envelope(&label.geometry);
            Bbox::new(
                envelope.min_x,
                envelope.min_y,
                envelope.max_x,
                envelope.max_y,
            )
            .expand(resolution)
        })
        .collect();
    let keys: BTreeSet<ChunkKey> = envelopes
        .iter()
        .flat_map(|envelope| grid.cover(envelope, 0))
        .collect();
    let mut kept: BTreeMap<u8, BinaryHeap<Candidate>> = BTreeMap::new();
    let mut bands = 0;
    for key in keys {
        let bbox = grid.chunk_bbox(key);
        let shapes: Vec<(FeatureGeometry, f64)> = labels
            .iter()
            .zip(&envelopes)
            .filter(|(_, envelope)| envelope.intersects(&bbox))
            .map(|(label, _)| (label.geometry.clone(), f64::from(label.class)))
            .collect();
        let chunk = engine
            .pull(
                node,
                WindowReq {
                    bbox,
                    resolution,
                    time: None,
                },
            )
            .await?;
        let tile = chunk.raster()?;
        let rasters: Vec<Cow<'_, Raster>> = tile
            .bands
            .bands()
            .iter()
            .map(|band| band.to_raster())
            .collect();
        bands = rasters.len();
        let first_column = ((tile.bbox.min_x - grid.origin_x) / resolution).round() as i64;
        let first_row = ((grid.origin_y - tile.bbox.max_y) / resolution).round() as i64;
        let columns = tile.width();
        for (pixel, class) in zone_labels(&shapes, tile).into_iter().enumerate() {
            if class.is_nan() {
                continue;
            }
            let values: Vec<f64> = rasters.iter().map(|raster| raster.data()[pixel]).collect();
            if values
                .iter()
                .zip(&rasters)
                .any(|(value, raster)| raster.is_nodata(*value))
            {
                continue;
            }
            let column = first_column + (pixel % columns) as i64;
            let row = first_row + (pixel / columns) as i64;
            // a priority hashed from the cell keeps the sample independent of tile order
            let candidate = Candidate {
                priority: cell_hash(seed, column as u64, row as u64),
                values,
            };
            let heap = kept.entry(class as u8).or_default();
            if heap.len() < max_samples_per_class {
                heap.push(candidate);
                continue;
            }
            let mut highest = heap.peek_mut().expect("a full heap has a top");
            if candidate.priority < highest.priority {
                *highest = candidate;
            }
        }
    }
    let mut features_per_class: BTreeMap<u8, usize> = BTreeMap::new();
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
    for (class, heap) in kept {
        for candidate in heap.into_sorted_vec() {
            values.extend(candidate.values);
            classes.push(class);
        }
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

pub fn training_key(
    chain_identity: u64,
    labels: &[Label],
    max_samples_per_class: usize,
    trees: u16,
    seed: u64,
) -> u64 {
    let mut key = Fnv1a::new();
    let settings = format!("{chain_identity:016x} {max_samples_per_class} {trees} {seed}\n");
    key.update(settings.as_bytes());
    for label in labels {
        writeln!(key, "{} {:?}", label.class, label.geometry).expect("hashing never fails");
    }
    key.finish()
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

impl Transform for ForestClassifier {
    fn identity(&self) -> String {
        format!(
            "ForestClassifier bands={} resolution={:?} trees={} seed={} training={:016x}",
            self.bands, self.resolution, self.trees, self.seed, self.training_digest
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::Derived {
            input: CapsSet::one(CapsPattern::Raster(RasterPattern {
                bands: SetField::one(self.bands as u16),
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

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let (columns, rows) = (input.width(), input.height());
        let mut classes = vec![f64::NAN; columns * rows];
        if out.resolution <= 2.0 * self.resolution {
            let rasters: Vec<Cow<'_, Raster>> = input
                .bands
                .bands()
                .iter()
                .map(|band| band.to_raster())
                .collect();
            let mut valid = Vec::new();
            let mut values = Vec::new();
            for pixel in 0..columns * rows {
                let row: Vec<f64> = rasters.iter().map(|raster| raster.data()[pixel]).collect();
                if row
                    .iter()
                    .zip(&rasters)
                    .any(|(value, raster)| raster.is_nodata(*value))
                {
                    continue;
                }
                valid.push(pixel);
                values.extend(row);
            }
            if !valid.is_empty() {
                let matrix = DenseMatrix::new(valid.len(), self.bands, values, false)
                    .map_err(classifier_error)?;
                let predicted = self.forest.predict(&matrix).map_err(classifier_error)?;
                for (pixel, class) in valid.into_iter().zip(predicted) {
                    classes[pixel] = f64::from(class);
                }
            }
        }
        let classes = Raster::from_vec(columns, rows, classes, input.resolution, f64::NAN)?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(vec![narrowed_raster(CLASS_DTYPE, &classes)])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
