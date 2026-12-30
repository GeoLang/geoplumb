use geoplumb::export::{COG_TILE_PX, ExportGrid};
use geoplumb::{Bbox, Chunk, VectorFeature, WindowReq};
use serde_json::json;
use terrano_core::Raster;
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Point};

use super::SolvedChain;
use super::from_examples::{ExamplesRun, FoundFeatures};
use super::other_rasters::HeightUnit;
use super::report::ReportValue;
use super::shapes::{VALUE_PROPERTY, ValuedShapes, lines_of};
use super::summary::RasterOpSummary;

struct SurveyPoint {
    longitude_latitude: Coord,
    place: Coord,
    height: f64,
}

struct HeightErrors {
    mean: f64,
    root_mean_square: f64,
    percentile_95: f64,
    largest: f64,
    is_mostly_one_offset: bool,
}

fn percentile(sorted: &[f64], share: f64) -> f64 {
    let rank = share * (sorted.len() - 1) as f64;
    let (below, above) = (sorted[rank.floor() as usize], sorted[rank.ceil() as usize]);
    below + rank.fract() * (above - below)
}

fn sorted(values: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut values: Vec<f64> = values.collect();
    values.sort_unstable_by(f64::total_cmp);
    values
}

// heights are not measured any better, and rounding alone gives points the same tiny error
const LEAST_METRES: f64 = 0.01;

impl HeightErrors {
    fn of(errors: &[f64]) -> HeightErrors {
        let count = errors.len() as f64;
        let sizes = sorted(errors.iter().map(|error| error.abs()));
        // a mean is changed by a mistake in one point, and a median is not
        let median = percentile(&sorted(errors.iter().copied()), 0.5);
        let from_median = sorted(errors.iter().map(|error| (error - median).abs()));
        let squares: f64 = errors.iter().map(|error| error * error).sum();
        HeightErrors {
            mean: errors.iter().sum::<f64>() / count,
            root_mean_square: (squares / count).sqrt(),
            percentile_95: percentile(&sizes, 0.95),
            largest: sizes[sizes.len() - 1],
            is_mostly_one_offset: median.abs() > LEAST_METRES.max(percentile(&from_median, 0.95)),
        }
    }

    fn has_a_gross_error(&self) -> bool {
        self.largest > LEAST_METRES.max(10.0 * self.percentile_95)
    }
}

fn row_and_column_of_block(place: &Coord, grid: &ExportGrid) -> (i64, i64) {
    let side = COG_TILE_PX as f64 * grid.pixel_size;
    let blocks = |distance: f64| (distance / side).floor() as i64;
    (
        blocks(grid.origin_y - place.y),
        blocks(place.x - grid.origin_x),
    )
}

pub(super) fn height_between_cells(heights: &Raster, column: f64, row: f64) -> Option<f64> {
    // the middle of the north-west cell is at 0, 0
    let (west, north) = (column.floor(), row.floor());
    let (east_share, south_share) = (column - west, row - north);
    let corners = [
        (0.0, 0.0, (1.0 - east_share) * (1.0 - south_share)),
        (1.0, 0.0, east_share * (1.0 - south_share)),
        (0.0, 1.0, (1.0 - east_share) * south_share),
        (1.0, 1.0, east_share * south_share),
    ];
    // a point on the middle of a cell has shares of 1e-9 of the cells beside it from rounding
    const SHARE_OF_ROUNDING: f64 = 1e-6;
    // three cells alone have the height of another place, metres off on a slope
    let mut height = 0.0;
    for (across, down, share) in corners {
        if share < SHARE_OF_ROUNDING {
            continue;
        }
        let (column, row) = (west + across, north + down);
        let is_on_chunk = (0.0..heights.width() as f64).contains(&column)
            && (0.0..heights.height() as f64).contains(&row);
        let value = is_on_chunk
            .then(|| heights.data()[row as usize * heights.width() + column as usize])
            .filter(|value| value.is_finite() && !heights.is_nodata(*value))?;
        height += share * value;
    }
    Some(height)
}

pub(super) fn check_points(points: &ValuedShapes) -> Result<(), String> {
    match points.0.are_points() {
        true => Ok(()),
        false => Err("the survey points have lines or areas among them".to_string()),
    }
}

impl ExamplesRun<'_> {
    fn survey_points(
        &self,
        points: &ValuedShapes,
        unit: HeightUnit,
    ) -> Result<Vec<SurveyPoint>, String> {
        let heights = points.0.numbers(VALUE_PROPERTY);
        let placed = points.0.geometries_in(self.crs)?;
        let geometries = points.0.geometries().zip(&placed);
        Ok(geometries
            .zip(heights)
            .flat_map(|((in_degrees, placed), height)| {
                let coords = |of: &FeatureGeometry| -> Vec<Coord> {
                    lines_of(of).into_iter().flatten().copied().collect()
                };
                let pairs = coords(in_degrees).into_iter().zip(coords(placed));
                pairs.map(move |(longitude_latitude, place)| SurveyPoint {
                    longitude_latitude,
                    place,
                    height: height * unit.metres(),
                })
            })
            .collect())
    }

    pub(super) async fn height_accuracy(
        &self,
        points: &ValuedShapes,
        unit: HeightUnit,
    ) -> Result<FoundFeatures, String> {
        let points = self.survey_points(points, unit)?;
        let SolvedChain { engine, node } = self.image()?;
        let area = self.grid.bbox();
        // points of a file in any order decode its blocks over and over
        let mut by_block: Vec<usize> = (0..points.len()).collect();
        by_block.sort_by_key(|index| row_and_column_of_block(&points[*index].place, self.grid));
        let mut model_heights: Vec<Option<f64>> = vec![None; points.len()];
        for index in by_block {
            let Coord { x, y } = points[index].place;
            let is_inside =
                area.min_x <= x && x <= area.max_x && area.min_y <= y && y <= area.max_y;
            if !is_inside {
                continue;
            }
            let around = WindowReq {
                bbox: Bbox::new(x, y, x, y).expand(self.grid.pixel_size),
                resolution: self.grid.pixel_size,
                time: None,
            };
            let pulled = engine.pull(node, around).await.and_then(Chunk::into_raster);
            let chunk = pulled.map_err(|e| e.to_string())?;
            let heights = chunk.bands.band(0).expect("one band").to_raster();
            let heights = heights.map_err(|e| e.to_string())?;
            let column = (x - chunk.bbox.min_x) / chunk.resolution - 0.5;
            let row = (chunk.bbox.max_y - y) / chunk.resolution - 0.5;
            model_heights[index] = height_between_cells(&heights, column, row);
        }

        let compared = points.iter().zip(&model_heights);
        let errors: Vec<f64> = compared
            .filter_map(|(point, model)| model.map(|model| model - point.height))
            .collect();
        if errors.is_empty() {
            return Err(
                "no survey point lies between cells of the terrain model that have a height"
                    .to_string(),
            );
        }
        let measures = HeightErrors::of(&errors);
        let mut values = vec![
            ReportValue::new("Points compared", errors.len() as f64, ""),
            ReportValue::new("Mean error, model less survey", measures.mean, "m"),
            ReportValue::new(
                "Root mean square error (RMSE)",
                measures.root_mean_square,
                "m",
            ),
            ReportValue::new("95th percentile of the errors", measures.percentile_95, "m"),
            ReportValue::new(
                "Accuracy at 95 % by NSSDA (1.96 x RMSE)",
                1.96 * measures.root_mean_square,
                "m",
            ),
            ReportValue::new("Largest error", measures.largest, "m"),
        ];
        let mut notes = Vec::new();
        let without_height = points.len() - errors.len();
        if without_height > 0 {
            values.push(ReportValue::new(
                "Points without a height in the model",
                without_height as f64,
                "",
            ));
            notes.push("Points outside the terrain model, on its outermost half cell, or beside a cell without a height are not in the figures.");
        }
        // the asprs standard of 2023, and 20 in the nssda of 1998
        const FEWEST_POINTS: usize = 30;
        if errors.len() < FEWEST_POINTS {
            notes.push("Fewer than 30 points say little about the whole terrain model. The US standard NSSDA asks for at least 20, and the one of ASPRS since 2023 for 30.");
        }
        if errors.len() > 1 && measures.is_mostly_one_offset {
            notes.push("Nearly all points are off by the same height. The heights of the model and of the survey can be above different levels.");
        }
        if measures.has_a_gross_error() {
            notes.push("The largest error is over ten times the 95th percentile. Look for a mistake in the height or the place of that point. It makes the mean error, the RMSE and the NSSDA figure larger.");
        }
        let features =
            points
                .iter()
                .zip(&model_heights)
                .enumerate()
                .map(|(index, (point, model))| VectorFeature {
                    id: index as u64 + 1,
                    geometry: FeatureGeometry::Point(Point(point.longitude_latitude)),
                    properties: [
                        ("survey_height", json!(point.height)),
                        ("model_height", json!(model)),
                        ("error", json!(model.map(|model| model - point.height))),
                    ]
                    .map(|(name, value)| (name.to_string(), value))
                    .into(),
                });
        Ok(FoundFeatures {
            features: features.collect(),
            summary: RasterOpSummary::report(values, notes),
        })
    }
}
