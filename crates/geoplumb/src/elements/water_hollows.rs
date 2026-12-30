use std::collections::HashMap;

use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, SetField,
    ValueKind,
};
use crate::chunk::{Chunk, RasterChunk, VectorChunk, VectorFeature};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{check_crs_and_region, check_ground_distances};
use crate::elements::raster_vector::{
    MOST_OUTLINE_POINTS, class_outlines, points_of_outlines, raster_to_features,
};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use serde_json::{Value, json};
use terrano_core::{GridCell, Raster, WaterHollows as FoundHollows, height_gaps, water_hollows};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{MultiPolygon, Point};

#[derive(Debug, Clone)]
pub struct HollowSearch {
    pub crs: Crs,
    pub region: Bbox,
    pub smallest_cubic_metres: f64,
}

impl HollowSearch {
    fn input(&self) -> CapsSet {
        CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(1),
            crs: SetField::one(self.crs.clone()),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        }))
    }

    fn check(&self) -> Result<()> {
        check_crs_and_region("water hollows", &self.crs, &self.region)?;
        check_ground_distances("water hollows", &self.crs)?;
        let smallest = self.smallest_cubic_metres;
        if !(smallest.is_finite() && smallest >= 0.0) {
            return Err(Error::InvalidGraph(format!(
                "water hollows: smallest_cubic_metres is {smallest}, not a volume"
            )));
        }
        Ok(())
    }

    fn dem(
        &self,
        out: &WindowReq,
        grid: &RasterChunk,
        data_bounds: Option<Bbox>,
    ) -> Result<Raster> {
        let mut dem = grid.band_within(0, data_bounds)?.into_owned();
        dem.cell_size = out.resolution * self.crs.metres_per_unit()?;
        Ok(dem)
    }
}

pub struct WaterHollows {
    search: HollowSearch,
    data_bounds: Option<Bbox>,
}

impl WaterHollows {
    pub fn new(search: HollowSearch) -> WaterHollows {
        WaterHollows {
            search,
            data_bounds: None,
        }
    }
}

fn properties<const COUNT: usize>(named: [(&str, Value); COUNT]) -> HashMap<String, Value> {
    named
        .map(|(name, value)| (name.to_string(), value))
        .into_iter()
        .collect()
}

const LARGEST_VOLUME_TRIED: f64 = 1e9;

fn check_outline_points(found: &mut FoundHollows, smallest_cubic_metres: f64) -> Result<()> {
    let points = points_of_outlines(&found.numbers);
    if points <= MOST_OUTLINE_POINTS {
        return Ok(());
    }
    let tens = std::iter::successors(Some(10.0), |volume| Some(volume * 10.0));
    let larger = tens
        .skip_while(|volume| *volume <= smallest_cubic_metres)
        .take_while(|volume| *volume <= LARGEST_VOLUME_TRIED);
    let mut fitting_cubic_metres = None;
    for volume in larger {
        let kept = found
            .hollows
            .partition_point(|hollow| hollow.volume >= volume);
        if kept == 0 {
            break;
        }
        for number in found.numbers.data_mut() {
            if *number > kept as f64 {
                *number = f64::NAN;
            }
        }
        if points_of_outlines(&found.numbers) <= MOST_OUTLINE_POINTS {
            fitting_cubic_metres = Some(volume);
            break;
        }
    }
    Err(Error::TooManyHollows {
        hollows: found.hollows.len(),
        points,
        most: MOST_OUTLINE_POINTS,
        fitting_cubic_metres,
    })
}

const MOST_GAPS_SHOWN: usize = 1000;

impl Transform for WaterHollows {
    fn identity(&self) -> String {
        format!("WaterHollows {:?}", self.search)
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(self.search.input())
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.search.check()
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.search.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let grid = input.raster()?.crop_to(&out.bbox);
        let smallest = self.search.smallest_cubic_metres;
        let (gaps, mut found) = {
            let dem = self.search.dem(out, &grid, self.data_bounds)?;
            (height_gaps(&dem, smallest), water_hollows(&dem, smallest))
        };
        check_outline_points(&mut found, smallest)?;
        let outlines = class_outlines(found.numbers, out)?;
        let middle_of = |cell: GridCell| {
            FeatureGeometry::Point(Point::new(
                out.bbox.min_x + (cell.column as f64 + 0.5) * out.resolution,
                out.bbox.max_y - (cell.row as f64 + 0.5) * out.resolution,
            ))
        };
        let count = found.hollows.len() as u64;
        let mut features = Vec::with_capacity(found.hollows.len());
        let mut spill_features = Vec::with_capacity(found.hollows.len());
        // hollows are numbered from 1 and class_outlines gives them in that order
        for ((number, polygons), hollow) in outlines.into_iter().zip(found.hollows) {
            let id = number as u64;
            features.push(VectorFeature {
                id,
                geometry: FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons)),
                properties: properties([
                    ("hollow", json!(id)),
                    ("square_metres", json!(hollow.area)),
                    ("cubic_metres", json!(hollow.volume)),
                    ("greatest_depth", json!(hollow.greatest_depth)),
                    ("mean_depth", json!(hollow.volume / hollow.area)),
                    ("water_level", json!(hollow.water_level)),
                    ("spills_at_edge", json!(hollow.spills_at_edge)),
                ]),
            });
            spill_features.push(VectorFeature {
                id: count + id,
                geometry: middle_of(hollow.spill),
                properties: properties([
                    ("spill_of_hollow", json!(id)),
                    ("water_level", json!(hollow.water_level)),
                ]),
            });
        }
        features.append(&mut spill_features);
        let gaps_in_hollows = gaps.iter().filter(|gap| gap.volume_when_closed > 0.0);
        let gaps_in_hollows = gaps_in_hollows.count();
        let shown = gaps.iter().take(MOST_GAPS_SHOWN).enumerate();
        features.extend(shown.map(|(index, gap)| VectorFeature {
            id: 2 * count + 1 + index as u64,
            geometry: middle_of(gap.lowest_beside),
            properties: properties([
                ("gap", json!(index + 1)),
                ("gap_square_metres", json!(gap.area)),
                ("cubic_metres_when_closed", json!(gap.volume_when_closed)),
                ("gaps_in_all", json!(gaps.len())),
                ("gaps_in_hollows", json!(gaps_in_hollows)),
            ]),
        }));
        Ok(Chunk::Vector(VectorChunk::new(
            features,
            out.bbox,
            out.resolution,
            grid.crs.clone(),
        )))
    }
}

pub struct HollowDepth {
    search: HollowSearch,
    data_bounds: Option<Bbox>,
}

impl HollowDepth {
    pub fn new(search: HollowSearch) -> HollowDepth {
        HollowDepth {
            search,
            data_bounds: None,
        }
    }
}

impl Transform for HollowDepth {
    fn identity(&self) -> String {
        format!("HollowDepth {:?}", self.search)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            self.search.input(),
            ValueKind::Continuous,
            Dtype::F32,
        )
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.search.check()
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.search.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let grid = input.raster()?.crop_to(&out.bbox);
        let dem = self.search.dem(out, &grid, self.data_bounds)?;
        let found = water_hollows(&dem, self.search.smallest_cubic_metres);
        let mut depths = found.numbers;
        for (cell, ground) in depths.data_mut().iter_mut().zip(dem.data()) {
            if !cell.is_nan() {
                *cell = found.hollows[*cell as usize - 1].water_level - ground;
            }
        }
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(vec![narrowed_raster(Dtype::F32, &depths)?])?,
            ..grid
        }))
    }
}
