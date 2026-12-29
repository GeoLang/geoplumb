use std::collections::HashMap;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::{StreamExt, TryStreamExt};
use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::elements::{
    BandMath, ModelHead, OnnxModel, OnnxModelConfig, Provider, StackedBands, ToClasses, ToTensor,
};
use geoplumb::export::ExportGrid;
use geoplumb::window::WindowReq;
use geoplumb::{Crs, Engine, Graph, Source, VectorFeature};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{Value, json};
use terrano_core::{Raster, SampleFormat, polygonize};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Polygon, Ring, simplify, union, validate};

use super::features::in_lonlat;
use super::published::{check_limits, entries_of};
use super::summary::RasterOpSummary;
use super::{
    CACHE_BYTES, OpenedRaster, RasterOpRefusal, RasterOpRequest, SolvedChain, WorkGrid,
    check_request, three_digits, write_layer,
};
use crate::add_work_area;

// IGN trained FLAIR-INC on photos with cells of 0.2 m, and scaled them with these
const MODEL_CELL_METRES: f64 = 0.2;
const COARSEST_CELL_METRES: f64 = 0.3;
const MEAN: [f32; 3] = [105.08, 110.87, 101.82];
const STANDARD_DEVIATION: [f32; 3] = [52.17, 45.38, 44.0];
const BUILDING_CLASS: f64 = 0.0;
// 128 found 3367 of 6039 buildings with three times the runs of the model, 32 found 3344
const CELLS_DROPPED_AT_EDGES: u32 = 32;

// on 1 km² of Gouda 1 m found the same buildings as 0.2 m with a fifth of the points, 1.5 m found fewer
const OUTLINE_TOLERANCES_METRES: [f64; 3] = [1.0, 0.5, 0.25];

const PART_WINDOWS: usize = 14;
const BLOCK_WINDOWS: usize = 7;
const MOST_SQUARE_KILOMETRES: f64 = 25.0;
const SECONDS_PER_SQUARE_KILOMETRE: f64 = 40.0;
const MEMORY_BYTES: u64 = 1 << 30;

const PART_EXTENSION: &str = "mask";
const UNFINISHED_EXTENSION: &str = "unfinished";

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum OpInParts {
    #[schemars(
        title = "Buildings of an aerial photo",
        description = "Finds buildings in an aerial photo with cells of 0.3 m or less, as polygons with their area. The result is a draft to correct: about half of the buildings are found, houses that stand close together are joined, and sheds and dark roofs are often missed.",
        extend("x-input" = "raster", "x-metres" = true, "x-output" = "features", "x-sets-cells" = true)
    )]
    FindBuildings {
        #[serde(default = "default_smallest_square_metres")]
        #[schemars(title = "Smallest building", range(min = 10.0, max = 10000.0), extend("x-unit" = "m²"))]
        smallest_square_metres: f64,
    },
}

// 1026 of 1259 results under 50 were false on six test places
fn default_smallest_square_metres() -> f64 {
    50.0
}

pub fn find_buildings_op() -> Value {
    let mut entries = entries_of::<OpInParts>();
    entries.pop().expect("the enum has one op")
}

// cells of a part of the area, one bit each, row by row from the north west
struct BuildingMask {
    columns: usize,
    bits: Vec<u8>,
}

impl BuildingMask {
    fn empty(columns: usize, rows: usize) -> BuildingMask {
        BuildingMask {
            columns,
            bits: vec![0; (columns * rows).div_ceil(8)],
        }
    }

    fn mark(&mut self, column: usize, row: usize) {
        let cell = row * self.columns + column;
        self.bits[cell / 8] |= 1 << (cell % 8);
    }

    fn is_building(&self, column: usize, row: usize) -> bool {
        let cell = row * self.columns + column;
        self.bits[cell / 8] & (1 << (cell % 8)) != 0
    }

    fn read(path: &Path, columns: usize, rows: usize) -> Result<BuildingMask, String> {
        let bits = std::fs::read(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let expected = (columns * rows).div_ceil(8);
        if bits.len() != expected {
            return Err(format!(
                "{} has {} bytes and this part of the area has {expected}, so it is of another request",
                path.display(),
                bits.len()
            ));
        }
        Ok(BuildingMask { columns, bits })
    }

    fn write(&self, path: &Path) -> Result<(), String> {
        let unfinished = path.with_extension(UNFINISHED_EXTENSION);
        std::fs::write(&unfinished, &self.bits)
            .and_then(|()| std::fs::rename(&unfinished, path))
            .map_err(|e| format!("{}: {e}", path.display()))
    }
}

struct Tile {
    first_column: usize,
    first_row: usize,
    columns: usize,
    rows: usize,
}

impl Tile {
    fn grid(&self, whole: &ExportGrid) -> ExportGrid {
        ExportGrid {
            origin_x: whole.origin_x + self.first_column as f64 * whole.pixel_size,
            origin_y: whole.origin_y - self.first_row as f64 * whole.pixel_size,
            cols: self.columns,
            rows: self.rows,
            ..*whole
        }
    }
}

fn tiles(columns: usize, rows: usize, side: usize) -> Vec<Tile> {
    let first_columns = move || (0..columns).step_by(side);
    (0..rows)
        .step_by(side)
        .flat_map(|first_row| {
            first_columns().map(move |first_column| Tile {
                first_column,
                first_row,
                columns: side.min(columns - first_column),
                rows: side.min(rows - first_row),
            })
        })
        .collect()
}

// a checked request, for a server that leaves the model to another process
pub struct BuildingsPlan {
    work: WorkGrid,
    smallest_square_metres: f64,
}

impl BuildingsPlan {
    pub fn new(
        photo: Arc<dyn Source>,
        stored_format: SampleFormat,
        request: &RasterOpRequest,
    ) -> Result<BuildingsPlan, RasterOpRefusal> {
        check_request(request)?;
        let entry = find_buildings_op();
        check_limits("find_buildings", &request.op, &entry)
            .map_err(|reason| format!("find_buildings: {reason}"))?;
        let OpInParts::FindBuildings {
            smallest_square_metres,
        } = serde_json::from_value(request.op.clone()).map_err(|e| e.to_string())?;
        if request.cell_size_metres.is_some() {
            return Err(RasterOpRefusal::Invalid(format!(
                "leave cell_size out of the request: the model reads cells of {MODEL_CELL_METRES} m"
            )));
        }
        let raster = OpenedRaster::new(photo)?;
        if raster.bands < 3 || stored_format != SampleFormat::U8 {
            return Err(RasterOpRefusal::Invalid(
                "find_buildings reads a photo whose first three bands are red, green and blue from 0 to 255"
                    .to_string(),
            ));
        }
        let on_model_cells = RasterOpRequest {
            cell_size_metres: Some(MODEL_CELL_METRES),
            ..request.clone()
        };
        let work = raster.work_grid(&on_model_cells, true)?;
        // utm cells are up to a thousandth larger or smaller than those on the ground
        if work.raster_cell_size > COARSEST_CELL_METRES * 1.001 {
            return Err(RasterOpRefusal::Invalid(format!(
                "the cells of the photo are {} m, and buildings are found in cells of {COARSEST_CELL_METRES} m or less",
                three_digits(work.raster_cell_size)
            )));
        }
        let area = work.grid.bbox();
        let square_kilometres = area.width() * area.height() / 1e6;
        if square_kilometres > MOST_SQUARE_KILOMETRES {
            return Err(RasterOpRefusal::TooLarge {
                reason: format!(
                    "The area is {square_kilometres:.1} km², and {MOST_SQUARE_KILOMETRES} km² is the most: choose a smaller area."
                ),
                finest_cell_size_metres: None,
            });
        }
        Ok(BuildingsPlan {
            work,
            smallest_square_metres,
        })
    }

    pub fn crs(&self) -> &Crs {
        &self.work.crs
    }

    pub fn grid(&self) -> &ExportGrid {
        &self.work.grid
    }

    pub fn memory_bytes(&self) -> u64 {
        MEMORY_BYTES
    }

    pub fn estimated_time(&self) -> Duration {
        let area = self.work.grid.bbox();
        let square_kilometres = area.width() * area.height() / 1e6;
        Duration::from_secs_f64(square_kilometres * SECONDS_PER_SQUARE_KILOMETRE)
    }

    pub fn open(self, model: &Path) -> Result<BuildingsRun, String> {
        let BuildingsPlan {
            work,
            smallest_square_metres,
        } = self;
        let mut graph = Graph::new();
        let node = graph.add_shared_source(Arc::clone(&work.source));
        let node = match work.is_the_rasters {
            true => node,
            false => add_work_area(&mut graph, node, &work.work_area()),
        };
        let mut colours = Vec::new();
        for band in ["b0", "b1", "b2"] {
            let picked = BandMath::new(band).map_err(|e| e.to_string())?;
            colours.push(graph.add_transform(node, Box::new(picked)));
        }
        let stacked = StackedBands::new(vec![ValueKind::Continuous; 3], Dtype::F32);
        let node = graph.add_fanin(&colours, Box::new(stacked));
        let to_tensor = ToTensor {
            scales: vec![1.0; 3],
            offsets: vec![0.0; 3],
        };
        let node = graph.add_transform(node, Box::new(to_tensor));
        let model = OnnxModel::open(OnnxModelConfig {
            path: model.to_path_buf(),
            provider: Provider::Cpu,
            mean: MEAN.to_vec(),
            standard_deviation: STANDARD_DEVIATION.to_vec(),
            halo: CELLS_DROPPED_AT_EDGES,
            overlap: 0,
            resolution: MODEL_CELL_METRES,
            head: ModelHead::Raster { output_name: None },
            // a second session took 400 MiB more
            most_sessions: NonZeroUsize::new(1),
        })
        .map_err(|e| e.to_string())?;
        let window_px = model.window_px();
        let rule = model.class_rule(None).map_err(|e| e.to_string())?;
        let node = model
            .add_to(&mut graph, &[node])
            .map_err(|e| e.to_string())?;
        let node = graph.add_transform(node, Box::new(ToClasses { rule }));
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        Ok(BuildingsRun {
            chain: SolvedChain { engine, node },
            crs: work.crs,
            grid: work.grid,
            window_px,
            smallest_square_metres,
            raster_cell_metres: work.raster_cell_size,
        })
    }
}

pub struct BuildingsRun {
    chain: SolvedChain,
    crs: Crs,
    grid: ExportGrid,
    window_px: usize,
    smallest_square_metres: f64,
    raster_cell_metres: f64,
}

impl BuildingsRun {
    fn part_tiles(&self) -> Vec<Tile> {
        let side = PART_WINDOWS * self.window_px;
        tiles(self.grid.cols, self.grid.rows, side)
    }

    pub fn parts(&self) -> usize {
        self.part_tiles().len()
    }

    pub fn finished_parts(directory: &Path) -> std::io::Result<usize> {
        let mut finished = 0;
        for entry in std::fs::read_dir(directory)? {
            let is_finished = entry?
                .path()
                .extension()
                .is_some_and(|it| it == PART_EXTENSION);
            finished += usize::from(is_finished);
        }
        Ok(finished)
    }

    // parts that are in the directory already are not computed again
    pub async fn write(self, parts: &Path, output: &Path) -> Result<RasterOpSummary, String> {
        let part_tiles = self.part_tiles();
        let part_file =
            |index: usize| -> PathBuf { parts.join(format!("{index}.{PART_EXTENSION}")) };
        for (index, part) in part_tiles.iter().enumerate() {
            let file = part_file(index);
            if !file.exists() {
                self.mask_of(part).await?.write(&file)?;
            }
        }
        let BuildingsRun {
            chain,
            crs,
            grid,
            window_px,
            smallest_square_metres,
            raster_cell_metres,
        } = self;
        // the model takes most of the memory, and the outlines need it
        drop(chain);

        let mut buildings = Buildings {
            smallest_square_metres,
            features: Vec::new(),
            square_metres: 0.0,
        };
        let mut at_block_edges = Vec::new();
        for (index, part) in part_tiles.iter().enumerate() {
            let mask = BuildingMask::read(&part_file(index), part.columns, part.rows)?;
            let part_grid = part.grid(&grid);
            for block in tiles(part.columns, part.rows, BLOCK_WINDOWS * window_px) {
                for outline in outlines_of(&mask, &block, &part_grid) {
                    match outline.reaches_the_edge {
                        true => at_block_edges.push(outline.polygon),
                        false => buildings.add(&outline.polygon),
                    }
                }
            }
        }
        let joined = union(&at_block_edges, &[] as &[Polygon]);
        joined
            .polygons()
            .iter()
            .for_each(|polygon| buildings.add(polygon));

        let mut notes = vec![
            "A draft to correct by hand: about half of the buildings are found, houses that stand close together are joined, and sheds and dark roofs are often missed.".to_string(),
        ];
        if raster_cell_metres > MODEL_CELL_METRES * 1.001 {
            notes.push(format!(
                "The cells of the photo are {} m. The model was made for {MODEL_CELL_METRES} m, so more buildings can be missing.",
                three_digits(raster_cell_metres)
            ));
        }
        notes.push("Model: FLAIR-INC by IGN, 9 August 2024, Etalab Open Licence 2.0.".to_string());
        let summary = RasterOpSummary::Buildings {
            count: buildings.features.len(),
            square_metres: buildings.square_metres,
            notes,
        };
        let features = in_lonlat(buildings.features, &crs)?;
        write_layer(output, "find_buildings", features)?;
        Ok(summary)
    }

    async fn mask_of(&self, part: &Tile) -> Result<BuildingMask, String> {
        let part_grid = part.grid(&self.grid);
        let mut mask = BuildingMask::empty(part.columns, part.rows);
        let windows = tiles(part.columns, part.rows, self.window_px);
        // one window is read while the model works on another
        const WINDOWS_AT_ONCE: usize = 2;
        let classes = futures::stream::iter(windows)
            .map(|window| async {
                let request = WindowReq {
                    bbox: window.grid(&part_grid).bbox(),
                    resolution: self.grid.pixel_size,
                    time: None,
                };
                let pulled = self.chain.engine.pull(self.chain.node, request).await?;
                let classes = pulled.into_raster()?;
                let classes = classes.bands.band(0).expect("one band").to_raster()?;
                geoplumb::Result::Ok((window, classes.into_owned()))
            })
            .buffer_unordered(WINDOWS_AT_ONCE);
        let mut classes = std::pin::pin!(classes);
        while let Some((window, classes)) = classes.try_next().await.map_err(|e| e.to_string())? {
            for (index, &class) in classes.data().iter().enumerate() {
                if class == BUILDING_CLASS && !classes.is_nodata(class) {
                    mask.mark(
                        window.first_column + index % window.columns,
                        window.first_row + index / window.columns,
                    );
                }
            }
        }
        Ok(mask)
    }
}

struct Outline {
    polygon: Polygon,
    reaches_the_edge: bool,
}

fn outlines_of(mask: &BuildingMask, block: &Tile, part_grid: &ExportGrid) -> Vec<Outline> {
    let cells = (0..block.columns * block.rows)
        .map(|index| {
            let column = block.first_column + index % block.columns;
            let row = block.first_row + index / block.columns;
            match mask.is_building(column, row) {
                true => 1.0,
                false => f64::NAN,
            }
        })
        .collect();
    let cells = Raster::from_vec(block.columns, block.rows, cells, 1.0, f64::NAN)
        .expect("the block has a value for every cell");
    let grid = block.grid(part_grid);
    let edges = [block.columns as f64, block.rows as f64];
    polygonize(&cells)
        .iter()
        .map(|region| {
            // terrano's ring vertices are whole cell corners, column then row
            let mut rings = region.rings.iter().map(|ring| {
                let corner = |&(column, row): &(f64, f64)| {
                    Coord::new(
                        grid.origin_x + column * grid.pixel_size,
                        grid.origin_y - row * grid.pixel_size,
                    )
                };
                Ring::new(ring.iter().map(corner).collect())
            });
            let exterior = rings.next().expect("terrano puts the exterior first");
            let reaches_the_edge = region.rings[0].iter().any(|&(column, row)| {
                column == 0.0 || row == 0.0 || column == edges[0] || row == edges[1]
            });
            Outline {
                polygon: Polygon::new(exterior, rings.collect()),
                reaches_the_edge,
            }
        })
        .collect()
}

fn simplified(polygon: &Polygon, tolerance: f64) -> FeatureGeometry {
    let simplified = |ring: &Ring| Ring::new(simplify(ring.coords(), tolerance));
    FeatureGeometry::Polygon(Polygon::new(
        simplified(polygon.exterior()),
        polygon.interiors().iter().map(simplified).collect(),
    ))
}

struct Buildings {
    smallest_square_metres: f64,
    features: Vec<VectorFeature>,
    square_metres: f64,
}

impl Buildings {
    fn add(&mut self, outline: &Polygon) {
        let is_large = |ring: &&Ring| {
            Polygon::new((*ring).clone(), Vec::new()).area() >= self.smallest_square_metres
        };
        let courtyards: Vec<Ring> = outline
            .interiors()
            .iter()
            .filter(is_large)
            .cloned()
            .collect();
        let filled = Polygon::new(outline.exterior().clone(), courtyards);
        let square_metres = filled.area();
        if square_metres < self.smallest_square_metres {
            return;
        }
        let outline = OUTLINE_TOLERANCES_METRES
            .iter()
            .map(|&tolerance| simplified(&filled, tolerance))
            // topoi's simplify can make the edges of a ring cross
            .find(|simplified| validate(simplified).is_empty())
            .unwrap_or(FeatureGeometry::Polygon(filled));
        self.square_metres += square_metres;
        self.features.push(VectorFeature {
            id: self.features.len() as u64 + 1,
            geometry: outline,
            properties: HashMap::from([("square_metres".to_string(), json!(square_metres))]),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_outline_that_reaches_into_its_own_dent_does_not_cross_itself() {
        let corners = [
            (0.0, 0.0),
            (12.0, 0.0),
            (12.0, 4.0),
            // a dent of 0.8 m, with the tip of the part above in it
            (6.6, 4.0),
            (6.6, 3.2),
            (5.6, 3.2),
            (5.6, 4.0),
            (2.0, 4.0),
            (2.0, 8.0),
            (6.0, 8.0),
            (6.0, 3.6),
            (6.2, 3.6),
            (6.2, 8.0),
            (12.0, 8.0),
            (12.0, 10.0),
            (0.0, 10.0),
        ];
        let outline = Polygon::from_coords(&corners.map(|(x, y)| Coord::new(x, y)));
        assert!(!validate(&simplified(&outline, OUTLINE_TOLERANCES_METRES[0])).is_empty());

        let mut buildings = Buildings {
            smallest_square_metres: 50.0,
            features: Vec::new(),
            square_metres: 0.0,
        };
        buildings.add(&outline);
        let [building] = buildings.features.as_slice() else {
            panic!("{:?}", buildings.features);
        };
        assert_eq!(validate(&building.geometry), []);
    }
}
