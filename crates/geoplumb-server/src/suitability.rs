use std::collections::{BTreeMap, BTreeSet};

use geoplumb::elements::Suitability;
use schemars::JsonSchema;
use serde::Deserialize;
use terrano_core::{Criterion, MOST_COMPARED, RuledOutValues, Scoring, pairwise_weights};

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct LineScore {
    #[schemars(title = "Raster number", range(min = 0, max = 63))]
    band: usize,
    #[schemars(title = "Value with score 0")]
    worst: f64,
    #[schemars(title = "Value with score 1")]
    best: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RangeScore {
    #[schemars(title = "Raster number", range(min = 0, max = 63))]
    band: usize,
    #[schemars(title = "Score 0 below")]
    zero_below: f64,
    #[schemars(title = "Score 1 from")]
    best_from: f64,
    #[schemars(title = "Score 1 up to")]
    best_to: f64,
    #[schemars(title = "Score 0 above")]
    zero_above: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct ClassScore {
    #[schemars(title = "Raster number", range(min = 0, max = 63))]
    band: usize,
    #[schemars(title = "Class")]
    class: f64,
    #[schemars(title = "Score", range(min = 0.0, max = 1.0))]
    score: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BandWeight {
    #[schemars(title = "Raster number", range(min = 0, max = 63))]
    band: usize,
    #[schemars(title = "Weight", range(min = 0.000001))]
    weight: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct BandComparison {
    #[schemars(title = "Raster that matters more", range(min = 0, max = 63))]
    more_important: usize,
    #[schemars(title = "Raster that matters less", range(min = 0, max = 63))]
    less_important: usize,
    #[schemars(title = "How many times more", range(min = 1.0, max = 9.0))]
    times: f64,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct RuledOutBand {
    #[schemars(title = "Raster number", range(min = 0, max = 63))]
    band: usize,
    #[schemars(title = "From")]
    from: f64,
    #[schemars(title = "Up to, included")]
    to: f64,
}

#[derive(Debug, Clone, Default, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct SuitabilityTables {
    #[serde(default)]
    #[schemars(
        title = "Straight line: more is better, or less is better",
        length(max = 64)
    )]
    pub(crate) lines: Vec<LineScore>,
    #[serde(default)]
    #[schemars(title = "Good range: best between two values", length(max = 64))]
    pub(crate) ranges: Vec<RangeScore>,
    #[serde(default)]
    #[schemars(title = "Scores of classes", length(max = 1000))]
    pub(crate) classes: Vec<ClassScore>,
    #[serde(default)]
    #[schemars(title = "Weights, in any unit", length(max = 64))]
    pub(crate) weights: Vec<BandWeight>,
    #[serde(default)]
    #[schemars(title = "Or compare every two that have a score", length(max = 45))]
    pub(crate) comparisons: Vec<BandComparison>,
    #[serde(default)]
    #[schemars(
        title = "Values that are ruled out, classes only from the rasters of classes",
        length(max = 64)
    )]
    pub(crate) ruled_out: Vec<RuledOutBand>,
}

pub(crate) struct BandShares {
    pub(crate) by_band: BTreeMap<usize, f64>,
    // none for typed weights
    pub(crate) consistency_ratio: Option<f64>,
}

impl SuitabilityTables {
    fn scorings(&self) -> Result<BTreeMap<usize, Scoring>, String> {
        let mut by_band = BTreeMap::new();
        for ClassScore { band, class, score } in &self.classes {
            let scoring = by_band
                .entry(*band)
                .or_insert_with(|| Scoring::Classes(Vec::new()));
            if let Scoring::Classes(scores) = scoring {
                scores.push((*class, *score));
            }
        }
        let lines = self.lines.iter().map(|line| {
            let scoring = Scoring::StraightLine {
                worst: line.worst,
                best: line.best,
            };
            (line.band, scoring)
        });
        let ranges = self.ranges.iter().map(|range| {
            let scoring = Scoring::GoodRange {
                zero_below: range.zero_below,
                best_from: range.best_from,
                best_to: range.best_to,
                zero_above: range.zero_above,
            };
            (range.band, scoring)
        });
        for (band, scoring) in lines.chain(ranges) {
            if by_band.insert(band, scoring).is_some() {
                return Err(format!(
                    "b{band} has two scores: a band takes one line, one range or one table of classes"
                ));
            }
        }
        if by_band.is_empty() {
            return Err(
                "no band has a score yet: fill in a straight line, a good range or a table of classes for each band that counts"
                    .into(),
            );
        }
        Ok(by_band)
    }

    pub(crate) fn shares(&self) -> Result<BandShares, String> {
        let scored: Vec<usize> = self.scorings()?.into_keys().collect();
        match (self.weights.as_slice(), self.comparisons.as_slice()) {
            ([], []) => Err(
                "the bands have no weights yet: fill in the weights, or compare the bands in pairs"
                    .into(),
            ),
            (weights, []) => typed_shares(&scored, weights),
            ([], comparisons) => compared_shares(&scored, comparisons),
            _ => Err(
                "there are both weights and comparisons, and the weights come from one of them"
                    .into(),
            ),
        }
    }

    pub(crate) fn element(&self) -> Result<Suitability, String> {
        let shares = self.shares()?;
        let criteria = self
            .scorings()?
            .into_iter()
            .map(|(band, scoring)| Criterion {
                band,
                scoring,
                weight: shares.by_band[&band],
            });
        let ruled_out = self.ruled_out.iter().map(|values| RuledOutValues {
            band: values.band,
            from: values.from,
            to: values.to,
        });
        Ok(Suitability::new(criteria.collect(), ruled_out.collect()))
    }

    pub(crate) fn bands_that_only_rule_out(&self) -> BTreeSet<usize> {
        let ruled_out = self.ruled_out.iter().map(|values| values.band);
        ruled_out.filter(|band| !self.scores_band(*band)).collect()
    }

    fn scores_band(&self, band: usize) -> bool {
        self.lines.iter().any(|line| line.band == band)
            || self.ranges.iter().any(|range| range.band == band)
            || self.classes.iter().any(|class| class.band == band)
    }

    pub(crate) fn uses_band(&self, band: usize) -> bool {
        self.scores_band(band) || self.ruled_out.iter().any(|values| values.band == band)
    }
}

fn typed_shares(scored: &[usize], weights: &[BandWeight]) -> Result<BandShares, String> {
    let mut by_band = BTreeMap::new();
    for BandWeight { band, weight } in weights {
        if !scored.contains(band) {
            return Err(format!("b{band} has a weight and no score"));
        }
        if !(weight.is_finite() && *weight > 0.0) {
            return Err(format!(
                "the weight of b{band} is {weight}, and it has to be above 0"
            ));
        }
        if by_band.insert(*band, *weight).is_some() {
            return Err(format!("b{band} has two weights"));
        }
    }
    if let Some(band) = scored.iter().find(|band| !by_band.contains_key(band)) {
        return Err(format!("b{band} has a score and no weight"));
    }
    let sum: f64 = by_band.values().sum();
    for weight in by_band.values_mut() {
        *weight /= sum;
    }
    Ok(BandShares {
        by_band,
        consistency_ratio: None,
    })
}

const MOST_TIMES: f64 = 9.0;

fn three_that_disagree(bands: &[usize], table: &[Vec<f64>]) -> String {
    let told = |one: usize, other: usize| {
        let through = 3 - one - other;
        let (more, less) = match table[one][other] >= 1.0 {
            true => (one, other),
            false => (other, one),
        };
        let implied = table[more][through] * table[through][less];
        let (implied_more, implied_less, implied) = match implied >= 1.0 {
            true => (more, less, implied),
            false => (less, more, 1.0 / implied),
        };
        let implied = (implied * 10.0).round() / 10.0;
        let implied = match implied > MOST_TIMES {
            true => format!("more than {MOST_TIMES}"),
            false => implied.to_string(),
        };
        format!(
            "You have b{} over b{} {} times, and the other two make it b{} over b{} {implied} times.",
            bands[more], bands[less], table[more][less], bands[implied_more], bands[implied_less],
        )
    };
    let told = [told(0, 1), told(0, 2), told(1, 2)].join(" ");
    format!(
        "With three, each one follows from the other two. {told} Change the one you did not mean. The highest number you can type is {MOST_TIMES}, so where the other two make more than that, change one of those two as well"
    )
}

fn compared_shares(scored: &[usize], comparisons: &[BandComparison]) -> Result<BandShares, String> {
    // saaty 1980
    const HIGHEST_CONSISTENCY_RATIO: f64 = 0.1;
    if !(2..=MOST_COMPARED).contains(&scored.len()) {
        return Err(format!(
            "{} bands have a score, and 2 to {MOST_COMPARED} can be compared in pairs: fill in the weights and no comparisons",
            scored.len()
        ));
    }
    let place = |band: usize| {
        let place = scored.iter().position(|scored| *scored == band);
        place.ok_or_else(|| format!("b{band} is compared and has no score"))
    };
    let mut importance = vec![vec![None; scored.len()]; scored.len()];
    for BandComparison {
        more_important,
        less_important,
        times,
    } in comparisons
    {
        let (more, less) = (place(*more_important)?, place(*less_important)?);
        if more == less {
            return Err(format!("b{more_important} is compared with itself"));
        }
        if !(1.0..=MOST_TIMES).contains(times) {
            return Err(format!(
                "b{more_important} is {times} times as important as b{less_important}, and the numbers go from 1 to {MOST_TIMES}"
            ));
        }
        if importance[more][less].is_some() {
            return Err(format!(
                "b{more_important} and b{less_important} are compared twice"
            ));
        }
        importance[more][less] = Some(*times);
        importance[less][more] = Some(1.0 / times);
    }
    let mut table = vec![vec![1.0; scored.len()]; scored.len()];
    let mut missing = Vec::new();
    for row in 0..scored.len() {
        for column in (0..scored.len()).filter(|column| *column != row) {
            match importance[row][column] {
                Some(times) => table[row][column] = times,
                None if row < column => {
                    missing.push(format!("b{} with b{}", scored[row], scored[column]));
                }
                None => {}
            }
        }
    }
    if !missing.is_empty() {
        return Err(format!(
            "every two bands have to be compared, and these are missing: {}",
            missing.join(", ")
        ));
    }
    let found = pairwise_weights(&table).map_err(|e| e.to_string())?;
    if found.consistency_ratio > HIGHEST_CONSISTENCY_RATIO {
        let advice = match found.row_and_column_of_least_consistent {
            None => three_that_disagree(scored, &table),
            Some((row, column)) => {
                let (more, less) = match table[row][column] >= 1.0 {
                    true => (row, column),
                    false => (column, row),
                };
                let together = found.weights[more] / found.weights[less];
                format!(
                    "The one that fits the others least is b{} over b{}, {} times: all of them together make it {together:.1} times. Change that one or the others until they agree",
                    scored[more], scored[less], table[more][less]
                )
            }
        };
        return Err(format!(
            "the comparisons contradict each other: their consistency ratio is {:.2}, and {HIGHEST_CONSISTENCY_RATIO} is the most, after Saaty. {advice}",
            found.consistency_ratio
        ));
    }
    Ok(BandShares {
        by_band: scored.iter().copied().zip(found.weights).collect(),
        consistency_ratio: Some(found.consistency_ratio),
    })
}
