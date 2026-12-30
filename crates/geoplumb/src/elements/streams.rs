use std::collections::HashMap;

use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, VectorChunk, VectorFeature, tile_contains};
use crate::element::{InputArea, Transform};
use crate::elements::hydrology::{
    DepressionRouting, cell_center, check_crs_and_region, check_ground_distances,
    check_stream_threshold, drained_flow_directions,
};
use crate::elements::raster_vector::{class_outlines, raster_to_features};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use serde_json::{Value, json};
use terrano_core::{
    GridCell, Raster, StreamNetwork, flow_accumulation, flow_direction, flow_path, path_length,
    stream_basins,
};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString, MultiPolygon};

pub const MOST_STREAM_POINTS: usize = 500_000;
pub const MOST_STREAM_BASIN_CORNERS: usize = 1_000_000;

#[derive(Debug, Clone)]
pub struct StreamSettings {
    pub crs: Crs,
    pub region: Bbox,
    pub stream_square_metres: f64,
}

impl StreamSettings {
    fn check(&self, element: &str) -> Result<()> {
        check_crs_and_region(element, &self.crs, &self.region)?;
        check_ground_distances(element, &self.crs)?;
        check_stream_threshold(element, self.stream_square_metres)
    }
}

fn dem_to_features(crs: &Crs) -> Constraint {
    raster_to_features(CapsSet::one(CapsPattern::Raster(RasterPattern {
        bands: SetField::one(1),
        crs: SetField::one(crs.clone()),
        value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
        ..RasterPattern::default()
    })))
}

struct Ground {
    crs: Crs,
    data_bounds: Option<Bbox>,
}

impl Ground {
    fn cell_metres(&self, out: &WindowReq) -> Result<f64> {
        Ok(out.resolution * self.crs.metres_per_unit()?)
    }

    fn heights(&self, out: &WindowReq, input: &Chunk) -> Result<Raster> {
        let dem = input.raster()?.crop_to(&out.bbox);
        let mut heights = dem.band_within(0, self.data_bounds)?.into_owned();
        heights.cell_size = self.cell_metres(out)?;
        Ok(heights)
    }

    fn drained_directions(&self, out: &WindowReq, input: &Chunk) -> Result<Raster> {
        let breach = DepressionRouting::Breach;
        let drained = drained_flow_directions(out, input, self.data_bounds, breach)?;
        let codes = drained.bands.band(0).expect("one band").to_raster()?;
        let mut codes = codes.into_owned();
        codes.cell_size = self.cell_metres(out)?;
        Ok(codes)
    }
}

fn fewest_upstream_cells(directions: &Raster, stream_square_metres: f64) -> f64 {
    stream_square_metres / directions.cell_size.powi(2) - 1.0
}

fn check_size(of_what: &str, count: usize, most: usize) -> Result<()> {
    if count > most {
        return Err(Error::StreamInput(format!(
            "{of_what} are more than {most}, which is the most: choose a larger smallest catchment, \
             a larger cell size or a smaller area"
        )));
    }
    Ok(())
}

fn line_through(cells: &[GridCell], out: &WindowReq) -> FeatureGeometry {
    let points = cells.iter().map(|cell| cell_center(out, cell));
    FeatureGeometry::LineString(LineString::new(points.collect()))
}

struct Descent {
    length_metres: f64,
    fall_metres: f64,
}

impl Descent {
    fn along(cells: &[GridCell], heights: &Raster) -> Descent {
        let height = |cell: &GridCell| heights.data()[cell.row * heights.width() + cell.column];
        Descent {
            length_metres: path_length(cells, heights.cell_size),
            fall_metres: height(&cells[0]) - height(&cells[cells.len() - 1]),
        }
    }

    fn properties(&self) -> [(&'static str, Value); 3] {
        [
            ("length_metres", json!(self.length_metres)),
            ("fall_metres", json!(self.fall_metres)),
            ("slope", json!(self.fall_metres / self.length_metres)),
        ]
    }
}

fn named(properties: impl IntoIterator<Item = (&'static str, Value)>) -> HashMap<String, Value> {
    properties
        .into_iter()
        .map(|(name, value)| (name.to_string(), value))
        .collect()
}

fn id_of(index: usize) -> u64 {
    index as u64 + 1
}

fn features_in(out: &WindowReq, crs: &Crs, features: Vec<VectorFeature>) -> Chunk {
    Chunk::Vector(VectorChunk::new(
        features,
        out.bbox,
        out.resolution,
        crs.clone(),
    ))
}

pub struct StreamLines {
    settings: StreamSettings,
    data_bounds: Option<Bbox>,
}

impl StreamLines {
    pub fn new(settings: StreamSettings) -> StreamLines {
        StreamLines {
            settings,
            data_bounds: None,
        }
    }
}

impl Transform for StreamLines {
    fn identity(&self) -> String {
        format!("StreamLines {:?}", self.settings)
    }

    fn constraint(&self) -> Constraint {
        dem_to_features(&self.settings.crs)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.settings.check("stream lines")
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.settings.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let ground = Ground {
            crs: self.settings.crs.clone(),
            data_bounds: self.data_bounds,
        };
        let directions = ground.drained_directions(out, input)?;
        let square_metres = directions.cell_size.powi(2);
        let pieces = {
            let fewest = fewest_upstream_cells(&directions, self.settings.stream_square_metres);
            let upstream_cells = flow_accumulation(&directions);
            let network = StreamNetwork::new(&directions, &upstream_cells, fewest);
            let points = network.size().points;
            check_size("the points of the stream lines", points, MOST_STREAM_POINTS)?;
            network.pieces()
        };
        drop(directions);
        let heights = ground.heights(out, input)?;
        let features = pieces.iter().enumerate().map(|(index, piece)| {
            let of_the_line = Descent::along(&piece.cells, &heights).properties();
            let upstream = (piece.upstream_cells + 1.0) * square_metres;
            VectorFeature {
                id: id_of(index),
                geometry: line_through(&piece.cells, out),
                properties: named(of_the_line.into_iter().chain([
                    ("piece", json!(id_of(index))),
                    ("flows_into", json!(piece.downstream.map(id_of))),
                    ("strahler_order", json!(piece.strahler)),
                    ("shreve_order", json!(piece.shreve)),
                    ("horton_order", json!(piece.horton)),
                    ("upstream_square_metres", json!(upstream)),
                ])),
            }
        });
        Ok(features_in(out, &self.settings.crs, features.collect()))
    }
}

const CORNERS: &str = "the corners of the basins";

fn corners_of(basins: &Raster) -> usize {
    let (width, height) = (basins.width(), basins.height());
    // cells of no basin are NaN, which is no other cell's label
    let label = |row: usize, column: usize| {
        let inside = row < height && column < width;
        inside.then(|| basins.data()[row * width + column])
    };
    let mut corners = 0;
    for row in 0..height {
        for column in 0..width {
            let own = label(row, column);
            if own.is_some_and(f64::is_nan) {
                continue;
            }
            for (other_row, other_column) in [
                (row.wrapping_sub(1), column.wrapping_sub(1)),
                (row.wrapping_sub(1), column + 1),
                (row + 1, column.wrapping_sub(1)),
                (row + 1, column + 1),
            ] {
                let across = label(row, other_column) == own;
                let down = label(other_row, column) == own;
                let is_corner = match (across, down) {
                    (false, false) => true,
                    (true, true) => label(other_row, other_column) != own,
                    _ => false,
                };
                corners += usize::from(is_corner);
            }
        }
    }
    corners
}

pub struct StreamBasins {
    settings: StreamSettings,
    data_bounds: Option<Bbox>,
}

impl StreamBasins {
    pub fn new(settings: StreamSettings) -> StreamBasins {
        StreamBasins {
            settings,
            data_bounds: None,
        }
    }
}

impl Transform for StreamBasins {
    fn identity(&self) -> String {
        format!("StreamBasins {:?}", self.settings)
    }

    fn constraint(&self) -> Constraint {
        dem_to_features(&self.settings.crs)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        self.settings.check("stream basins")
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.settings.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let ground = Ground {
            crs: self.settings.crs.clone(),
            data_bounds: self.data_bounds,
        };
        let directions = ground.drained_directions(out, input)?;
        let pieces = {
            let fewest = fewest_upstream_cells(&directions, self.settings.stream_square_metres);
            let upstream_cells = flow_accumulation(&directions);
            let network = StreamNetwork::new(&directions, &upstream_cells, fewest);
            let fewest_corners = 4 * network.size().pieces;
            check_size(CORNERS, fewest_corners, MOST_STREAM_BASIN_CORNERS)?;
            network.pieces()
        };
        let basins = stream_basins(&directions, &pieces);
        drop(directions);
        check_size(CORNERS, corners_of(&basins), MOST_STREAM_BASIN_CORNERS)?;
        let mut cells = vec![0u64; pieces.len()];
        for label in basins.data().iter().filter(|label| !label.is_nan()) {
            cells[*label as usize - 1] += 1;
        }
        let square_metres = basins.cell_size.powi(2);
        let outlines = class_outlines(basins, out)?;
        let features = outlines.into_iter().map(|(label, polygons)| {
            let index = label as usize - 1;
            VectorFeature {
                id: id_of(index),
                geometry: FeatureGeometry::MultiPolygon(MultiPolygon::new(polygons)),
                properties: named([
                    ("piece", json!(id_of(index))),
                    ("flows_into", json!(pieces[index].downstream.map(id_of))),
                    ("square_metres", json!(cells[index] as f64 * square_metres)),
                ]),
            }
        });
        Ok(features_in(out, &self.settings.crs, features.collect()))
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum RaindropEnd {
    #[default]
    Edge,
    FirstHollow,
}

#[derive(Debug, Clone)]
pub struct RaindropSettings {
    pub crs: Crs,
    pub region: Bbox,
    pub start: Coord,
    pub ends_at: RaindropEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PathEnd {
    Edge,
    BesideNoHeight,
    Hollow,
}

impl PathEnd {
    fn of(heights: &Raster, cell: &GridCell) -> PathEnd {
        let has_height = |row: usize, column: usize| {
            heights
                .get(row, column)
                .is_some_and(|height| !heights.is_nodata(height))
        };
        let on_edge = cell.row == 0
            || cell.column == 0
            || cell.row + 1 == heights.height()
            || cell.column + 1 == heights.width();
        if on_edge {
            return PathEnd::Edge;
        }
        let has_neighbours = (cell.row - 1..=cell.row + 1)
            .all(|row| (cell.column - 1..=cell.column + 1).all(|column| has_height(row, column)));
        match has_neighbours {
            true => PathEnd::Hollow,
            false => PathEnd::BesideNoHeight,
        }
    }
}

pub struct RaindropPath {
    settings: RaindropSettings,
    data_bounds: Option<Bbox>,
}

impl RaindropPath {
    pub fn new(settings: RaindropSettings) -> RaindropPath {
        RaindropPath {
            settings,
            data_bounds: None,
        }
    }
}

impl Transform for RaindropPath {
    fn identity(&self) -> String {
        format!("RaindropPath {:?}", self.settings)
    }

    fn constraint(&self) -> Constraint {
        dem_to_features(&self.settings.crs)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        let RaindropSettings {
            crs, region, start, ..
        } = &self.settings;
        check_crs_and_region("raindrop path", crs, region)?;
        check_ground_distances("raindrop path", crs)?;
        if !tile_contains(region, start.x, start.y) {
            return Err(Error::InvalidGraph(
                "raindrop path: the start is outside the area".into(),
            ));
        }
        Ok(())
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.settings.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let RaindropSettings {
            crs,
            start,
            ends_at,
            ..
        } = &self.settings;
        let ground = Ground {
            crs: crs.clone(),
            data_bounds: self.data_bounds,
        };
        let heights = ground.heights(out, input)?;
        let first = GridCell {
            row: ((out.bbox.max_y - start.y) / out.resolution).floor() as usize,
            column: ((start.x - out.bbox.min_x) / out.resolution).floor() as usize,
        };
        let has_height = heights
            .get(first.row, first.column)
            .is_some_and(|height| !heights.is_nodata(height));
        if !has_height {
            return Err(Error::StreamInput(
                "the ground at the start of the raindrop has no height".into(),
            ));
        }
        let directions = match ends_at {
            RaindropEnd::Edge => ground.drained_directions(out, input)?,
            RaindropEnd::FirstHollow => flow_direction(&heights),
        };
        let cells = flow_path(&directions, first);
        let end = PathEnd::of(&heights, cells.last().expect("a path has its start"));
        if cells.len() == 1 {
            let place = match end {
                PathEnd::Edge => "at the edge of the area",
                PathEnd::BesideNoHeight => "beside ground without a height",
                PathEnd::Hollow => "in a hollow or on flat ground",
            };
            return Err(Error::StreamInput(format!(
                "the raindrop starts {place} and goes nowhere from there, so pick another point"
            )));
        }
        let descent = Descent::along(&cells, &heights).properties();
        let path = VectorFeature {
            id: 1,
            geometry: line_through(&cells, out),
            properties: named(descent.into_iter().chain([("ends", json!(end))])),
        };
        Ok(features_in(out, crs, vec![path]))
    }
}
