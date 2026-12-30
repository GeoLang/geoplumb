use std::collections::HashMap;

use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, SetField,
    ValueKind,
};
use crate::chunk::{Chunk, VectorChunk, VectorFeature};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{check_crs_and_region, check_ground_distances};
use crate::elements::raster_vector::{
    MOST_OUTLINE_POINTS, class_outlines, points_of_outlines, raster_to_features,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use serde_json::json;
use terrano_core::{AreaGoal, Raster, best_areas};
use topoi_core::MultiPolygon;
use topoi_core::geojson::FeatureGeometry;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum BestAreasGoal {
    LowestScore(f64),
    TotalSquareMetres(f64),
}

#[derive(Debug, Clone)]
pub struct BestAreas {
    crs: Crs,
    region: Bbox,
    smallest_square_metres: f64,
    goal: BestAreasGoal,
    data_bounds: Option<Bbox>,
}

impl BestAreas {
    pub fn new(
        crs: Crs,
        region: Bbox,
        smallest_square_metres: f64,
        goal: BestAreasGoal,
    ) -> BestAreas {
        BestAreas {
            crs,
            region,
            smallest_square_metres,
            goal,
            data_bounds: None,
        }
    }

    fn none_found(&self, scores: &Raster) -> Error {
        let highest = scores.data().iter().filter(|score| !score.is_nan());
        let highest = highest.copied().fold(f64::NEG_INFINITY, f64::max);
        let smallest = self.smallest_square_metres;
        Error::NoBestAreas(if highest == f64::NEG_INFINITY {
            "no cell of the raster has a value".to_string()
        } else {
            match self.goal {
                BestAreasGoal::LowestScore(lowest) => format!(
                    "no area of {smallest} m² has a score of {lowest} or more everywhere. The highest score of a cell is {highest}: take a lower limit or a smaller area"
                ),
                BestAreasGoal::TotalSquareMetres(_) => format!(
                    "the ground with a score has no connected area of {smallest} m²: take a smaller one"
                ),
            }
        })
    }
}

impl Transform for BestAreas {
    fn identity(&self) -> String {
        format!(
            "BestAreas crs={:?} region={:?} smallest_square_metres={:?} goal={:?}",
            self.crs, self.region, self.smallest_square_metres, self.goal
        )
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(1),
            crs: SetField::one(self.crs.clone()),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        })))
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("best areas", &self.crs, &self.region)?;
        check_ground_distances("best areas", &self.crs)?;
        let refused = |reason: String| Err(Error::InvalidGraph(format!("best areas: {reason}")));
        let smallest = self.smallest_square_metres;
        if !(smallest.is_finite() && smallest > 0.0) {
            return refused(format!(
                "the smallest area is {smallest} m², and it has to be above 0"
            ));
        }
        match self.goal {
            BestAreasGoal::LowestScore(lowest) if !lowest.is_finite() => {
                refused(format!("the lowest score is {lowest}, not a number"))
            }
            BestAreasGoal::TotalSquareMetres(wanted)
                if !(wanted.is_finite() && wanted >= smallest) =>
            {
                refused(format!(
                    "the wanted total is {wanted} m², less than one area of {smallest} m²"
                ))
            }
            _ => Ok(()),
        }
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        // 0.81 m² over cells of 0.3 x 0.3 m comes out a hair above 9
        const PART_OF_A_CELL: f64 = 1e-6;
        let cell_square_metres = (out.resolution * self.crs.metres_per_unit()?).powi(2);
        let cells_of =
            |square_metres: f64| (square_metres / cell_square_metres - PART_OF_A_CELL).ceil();
        let grid = input.raster()?.crop_to(&out.bbox);
        let is_f32 = Dtype::of(grid.bands.band(0).expect("one band")) == Dtype::F32;
        let goal = match self.goal {
            // 0.9 in an f32 raster is 0.89999998
            BestAreasGoal::LowestScore(lowest) if is_f32 => {
                AreaGoal::LowestScore(f64::from(lowest as f32))
            }
            BestAreasGoal::LowestScore(lowest) => AreaGoal::LowestScore(lowest),
            BestAreasGoal::TotalSquareMetres(wanted) => {
                AreaGoal::TotalCells(cells_of(wanted) as usize)
            }
        };
        let fewest_cells = cells_of(self.smallest_square_metres).max(1.0) as usize;
        let scores = grid.band_within(0, self.data_bounds)?;
        let found = best_areas(&scores, fewest_cells, goal);
        if found.areas.is_empty() {
            return Err(self.none_found(&scores));
        }
        drop(scores);
        let points = points_of_outlines(&found.ranks);
        if points > MOST_OUTLINE_POINTS {
            return Err(Error::NoBestAreas(format!(
                "the outlines of the {} areas have {points} corners, and {MOST_OUTLINE_POINTS} is the most: take a larger smallest area, larger cells or a smaller region",
                found.areas.len()
            )));
        }
        let score_limit = match self.goal {
            BestAreasGoal::LowestScore(lowest) => lowest,
            BestAreasGoal::TotalSquareMetres(_) => found.lowest_score,
        };
        let outlines = class_outlines(found.ranks, out)?;
        let features = outlines.into_iter().map(|(rank, polygons)| {
            let area = &found.areas[rank as usize - 1];
            VectorFeature {
                id: rank as u64,
                geometry: FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons)),
                properties: HashMap::from([
                    ("rank".to_string(), json!(rank)),
                    ("mean_score".to_string(), json!(area.mean_score)),
                    (
                        "square_metres".to_string(),
                        json!(area.cell_count as f64 * cell_square_metres),
                    ),
                    ("score_limit".to_string(), json!(score_limit)),
                ]),
            }
        });
        Ok(Chunk::Vector(VectorChunk::new(
            features.collect(),
            out.bbox,
            out.resolution,
            grid.crs.clone(),
        )))
    }
}
