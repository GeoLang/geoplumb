use std::collections::{BTreeMap, BTreeSet};

use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::labels::{Label, for_each_labelled_chunk};
use crate::window::TimeInterval;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClassPair {
    pub reference: i32,
    pub classified: i32,
}

#[derive(Debug, Default)]
pub struct ConfusionMatrix {
    pixels: BTreeMap<ClassPair, u64>,
}

#[derive(Debug, PartialEq)]
pub struct ClassMeasures {
    pub class: i32,
    pub precision: f64,
    pub recall: f64,
    pub f_score: f64,
}

#[derive(Debug, PartialEq)]
pub struct AccuracyMeasures {
    pub per_class: Vec<ClassMeasures>,
    pub kappa: f64,
    pub overall_accuracy: f64,
}

pub async fn confusion_matrix(
    engine: &Engine,
    node: NodeId,
    labels: &[Label],
    time: Option<TimeInterval>,
) -> Result<ConfusionMatrix> {
    let mut matrix = ConfusionMatrix::default();
    for_each_labelled_chunk(engine, node, labels, time, |tile, reference_classes| {
        let [band] = tile.bands.bands() else {
            return Err(Error::Kind("raster with one band of class codes"));
        };
        let classified = band.to_raster()?;
        for (&class, &reference) in classified.data().iter().zip(&reference_classes) {
            if reference.is_nan() || classified.is_nodata(class) {
                continue;
            }
            let pair = ClassPair {
                reference: reference as i32,
                classified: class as i32,
            };
            *matrix.pixels.entry(pair).or_default() += 1;
        }
        Ok(())
    })
    .await?;
    if matrix.pixels.is_empty() {
        return Err(Error::Labels(
            "no labelled pixel has a class in the classified raster".into(),
        ));
    }
    Ok(matrix)
}

fn ratio_or_zero(numerator: f64, denominator: f64) -> f64 {
    if denominator == 0.0 {
        return 0.0;
    }
    numerator / denominator
}

impl ConfusionMatrix {
    pub fn pixels(&self, pair: ClassPair) -> u64 {
        self.pixels.get(&pair).copied().unwrap_or(0)
    }

    pub fn reference_classes(&self) -> BTreeSet<i32> {
        self.pixels.keys().map(|pair| pair.reference).collect()
    }

    pub fn classified_classes(&self) -> BTreeSet<i32> {
        self.pixels.keys().map(|pair| pair.classified).collect()
    }

    pub fn pixels_outside_reference_classes(&self) -> u64 {
        let classes = self.reference_classes();
        self.pixels
            .iter()
            .filter(|(pair, _)| !classes.contains(&pair.classified))
            .map(|(_, pixels)| pixels)
            .sum()
    }

    pub fn measures(&self) -> AccuracyMeasures {
        let classes = self.reference_classes();
        let pixels = |reference, classified| {
            self.pixels(ClassPair {
                reference,
                classified,
            }) as f64
        };
        let (mut total, mut correct, mut chance) = (0.0, 0.0, 0.0);
        let mut per_class = Vec::with_capacity(classes.len());
        for &class in &classes {
            let labelled: f64 = classes.iter().map(|&other| pixels(class, other)).sum();
            let classified: f64 = classes.iter().map(|&other| pixels(other, class)).sum();
            let both = pixels(class, class);
            total += labelled;
            correct += both;
            chance += labelled * classified;
            let precision = ratio_or_zero(both, classified);
            let recall = ratio_or_zero(both, labelled);
            per_class.push(ClassMeasures {
                class,
                precision,
                recall,
                f_score: ratio_or_zero(2.0 * recall * precision, recall + precision),
            });
        }
        let overall_accuracy = ratio_or_zero(correct, total);
        let chance_agreement = ratio_or_zero(chance, total * total);
        // otb's ConfusionMatrixMeasurements gives kappa 1 when the expected chance agreement is within 1e-10 of 1
        let kappa = if 1.0 - chance_agreement <= 1e-10 {
            1.0
        } else {
            (overall_accuracy - chance_agreement) / (1.0 - chance_agreement)
        };
        AccuracyMeasures {
            per_class,
            kappa,
            overall_accuracy,
        }
    }
}
