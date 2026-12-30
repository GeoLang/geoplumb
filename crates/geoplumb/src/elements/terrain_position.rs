use crate::bands::{RasterBands, narrowed_raster};
use crate::caps::{
    BandDtypes, BandKinds, Caps, CapsPattern, Constraint, Dtype, FieldMask, RasterPattern,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::raster_vector::one_band;
use crate::elements::terrain::GroundMetres;
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use terrano_core::{
    CellSpacing, SlopePosition, WindowReach, height_percentile, largest_deviation, slope_position,
};

// one tile of 256 by 256 cells reads a window of 2256 by 2256 at this reach
const LONGEST_REACH_CELLS: u32 = 1000;
// cells of a warped raster can be 30.000000000004 m wide
const CELL_SIZE_TOLERANCE: f64 = 1e-6;
const SLOPE_POSITION_DTYPE: Dtype = Dtype::U8 { nodata: Some(255) };

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum TerrainPosition {
    SlopePosition {
        distance_metres: f64,
        flatness_degrees: f64,
    },
    // two bands, the deviation and the distance it was found at
    LargestDeviation {
        smallest_distance_metres: f64,
        largest_distance_metres: f64,
    },
    HeightPercentile {
        distance_metres: f64,
    },
}

impl TerrainPosition {
    fn smallest_distance_metres(&self) -> f64 {
        match *self {
            TerrainPosition::SlopePosition {
                distance_metres, ..
            }
            | TerrainPosition::HeightPercentile { distance_metres } => distance_metres,
            TerrainPosition::LargestDeviation {
                smallest_distance_metres,
                ..
            } => smallest_distance_metres,
        }
    }

    fn largest_distance_metres(&self) -> f64 {
        match *self {
            TerrainPosition::SlopePosition {
                distance_metres, ..
            }
            | TerrainPosition::HeightPercentile { distance_metres } => distance_metres,
            TerrainPosition::LargestDeviation {
                largest_distance_metres,
                ..
            } => largest_distance_metres,
        }
    }

    fn setting_with_largest_distance(&self) -> &'static str {
        match self {
            TerrainPosition::SlopePosition { .. } => "slope_position distance_metres",
            TerrainPosition::HeightPercentile { .. } => "height_percentile distance_metres",
            TerrainPosition::LargestDeviation { .. } => "largest_deviation largest_distance_metres",
        }
    }
}

fn reach_of(distance_metres: f64, cell_metres: f64) -> usize {
    (distance_metres / cell_metres).round().max(1.0) as usize
}

fn window_of_rows(rows: usize, cell: CellSpacing) -> WindowReach {
    WindowReach {
        columns: reach_of(rows as f64 * cell.y, cell.x),
        rows,
    }
}

pub(crate) fn window_reaching(distance_metres: f64, cell: CellSpacing) -> WindowReach {
    window_of_rows(reach_of(distance_metres, cell.y), cell)
}

pub(crate) fn widened_by(bbox: &Bbox, window: WindowReach, resolution: f64) -> Bbox {
    let columns = window.columns as f64 * resolution;
    let rows = window.rows as f64 * resolution;
    Bbox::new(
        bbox.min_x - columns,
        bbox.min_y - rows,
        bbox.max_x + columns,
        bbox.max_y + rows,
    )
}

pub(crate) fn plan_with_window(
    out: &WindowReq,
    window: WindowReach,
    data_bounds: Option<Bbox>,
) -> WindowReq {
    let widened = widened_by(&out.bbox, window, out.resolution);
    let Some(data) = data_bounds else {
        return out.with_window(widened, out.resolution);
    };
    // sources give nodata cells past their edge, which take as much memory as the others
    let whole_cells = |distance: f64| (distance / out.resolution).ceil().max(0.0) * out.resolution;
    let bbox = Bbox::new(
        widened
            .min_x
            .max(out.bbox.min_x - whole_cells(out.bbox.min_x - data.min_x)),
        widened
            .min_y
            .max(out.bbox.min_y - whole_cells(out.bbox.min_y - data.min_y)),
        widened
            .max_x
            .min(out.bbox.max_x + whole_cells(data.max_x - out.bbox.max_x)),
        widened
            .max_y
            .min(out.bbox.max_y + whole_cells(data.max_y - out.bbox.max_y)),
    );
    out.with_window(bbox, out.resolution)
}

pub(crate) fn check_nearest_cell(
    element: &str,
    distance_metres: f64,
    cell: CellSpacing,
) -> Result<()> {
    let cell_metres = cell.x.max(cell.y);
    if distance_metres.is_finite() && distance_metres >= cell_metres * (1.0 - CELL_SIZE_TOLERANCE) {
        return Ok(());
    }
    Err(Error::InvalidGraph(format!(
        "a {element} distance of {distance_metres} m does not reach the next cell of its input, which is {cell_metres} m away"
    )))
}

pub(crate) fn check_farthest_cell(
    setting: &'static str,
    distance_metres: f64,
    cell: CellSpacing,
) -> Result<()> {
    let longest_search_metres = f64::from(LONGEST_REACH_CELLS) * cell.x.min(cell.y);
    if distance_metres > longest_search_metres * (1.0 + CELL_SIZE_TOLERANCE) {
        return Err(Error::SearchTooLong {
            setting,
            search_metres: distance_metres,
            cap: LONGEST_REACH_CELLS,
            longest_search_metres,
        });
    }
    Ok(())
}

fn windows_between(
    smallest_metres: f64,
    largest_metres: f64,
    cell: CellSpacing,
) -> Vec<WindowReach> {
    let last = reach_of(largest_metres, cell.y);
    // a window a tenth larger than the one before has nearly the same mean and spread
    let next = |rows: &usize| (*rows < last).then(|| (rows + (rows / 10).max(1)).min(last));
    std::iter::successors(Some(reach_of(smallest_metres, cell.y)), next)
        .map(|rows| window_of_rows(rows, cell))
        .collect()
}

pub struct TerrainPositionBands {
    position: TerrainPosition,
    ground_metres: Option<GroundMetres>,
    data_bounds: Option<Bbox>,
}

impl TerrainPositionBands {
    pub fn new(position: TerrainPosition) -> Result<TerrainPositionBands> {
        let (smallest, largest) = (
            position.smallest_distance_metres(),
            position.largest_distance_metres(),
        );
        if !(smallest > 0.0 && smallest <= largest && largest.is_finite()) {
            return Err(Error::InvalidGraph(format!(
                "terrain position distances of {smallest} to {largest} m are not above 0 and rising"
            )));
        }
        if let TerrainPosition::SlopePosition {
            flatness_degrees, ..
        } = position
        {
            SlopePosition::check_flatness(flatness_degrees)?;
        }
        Ok(TerrainPositionBands {
            position,
            ground_metres: None,
            data_bounds: None,
        })
    }

    fn cell_spacing(&self, resolution: f64) -> CellSpacing {
        self.ground_metres
            .expect("the engine configures every transform before it plans")
            .cell_spacing(resolution)
    }

    fn largest_window(&self, resolution: f64) -> WindowReach {
        let largest = self.position.largest_distance_metres();
        window_reaching(largest, self.cell_spacing(resolution))
    }
}

impl Transform for TerrainPositionBands {
    fn identity(&self) -> String {
        format!("TerrainPosition {:?}", self.position)
    }

    fn constraint(&self) -> Constraint {
        let input = one_band(ValueKind::Continuous);
        match self.position {
            TerrainPosition::SlopePosition { .. } => Constraint::pinned_value_kind_and_dtype(
                input,
                ValueKind::Categorical,
                SLOPE_POSITION_DTYPE,
            ),
            TerrainPosition::HeightPercentile { .. } => {
                Constraint::pinned_value_kind_and_dtype(input, ValueKind::Continuous, Dtype::F64)
            }
            TerrainPosition::LargestDeviation { .. } => Constraint::Derived {
                input,
                passthrough: FieldMask {
                    bands: false,
                    value_kinds: false,
                    dtypes: false,
                    masked: false,
                    ..FieldMask::ALL
                },
                output: CapsPattern::Raster(RasterPattern {
                    bands: SetField::one(2),
                    value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
                    dtypes: SetField::one(BandDtypes::from(Dtype::F64)),
                    ..RasterPattern::default()
                }),
            },
        }
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        let Caps::Raster(raster) = input else {
            return Err(Error::Kind("raster"));
        };
        self.ground_metres = Some(GroundMetres::of(&raster.crs, area.extent)?);
        self.data_bounds = area.data_bounds;
        check_nearest_cell(
            "terrain position",
            self.position.smallest_distance_metres(),
            self.cell_spacing(area.grid.base_resolution),
        )
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        check_farthest_cell(
            self.position.setting_with_largest_distance(),
            self.position.largest_distance_metres(),
            self.cell_spacing(out.resolution),
        )?;
        Ok(plan_with_window(
            out,
            self.largest_window(out.resolution),
            self.data_bounds,
        ))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(widened_by(
            dirty,
            self.largest_window(resolution),
            resolution,
        ))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let dem = input.band_within(0, self.data_bounds)?;
        let cell = self.cell_spacing(input.resolution);
        let cells = input.cells_overlapping(&out.bbox);
        let bands = match self.position {
            TerrainPosition::SlopePosition {
                distance_metres,
                flatness_degrees,
            } => {
                let window = window_reaching(distance_metres, cell);
                let positions = slope_position(&dem, cell, window, flatness_degrees, &cells)?;
                RasterBands::new(vec![narrowed_raster(SLOPE_POSITION_DTYPE, &positions)?])?
            }
            TerrainPosition::HeightPercentile { distance_metres } => {
                let window = window_reaching(distance_metres, cell);
                RasterBands::from_rasters(vec![height_percentile(&dem, window, &cells)])?
            }
            TerrainPosition::LargestDeviation {
                smallest_distance_metres,
                largest_distance_metres,
            } => {
                let windows =
                    windows_between(smallest_distance_metres, largest_distance_metres, cell);
                let mut found = largest_deviation(&dem, &windows, &cells)?;
                for reached in found.reached_rows.data_mut() {
                    *reached *= cell.y;
                }
                RasterBands::from_rasters(vec![found.deviation, found.reached_rows])?
            }
        };
        let full = RasterChunk {
            bands,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        };
        Ok(Chunk::Raster(full.crop_to(&out.bbox)))
    }
}
