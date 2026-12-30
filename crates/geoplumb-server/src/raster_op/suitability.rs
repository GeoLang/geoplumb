use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;

use geoplumb::caps::ValueKind;
use geoplumb::elements::ClipRaster;
use geoplumb::export::ExportGrid;
use geoplumb::{Chunk, Crs, Engine, Graph, NodeId, VectorFeature};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::Value;

use super::features::strips;
use super::graph_ops::GraphOpInputs;
use super::joins::add_stack;
use super::other_rasters::RasterId;
use super::report::ReportValue;
use super::shapes::Outline;
use super::summary::{RasterOpSummary, for_each_value, square_metres_of_a_cell_by_row};
use crate::suitability::{BandShares, SuitabilityTables};

#[derive(Debug, Clone, Deserialize, JsonSchema)]
pub(super) struct SuitabilityMap {
    #[serde(default)]
    #[schemars(title = "Other rasters of numbers, in order", length(max = 15), extend("x-values" = "raster"))]
    others: Vec<RasterId>,
    #[serde(default)]
    #[schemars(title = "Rasters of classes, in order", length(max = 15), extend("x-values" = "classes"))]
    class_rasters: Vec<RasterId>,
    #[serde(flatten)]
    pub(super) tables: SuitabilityTables,
    #[serde(default)]
    #[schemars(
        with = "Outline",
        title = "Areas that are ruled out",
        length(min = 1, max = 1000)
    )]
    ruled_out_areas: Option<Outline>,
}

impl SuitabilityMap {
    pub(super) fn rasters_beside_the_first(&self) -> usize {
        self.others.len() + self.class_rasters.len()
    }

    pub(super) fn corners(&self) -> usize {
        let areas = self.ruled_out_areas.as_ref();
        areas.map_or(0, |outline| outline.0.corners())
    }

    fn check_that_all_others_are_used(&self, inputs: &GraphOpInputs<'_>) -> Result<(), String> {
        let mut first_band = inputs.formats.len();
        for id in self.others.iter().chain(&self.class_rasters) {
            let next = first_band + inputs.others.get(id)?.formats.len();
            if !(first_band..next).any(|band| self.tables.uses_band(band)) {
                let RasterId(name) = id;
                let bands = match next - first_band {
                    1 => format!("b{first_band}"),
                    _ => format!("b{first_band} to b{}", next - 1),
                };
                return Err(format!(
                    "the raster {name}, {bands}, has no score and rules nothing out: give it a score or leave it out"
                ));
            }
            first_band = next;
        }
        Ok(())
    }

    pub(super) fn add_to(
        &self,
        graph: &mut Graph,
        inputs: &GraphOpInputs<'_>,
    ) -> Result<NodeId, String> {
        let element = self.tables.element()?;
        self.check_that_all_others_are_used(inputs)?;
        let stacked = self.add_stacked_to(graph, inputs)?;
        let scores = graph.add_transform(stacked, Box::new(element));
        Ok(match &self.ruled_out_areas {
            None => scores,
            Some(outline) => {
                let outline = graph.add_source(Box::new(outline.0.source(inputs.work_area)?));
                let outside = ClipRaster::new(None).keeping_the_outside();
                graph.add_fanin(&[scores, outline], Box::new(outside))
            }
        })
    }

    pub(super) fn add_stacked_to(
        &self,
        graph: &mut Graph,
        inputs: &GraphOpInputs<'_>,
    ) -> Result<NodeId, String> {
        let numbers = self.others.iter().map(|id| (id, ValueKind::Continuous));
        let classes = self.class_rasters.iter();
        let classes = classes.map(|id| (id, ValueKind::Categorical));
        match self.rasters_beside_the_first() {
            0 => Ok(inputs.first),
            _ => add_stack(graph, inputs, numbers.chain(classes)),
        }
    }

    pub(super) fn raster_of_each_band(
        &self,
        inputs: &GraphOpInputs<'_>,
    ) -> Result<Vec<String>, String> {
        let mut raster_of_band = vec!["the first raster".to_string(); inputs.formats.len()];
        for id in self.others.iter().chain(&self.class_rasters) {
            let RasterId(name) = id;
            let bands = inputs.others.get(id)?.formats.len();
            raster_of_band.extend(vec![format!("the raster {name}"); bands]);
        }
        Ok(raster_of_band)
    }
}

pub(super) struct GivenRasters {
    pub(super) engine: Engine,
    pub(super) node: NodeId,
    pub(super) raster_of_band: Vec<String>,
}

impl GivenRasters {
    async fn square_metres_without_a_value(
        &self,
        bands: &BTreeSet<usize>,
        row_square_metres: &[f64],
        grid: &ExportGrid,
    ) -> Result<BTreeMap<usize, f64>, String> {
        let mut without_a_value: BTreeMap<usize, f64> =
            bands.iter().map(|band| (*band, 0.0)).collect();
        let mut first_row = 0;
        for strip in strips(grid) {
            let pulled = self.engine.pull(self.node, strip).await;
            let pulled = pulled.and_then(Chunk::into_raster);
            let pulled = pulled.map_err(|e| e.to_string())?;
            for (band, square_metres) in &mut without_a_value {
                let cells = pulled
                    .bands
                    .band(*band)
                    .expect("configure refuses a missing band");
                let cells = cells.to_raster().map_err(|e| e.to_string())?;
                let rows = cells.data().chunks(cells.width());
                for (row, values) in rows.enumerate() {
                    let empty = values.iter().filter(|value| cells.is_nodata(**value));
                    *square_metres += empty.count() as f64 * row_square_metres[first_row + row];
                }
            }
            first_row += pulled.height();
        }
        Ok(without_a_value)
    }
}

const ADVICE_ON_MASKS: &str = "Ground has no score where a raster that only rules ground out has no value. Write a number that is not ruled out into its outside, such as 0, or make polygons of it with Outlines of classes and pick them as the areas that are ruled out.";

pub(super) async fn report_of_suitability(
    file: File,
    tables: &SuitabilityTables,
    given: &GivenRasters,
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<RasterOpSummary, String> {
    let row_square_metres = square_metres_of_a_cell_by_row(crs, grid)?;
    let (mut with_score, mut weighted) = (0.0, 0.0);
    let (mut lowest, mut highest) = (f64::INFINITY, f64::NEG_INFINITY);
    for_each_value(file, |_, row, score| {
        with_score += row_square_metres[row];
        weighted += score * row_square_metres[row];
        lowest = lowest.min(score);
        highest = highest.max(score);
    })
    .map_err(|e| e.to_string())?;
    let whole: f64 = row_square_metres
        .iter()
        .map(|cell| cell * grid.cols as f64)
        .sum();
    let without = whole - with_score;
    const LARGEST_SHARE_WITHOUT_A_NOTE: f64 = 0.5;
    let bands = match without > LARGEST_SHARE_WITHOUT_A_NOTE * whole {
        true => tables.bands_that_only_rule_out(),
        false => BTreeSet::new(),
    };
    let mut without_a_value = match bands.is_empty() {
        true => BTreeMap::new(),
        false => {
            given
                .square_metres_without_a_value(&bands, &row_square_metres, grid)
                .await?
        }
    };
    if with_score == 0.0 {
        without_a_value.retain(|_, square_metres| *square_metres > 0.0);
        let reasons = "no ground has a score: all of it is ruled out, has a class that is not in its table, or lies where one of the rasters has no value";
        if without_a_value.is_empty() {
            return Err(reasons.into());
        }
        let gaps = without_a_value.iter().map(|(band, square_metres)| {
            let share = 100.0 * square_metres / whole;
            let raster = &given.raster_of_band[*band];
            format!("b{band}, {raster}, has no value in {share:.1} % of the area. ")
        });
        let gaps: String = gaps.collect();
        return Err(format!("{reasons}. {gaps}{ADVICE_ON_MASKS}"));
    }
    without_a_value
        .retain(|_, square_metres| *square_metres > LARGEST_SHARE_WITHOUT_A_NOTE * whole);
    let mut values = vec![
        ReportValue::new("Area with a score", with_score, "m²"),
        ReportValue::new("Mean score", weighted / with_score, ""),
        ReportValue::new("Lowest score", lowest, ""),
        ReportValue::new("Highest score", highest, ""),
    ];
    let BandShares {
        by_band,
        consistency_ratio,
    } = tables.shares()?;
    values.extend(
        by_band.iter().map(|(band, share)| {
            ReportValue::new(format!("Weight of b{band}"), 100.0 * share, "%")
        }),
    );
    if let Some(ratio) = consistency_ratio {
        values.push(ReportValue::new(
            "Consistency ratio of the comparisons, 0.1 is the most",
            ratio,
            "",
        ));
    }
    let mut notes = Vec::new();
    // sums of the same cells in another order differ in the last digits
    if without > whole * 1e-9 {
        values.push(ReportValue::new("Area without a score", without, "m²"));
        notes.push("Ground has no score where it is ruled out, where its class is not in the table, and where a raster that has a weight or rules ground out has no value.");
    }
    if !without_a_value.is_empty() {
        notes.push(ADVICE_ON_MASKS);
    }
    values.extend(without_a_value.into_iter().map(|(band, square_metres)| {
        let raster = &given.raster_of_band[band];
        ReportValue::new(
            format!("Area where b{band}, {raster}, has no value"),
            square_metres,
            "m²",
        )
    }));
    Ok(RasterOpSummary::Report {
        values,
        notes,
        shown: None,
    })
}

pub(super) fn report_of_best_areas(
    features: &[VectorFeature],
    wanted_square_metres: Option<f64>,
) -> RasterOpSummary {
    let number = |feature: &VectorFeature, property: &str| {
        let value = feature.properties.get(property).and_then(Value::as_f64);
        value.expect("every area has its numbers")
    };
    let areas = features.iter().map(|area| number(area, "square_metres"));
    let total: f64 = areas.clone().sum();
    let weighted = features
        .iter()
        .map(|area| number(area, "mean_score") * number(area, "square_metres"));
    let best = features.first().expect("an op without an area fails");
    let values = vec![
        ReportValue::new("Areas", features.len() as f64, ""),
        ReportValue::new("Size of all", total, "m²"),
        ReportValue::new("Largest area", areas.fold(0.0, f64::max), "m²"),
        ReportValue::new("Mean score of all", weighted.sum::<f64>() / total, ""),
        ReportValue::new("Mean score of the best", number(best, "mean_score"), ""),
        ReportValue::new("Score limit", number(best, "score_limit"), ""),
    ];
    let mut notes = Vec::new();
    // sums of the same cells in another order differ in the last digits
    if wanted_square_metres.is_some_and(|wanted| total < wanted * (1.0 - 1e-9)) {
        notes.push("The total area is not reached, although every cell with a score was taken into account. The other ground is in patches under the smallest area.");
    }
    const CLOSE_TO_THE_WANTED: f64 = 1.1;
    if wanted_square_metres.is_some_and(|wanted| total > wanted * CLOSE_TO_THE_WANTED) {
        notes.push("The areas are larger than the total you asked for. Many cells have exactly the score of the limit, or join patches that were too small, so any higher limit gives less than the total.");
    }
    RasterOpSummary::Report {
        values,
        notes,
        shown: None,
    }
}
