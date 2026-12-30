use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::elements::{
    BandMath, BlockedCrossings, BlockedCrossingsSettings, Burn, CarveLines, ClipRaster, Combine,
    CorrectedDem, DepressionRouting, Focal, FocalOp, RaiseWalls, Rasterize,
};
use geoplumb::{Bbox, Graph, NodeId, Source};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use terrano_core::{BinaryOp, Neighborhood, SampleFormat, SunPosition};

use super::OpenedRaster;
use super::cost::{Kernel, LevelCells};
use super::joins::{
    add_mosaic, add_pansharpen, add_stack, add_sun_incidence, check_colour_image, extent_of_all,
};
use super::other_rasters::{
    HeightUnit, OtherRasters, PreparedOthers, RasterId, check_bands, shared_extent,
};
use super::published::PublishedOp;
use super::shapes::{Outline, VALUE_PROPERTY, ValuedShapes};
use super::suitability::SuitabilityMap;
use crate::config::{BinaryOpConfig, WallBase, WorkAreaConfig};
use crate::fire::{FireArea, FireConditions, FireResult, add_fire};
use crate::{numbered_lines, region_bbox, wide_lines};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WindowStatistic {
    Mean,
    Median,
    Min,
    Max,
    Sum,
    Range,
    StandardDeviation,
}

impl From<WindowStatistic> for FocalOp {
    fn from(statistic: WindowStatistic) -> FocalOp {
        match statistic {
            WindowStatistic::Mean => FocalOp::Mean,
            WindowStatistic::Median => FocalOp::Median,
            WindowStatistic::Min => FocalOp::Min,
            WindowStatistic::Max => FocalOp::Max,
            WindowStatistic::Sum => FocalOp::Sum,
            WindowStatistic::Range => FocalOp::Range,
            WindowStatistic::StandardDeviation => FocalOp::StandardDeviation,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum DiversityMeasure {
    #[default]
    Shannon,
    Simpson,
    Pielou,
    Richness,
}

impl From<DiversityMeasure> for FocalOp {
    fn from(measure: DiversityMeasure) -> FocalOp {
        match measure {
            DiversityMeasure::Shannon => FocalOp::Shannon,
            DiversityMeasure::Simpson => FocalOp::Simpson,
            DiversityMeasure::Pielou => FocalOp::Pielou,
            DiversityMeasure::Richness => FocalOp::Richness,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum WindowShape {
    #[default]
    Square,
    Circle,
}

// ops that a layer file has in another form or not at all
pub(super) enum GraphOp {
    // the raster on its work grid is the result
    WorkGridOnly,
    Focal {
        statistic: FocalOp,
        radius: u32,
        shape: WindowShape,
    },
    RemoveDepressions {
        method: DepressionRouting,
    },
    Combine {
        other: RasterId,
        op: BinaryOpConfig,
    },
    BlockedCrossings {
        roads: ValuedShapes,
        streams: ValuedShapes,
        road_width_metres: f64,
        least_dam_metres: f64,
    },
    CarveLines {
        lines: ValuedShapes,
        least_width_metres: f64,
        extra_depth_metres: f64,
    },
    RaiseWalls {
        lines: ValuedShapes,
        least_width_metres: f64,
        top_metres: f64,
        top_measured_from: WallBase,
    },
    HeightChange {
        earlier: RasterId,
        earlier_unit: Option<HeightUnit>,
        error_limit: f64,
    },
    ClipToOutline {
        outline: Outline,
    },
    StackBands {
        others: Vec<RasterId>,
    },
    Suitability(Box<SuitabilityMap>),
    Mosaic {
        others: Vec<RasterId>,
    },
    Rasterize {
        features: ValuedShapes,
    },
    WithClasses {
        classes: RasterId,
    },
    Pansharpen {
        colours: RasterId,
    },
    WithSunIncidence {
        dem: RasterId,
        height_unit: Option<HeightUnit>,
        sun: SunPosition,
    },
    Fire {
        fuel: RasterId,
        conditions: FireConditions,
        result: FireResult,
    },
}

pub(super) struct GraphOpInputs<'a> {
    pub(super) first: NodeId,
    pub(super) others: &'a PreparedOthers,
    pub(super) work_area: &'a WorkAreaConfig,
    pub(super) formats: Vec<SampleFormat>,
    pub(super) first_source: &'a Arc<dyn Source>,
    pub(super) is_the_rasters: bool,
}

impl GraphOp {
    // the part of the first raster that is computed, in its crs
    pub(super) fn extent(
        &self,
        raster: &OpenedRaster,
        others: &OtherRasters,
    ) -> Result<Bbox, String> {
        match self {
            GraphOp::WorkGridOnly
            | GraphOp::Focal { .. }
            | GraphOp::RemoveDepressions { .. }
            | GraphOp::BlockedCrossings { .. }
            | GraphOp::CarveLines { .. }
            | GraphOp::RaiseWalls { .. }
            | GraphOp::StackBands { .. }
            | GraphOp::Suitability(_) => Ok(raster.extent),
            GraphOp::Mosaic { others: ids } => extent_of_all(raster, ids, others),
            GraphOp::Rasterize { features } => {
                let touched = features
                    .0
                    .extent_in(&raster.crs)?
                    .intersects(&raster.extent);
                touched
                    .then_some(raster.extent)
                    .ok_or_else(|| "the shapes do not touch the raster".to_string())
            }
            GraphOp::WithClasses { classes: id }
            | GraphOp::WithSunIncidence { dem: id, .. }
            | GraphOp::Fire { fuel: id, .. } => {
                let other = &others.get(id).raster;
                if other.bands != 1 {
                    return Err(format!(
                        "the second raster has {} bands, and the op reads one: pick it with bandmath, such as b0",
                        other.bands
                    ));
                }
                shared_extent(raster, other)
            }
            GraphOp::Pansharpen { colours } => {
                let colours = &others.get(colours).raster;
                check_colour_image(raster, colours)?;
                shared_extent(raster, colours)
            }
            GraphOp::Combine { other: id, .. } | GraphOp::HeightChange { earlier: id, .. } => {
                let other = others.get(id);
                check_bands(raster, other)?;
                shared_extent(raster, &other.raster)
            }
            GraphOp::ClipToOutline { outline } => outline
                .0
                .extent_in(&raster.crs)?
                .intersection(&raster.extent)
                .ok_or_else(|| "the outline does not touch the raster".to_string()),
        }
    }

    pub(super) fn add_to(
        &self,
        graph: &mut Graph,
        inputs: &GraphOpInputs<'_>,
    ) -> Result<NodeId, String> {
        let GraphOpInputs {
            first,
            others,
            work_area,
            ..
        } = *inputs;
        Ok(match self {
            GraphOp::WorkGridOnly => first,
            GraphOp::Focal {
                statistic,
                radius,
                shape,
            } => {
                let shape = match shape {
                    WindowShape::Square => Neighborhood::Square,
                    WindowShape::Circle => Neighborhood::Circle,
                };
                let focal = Focal::new(*statistic, *radius).with_shape(shape);
                graph.add_transform(first, Box::new(focal))
            }
            GraphOp::RemoveDepressions { method } => {
                let region = region_bbox(work_area.region);
                let corrected = CorrectedDem::new(work_area.crs.0.clone(), region, *method);
                graph.add_transform(first, Box::new(corrected))
            }
            GraphOp::BlockedCrossings {
                roads,
                streams,
                road_width_metres,
                least_dam_metres,
            } => {
                let crs = &work_area.crs.0;
                let settings = BlockedCrossingsSettings {
                    crs: crs.clone(),
                    region: region_bbox(work_area.region),
                    roads: numbered_lines(roads, crs)?,
                    streams: numbered_lines(streams, crs)?,
                    road_width_metres: *road_width_metres,
                    least_height: *least_dam_metres,
                };
                graph.add_transform(first, Box::new(BlockedCrossings::new(settings)))
            }
            GraphOp::CarveLines {
                lines,
                least_width_metres,
                extra_depth_metres,
            } => {
                let crs = &work_area.crs.0;
                let wide = wide_lines(lines, crs, *least_width_metres)?;
                lines.check_two_ends()?;
                let region = region_bbox(work_area.region);
                let carved = CarveLines::new(crs.clone(), region, wide, *extra_depth_metres);
                graph.add_transform(first, Box::new(carved))
            }
            GraphOp::RaiseWalls {
                lines,
                least_width_metres,
                top_metres,
                top_measured_from,
            } => {
                let crs = &work_area.crs.0;
                let lines = wide_lines(lines, crs, *least_width_metres)?;
                let region = region_bbox(work_area.region);
                let crest = top_measured_from.crest(*top_metres);
                let raised = RaiseWalls::new(crs.clone(), region, lines, crest);
                graph.add_transform(first, Box::new(raised))
            }
            GraphOp::Combine { other, op } => {
                let other = others.get(other)?.add_to(graph, work_area);
                graph.add_fanin(&[first, other], Box::new(Combine::new((*op).into())))
            }
            GraphOp::HeightChange {
                earlier,
                earlier_unit,
                error_limit,
            } => {
                let earlier = others
                    .get(earlier)?
                    .add_heights_to(graph, work_area, *earlier_unit);
                let subtracted = Combine::new(BinaryOp::Subtract);
                let change = graph.add_fanin(&[first, earlier], Box::new(subtracted));
                let above_the_limit = format!("where(abs(b0) < {error_limit}, 0, b0)");
                let above_the_limit = BandMath::new(&above_the_limit).map_err(|e| e.to_string())?;
                graph.add_transform(change, Box::new(above_the_limit))
            }
            GraphOp::ClipToOutline { outline } => {
                let outline = graph.add_source(Box::new(outline.0.source(work_area)?));
                graph.add_fanin(&[first, outline], Box::new(ClipRaster::new(None)))
            }
            GraphOp::StackBands { others } => {
                let numbers = others.iter().map(|id| (id, ValueKind::Continuous));
                add_stack(graph, inputs, numbers)?
            }
            GraphOp::Suitability(map) => map.add_to(graph, inputs)?,
            GraphOp::Mosaic { others } => add_mosaic(graph, inputs, others)?,
            GraphOp::Rasterize { features } => {
                let features = graph.add_source(Box::new(features.0.source(work_area)?));
                let burn = Burn::Property(VALUE_PROPERTY.to_string());
                graph.add_transform(features, Box::new(Rasterize { burn }))
            }
            GraphOp::WithClasses { classes } => {
                add_stack(graph, inputs, [(classes, ValueKind::Categorical)])?
            }
            GraphOp::Pansharpen { colours } => add_pansharpen(graph, inputs, colours)?,
            GraphOp::WithSunIncidence {
                dem,
                height_unit,
                sun,
            } => add_sun_incidence(graph, inputs, dem, *height_unit, *sun)?,
            GraphOp::Fire {
                fuel,
                conditions,
                result,
            } => {
                let fuel = others.get(fuel)?.add_to(graph, work_area);
                let heights_and_classes = [first, fuel];
                let area = FireArea {
                    crs: &work_area.crs.0,
                    region: Some(region_bbox(work_area.region)),
                };
                add_fire(graph, heights_and_classes, area, conditions, result)?
            }
        })
    }
}

pub(super) fn kernel_of_graph_op(op: &PublishedOp, level: &LevelCells) -> Kernel {
    // a chunk is computed with every corner of the shapes near it
    let of_corners = |corners: usize| {
        const NANOSECONDS_PER_CORNER: f64 = 150.0;
        let chunks = (level.cells / level.chunk_px.powi(2)).ceil();
        chunks * corners as f64 * NANOSECONDS_PER_CORNER
    };
    match op {
        PublishedOp::HeightChange { .. } => level.per_value(140.0, 260.0),
        PublishedOp::ClipToOutline { outline } => level.by_chunks(
            level.cells * (30.0 + 30.0 * level.raster_bands) + of_corners(outline.0.corners()),
            260.0,
        ),
        PublishedOp::Rasterize { features } => {
            level.by_chunks(level.cells * 40.0 + of_corners(features.0.corners()), 120.0)
        }
        PublishedOp::Suitability(map) => {
            let bands = level.raster_bands + map.rasters_beside_the_first() as f64;
            level.by_chunks(
                level.cells * (60.0 + 120.0 * bands) + of_corners(map.corners()),
                260.0,
            )
        }
        PublishedOp::ClassStatistics { .. } => level.per_value(130.0, 160.0),
        PublishedOp::Pansharpen { .. } => level.per_value(250.0, 260.0),
        PublishedOp::TopographicCorrection { .. } => {
            level.by_chunks(level.cells * (6000.0 + 100.0 * level.raster_bands), 260.0)
        }
        _ => level.per_value(80.0, 260.0),
    }
}
