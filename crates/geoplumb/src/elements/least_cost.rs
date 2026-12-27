use std::collections::HashMap;

use crate::bands::RasterBands;
use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, SetField,
    ValueKind,
};
use crate::chunk::{Chunk, RasterChunk, VectorChunk, VectorFeature, tile_contains};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::check_crs_and_region;
use crate::elements::raster_vector::raster_to_features;
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use serde_json::Value;
use terrano_core::{GridCell, LeastCosts, Raster, cumulative_cost, walking_time};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TravelCost {
    PerCrsUnit,
    WalkingTime,
}

impl TravelCost {
    fn name(self) -> &'static str {
        match self {
            TravelCost::PerCrsUnit => "cost",
            TravelCost::WalkingTime => "walking_time",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LeastCostSearch {
    pub crs: Crs,
    pub region: Bbox,
    pub starts: Vec<Coord>,
    pub travel_cost: TravelCost,
}

struct SearchedRegion {
    grid: RasterChunk,
    surface: Raster,
    least_costs: LeastCosts,
}

impl SearchedRegion {
    fn center(&self, cell: GridCell) -> Coord {
        Coord::new(
            self.grid.bbox.min_x + (cell.column as f64 + 0.5) * self.grid.resolution,
            self.grid.bbox.max_y - (cell.row as f64 + 0.5) * self.grid.resolution,
        )
    }
}

fn cell_with_value(
    surface: &Raster,
    grid: &RasterChunk,
    point: &Coord,
    role: &str,
) -> Result<GridCell> {
    let cell = GridCell {
        row: ((grid.bbox.max_y - point.y) / grid.resolution).floor() as usize,
        column: ((point.x - grid.bbox.min_x) / grid.resolution).floor() as usize,
    };
    match surface.get(cell.row, cell.column) {
        Some(value) if !surface.is_nodata(value) => Ok(cell),
        _ => Err(Error::LeastCostInput(format!(
            "the {role} at {}, {} is on a nodata cell at {} per pixel",
            point.x, point.y, grid.resolution
        ))),
    }
}

impl LeastCostSearch {
    fn input(&self) -> CapsSet {
        CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(1),
            crs: SetField::one(self.crs.clone()),
            value_kinds: match self.travel_cost {
                TravelCost::PerCrsUnit => SetField::Any,
                TravelCost::WalkingTime => SetField::one(BandKinds::from(ValueKind::Continuous)),
            },
            ..RasterPattern::default()
        }))
    }

    fn check_point(&self, point: &Coord, role: &str) -> Result<()> {
        if tile_contains(&self.region, point.x, point.y) {
            return Ok(());
        }
        let Bbox {
            min_x,
            min_y,
            max_x,
            max_y,
        } = self.region;
        Err(Error::InvalidGraph(format!(
            "the {role} at {}, {} in {} is outside the region {:?}",
            point.x,
            point.y,
            self.crs,
            [min_x, min_y, max_x, max_y]
        )))
    }

    fn check(&self, element: &str) -> Result<()> {
        check_crs_and_region(element, &self.crs, &self.region)?;
        if self.travel_cost == TravelCost::WalkingTime && self.crs == Crs::web_mercator() {
            return Err(Error::InvalidGraph(format!(
                "{element} needs ground distances, and those of web mercator are too long by \
                 1 / cos(latitude), so name another projected crs such as a utm zone"
            )));
        }
        if self.starts.is_empty() {
            return Err(Error::InvalidGraph(format!("{element} needs a start")));
        }
        self.starts
            .iter()
            .try_for_each(|start| self.check_point(start, "start"))
    }

    fn run(
        &self,
        out: &WindowReq,
        input: &Chunk,
        data_bounds: Option<Bbox>,
    ) -> Result<SearchedRegion> {
        let grid = input.raster()?.crop_to(&out.bbox);
        let mut surface = grid.band_within(0, data_bounds)?.into_owned();
        let starts = self
            .starts
            .iter()
            .map(|start| cell_with_value(&surface, &grid, start, "start"))
            .collect::<Result<Vec<_>>>()?;
        let least_costs = match self.travel_cost {
            TravelCost::PerCrsUnit => {
                surface.cell_size = grid.resolution;
                cumulative_cost(&surface, &starts)
            }
            TravelCost::WalkingTime => {
                surface.cell_size = grid.resolution * self.crs.metres_per_unit()?;
                walking_time(&surface, &starts)
            }
        }
        .map_err(|error| match error {
            terrano_core::Error::InvalidInput(reason) => Error::LeastCostInput(format!(
                "in the region at {} per pixel, {reason}",
                grid.resolution
            )),
            other => Error::Terrano(other),
        })?;
        Ok(SearchedRegion {
            grid,
            surface,
            least_costs,
        })
    }
}

pub struct CumulativeCost {
    search: LeastCostSearch,
    data_bounds: Option<Bbox>,
}

impl CumulativeCost {
    pub fn new(search: LeastCostSearch) -> CumulativeCost {
        CumulativeCost {
            search,
            data_bounds: None,
        }
    }
}

impl Transform for CumulativeCost {
    fn identity(&self) -> String {
        format!("CumulativeCost {:?}", self.search)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            self.search.input(),
            ValueKind::Continuous,
            Dtype::F64,
        )
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.search.check(match self.search.travel_cost {
            TravelCost::PerCrsUnit => "cumulative cost",
            TravelCost::WalkingTime => "walking time",
        })
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.search.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let searched = self.search.run(out, input, self.data_bounds)?;
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![searched.least_costs.into_costs()])?,
            ..searched.grid
        }))
    }
}

pub struct LeastCostPath {
    search: LeastCostSearch,
    destination: Coord,
    data_bounds: Option<Bbox>,
}

impl LeastCostPath {
    pub fn new(search: LeastCostSearch, destination: Coord) -> LeastCostPath {
        LeastCostPath {
            search,
            destination,
            data_bounds: None,
        }
    }
}

impl Transform for LeastCostPath {
    fn identity(&self) -> String {
        format!(
            "LeastCostPath {:?} destination={:?}",
            self.search, self.destination
        )
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(self.search.input())
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.search.check("least cost path")?;
        self.search.check_point(&self.destination, "destination")
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.search.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let searched = self.search.run(out, input, self.data_bounds)?;
        let destination = cell_with_value(
            &searched.surface,
            &searched.grid,
            &self.destination,
            "destination",
        )?;
        let path = searched.least_costs.path_to(destination).ok_or_else(|| {
            Error::LeastCostInput(format!(
                "nodata cells separate the destination at {}, {} from every start at {} per pixel",
                self.destination.x, self.destination.y, out.resolution
            ))
        })?;
        let costs = searched.least_costs.costs();
        let total = costs.data()[destination.row * costs.width() + destination.column];
        let feature = VectorFeature {
            id: 1,
            geometry: FeatureGeometry::LineString(LineString::new(
                path.iter().map(|cell| searched.center(*cell)).collect(),
            )),
            properties: HashMap::from([(
                self.search.travel_cost.name().to_string(),
                Value::from(total),
            )]),
        };
        // a start and a destination in one cell have no line between them
        let features = if path.len() > 1 {
            vec![feature]
        } else {
            Vec::new()
        };
        Ok(Chunk::Vector(VectorChunk::new(
            features,
            out.bbox,
            out.resolution,
            searched.grid.crs.clone(),
        )))
    }
}
