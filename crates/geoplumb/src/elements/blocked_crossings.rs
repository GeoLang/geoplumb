use std::collections::HashMap;

use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, RasterPattern, SetField, ValueKind,
};
use crate::chunk::{Chunk, VectorChunk, VectorFeature, tile_contains};
use crate::element::{InputArea, Transform};
use crate::elements::carve_lines::{check_lines_touch, digest_of_lines, points_on_grid};
use crate::elements::hydrology::{check_crs_and_region, check_ground_distances};
use crate::elements::raster_vector::raster_to_features;
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use serde_json::json;
use terrano_core::{BlockedCrossing, CrossingSearch, blocked_crossings};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Envelope, LineString, Point, RTree, segment_intersection};

#[derive(Debug, Clone)]
pub struct NumberedLine {
    // in the crs of the dem
    pub line: LineString,
    pub number: f64,
}

pub struct BlockedCrossingsSettings {
    pub crs: Crs,
    pub region: Bbox,
    pub roads: Vec<NumberedLine>,
    pub streams: Vec<NumberedLine>,
    pub road_width_metres: f64,
    pub least_height: f64,
}

pub struct LineCrossing {
    pub at: Coord,
    // in the list of indexed lines
    pub line: usize,
}

struct IndexedSide {
    line: usize,
    ends: [Coord; 2],
}

pub struct IndexedLines {
    sides: Vec<IndexedSide>,
    index: RTree,
}

fn envelope_of([from, to]: [Coord; 2]) -> Envelope {
    Envelope::new(
        from.x.min(to.x),
        from.y.min(to.y),
        from.x.max(to.x),
        from.y.max(to.y),
    )
}

impl IndexedLines {
    pub fn new<'a>(lines: impl IntoIterator<Item = &'a [Coord]>) -> IndexedLines {
        let mut sides = Vec::new();
        for (line, corners) in lines.into_iter().enumerate() {
            sides.extend(corners.windows(2).map(|ends| IndexedSide {
                line,
                ends: [ends[0], ends[1]],
            }));
        }
        let envelopes: Vec<Envelope> = sides.iter().map(|side| envelope_of(side.ends)).collect();
        IndexedLines {
            sides,
            index: RTree::new(&envelopes),
        }
    }

    pub fn crossings_within(&self, corners: &[Coord], area: &Bbox) -> Vec<LineCrossing> {
        let mut crossings = Vec::new();
        for ends in corners.windows(2) {
            for side in self.index.search(&envelope_of([ends[0], ends[1]])) {
                let IndexedSide { line, ends: side } = &self.sides[side];
                let at = segment_intersection(ends[0], ends[1], side[0], side[1]);
                let at = at.filter(|at| tile_contains(area, at.x, at.y));
                crossings.extend(at.map(|at| LineCrossing { at, line: *line }));
            }
        }
        crossings
    }
}

pub struct BlockedCrossings {
    settings: BlockedCrossingsSettings,
    data_bounds: Option<Bbox>,
}

impl BlockedCrossings {
    pub fn new(settings: BlockedCrossingsSettings) -> BlockedCrossings {
        BlockedCrossings {
            settings,
            data_bounds: None,
        }
    }
}

impl Transform for BlockedCrossings {
    fn identity(&self) -> String {
        let BlockedCrossingsSettings {
            crs,
            region,
            roads,
            streams,
            road_width_metres,
            least_height,
        } = &self.settings;
        let [roads, streams] = [roads, streams].map(|lines| {
            let numbers: Vec<f64> = lines.iter().map(|line| line.number).collect();
            let digest = digest_of_lines(lines.iter().map(|line| &line.line));
            format!("{digest:016x} {numbers:?}")
        });
        format!(
            "BlockedCrossings crs={crs:?} region={region:?} roads={roads} streams={streams} \
             road_width_metres={road_width_metres:?} least_height={least_height:?}"
        )
    }

    fn constraint(&self) -> Constraint {
        raster_to_features(CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(1),
            crs: SetField::one(self.settings.crs.clone()),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        })))
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        let BlockedCrossingsSettings {
            crs,
            region,
            roads,
            streams,
            road_width_metres,
            least_height,
        } = &self.settings;
        check_crs_and_region("blocked crossings", crs, region)?;
        check_ground_distances("blocked crossings", crs)?;
        for (name, value) in [
            ("the width of a road", road_width_metres),
            ("the least height of a dam", least_height),
        ] {
            if !(value.is_finite() && *value > 0.0) {
                return Err(Error::InvalidGraph(format!(
                    "blocked crossings: {name} is {value}, and it has to be above 0"
                )));
            }
        }
        for (name, lines) in [("roads", roads), ("streams", streams)] {
            let lines = lines.iter().map(|line| &line.line);
            check_lines_touch(&format!("blocked crossings, {name}"), lines, region)?;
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
        let settings = &self.settings;
        let grid = input.raster()?.crop_to(&out.bbox);
        let dem = grid.band_within(0, self.data_bounds)?;
        let cell_metres = out.resolution * settings.crs.metres_per_unit()?;
        // half the road, and two cells of the ground beside it
        let reach_cells = (settings.road_width_metres / 2.0 / cell_metres).ceil() as usize + 2;
        let search = CrossingSearch {
            reach_cells,
            least_height: settings.least_height,
        };
        let roads = IndexedLines::new(settings.roads.iter().map(|road| road.line.coords()));

        let mut features = Vec::new();
        for stream in &settings.streams {
            let crossed = roads.crossings_within(stream.line.coords(), &out.bbox);
            let places = LineString::new(crossed.iter().map(|crossed| crossed.at).collect());
            let stream_corners = points_on_grid(&stream.line, out);
            let crossings = points_on_grid(&places, out);
            let blocked = blocked_crossings(&dem, &stream_corners, &crossings, search);
            for BlockedCrossing {
                crossing,
                dam_height,
            } in blocked
            {
                let LineCrossing { at, line } = crossed[crossing];
                let road = settings.roads[line].number;
                features.push(VectorFeature {
                    id: features.len() as u64 + 1,
                    geometry: FeatureGeometry::Point(Point(at)),
                    properties: HashMap::from([
                        ("dam_metres".to_string(), json!(dam_height)),
                        ("road".to_string(), json!(road)),
                        ("stream".to_string(), json!(stream.number)),
                    ]),
                });
            }
        }
        Ok(Chunk::Vector(VectorChunk::new(
            features,
            out.bbox,
            out.resolution,
            grid.crs.clone(),
        )))
    }
}
