use std::f64::consts::{PI, SQRT_2, TAU};
use std::sync::Arc;

use geoplumb::caps::Dtype;
use geoplumb::element::CellsHeldByRead;
use geoplumb::elements::stac::days_from_civil;
use geoplumb::elements::{
    DepressionRouting, FlowPartition, MOST_OUTLINE_POINTS, MOST_PATCH_POINTS, MOST_PATCHES,
    MOST_STREAM_BASIN_CORNERS, MOST_STREAM_POINTS, contour_margin_cells,
};
use geoplumb::export::{COG_TILE_PX, ExportGrid, overview_levels};
use geoplumb::{Crs, Source};
use terrano_core::most_cell_steps;
use terrano_core::{MOST_SUNS_OF_A_PERIOD, SMOOTH_TERRAIN_REACH_CELLS};

use super::METRES_PER_DEGREE;
use super::contour_plan::ContourPlan;
use super::examples_cost::{bytes_of_examples_op, kernel_of_examples_op, nanoseconds_of_training};
use super::features::MOST_CONTOUR_POINTS;
use super::from_examples::MOST_OBJECT_POINTS;
use super::graph_ops::{WindowShape, WindowStatistic, kernel_of_graph_op};
use super::groundwater::LastingFlowSettings;
use super::published::PublishedOp;
use super::shapes::ValuedShapes;

pub(super) const MEBIBYTE: f64 = 1048576.0;
const CHUNK_PX: f64 = 256.0;

#[derive(Clone, Copy)]
pub(super) enum Regridding {
    None,
    SameCrs,
    OtherCrs,
}

impl Regridding {
    pub(super) fn onto(crs: &Crs, raster_crs: &Crs) -> Regridding {
        match crs == raster_crs {
            true => Regridding::SameCrs,
            false => Regridding::OtherCrs,
        }
    }

    fn nanoseconds(self) -> f64 {
        match self {
            Regridding::None => 0.0,
            Regridding::SameCrs => 200.0,
            Regridding::OtherCrs => 1300.0,
        }
    }
}

// what one level of the result takes
pub(super) struct Kernel {
    // of one processor
    nanoseconds: f64,
    most_processors: f64,
    region_bytes: f64,
    encode_nanoseconds: f64,
}

pub(super) struct LevelCells {
    pub(super) cells: f64,
    longest_side: f64,
    cell_size: f64,
    pub(super) chunk_px: f64,
    pub(super) raster_bands: f64,
    result_bands: f64,
    latitude: Option<f64>,
    crossings: Option<usize>,
    contour_plan: Option<ContourPlan>,
}

impl LevelCells {
    // a chunk is computed with the cells around it and then cropped
    fn cells_with_margin(&self, margin: f64) -> f64 {
        self.cells * ((self.chunk_px + 2.0 * margin) / self.chunk_px).powi(2)
    }

    pub(super) fn by_chunks(&self, nanoseconds: f64, encode_per_value: f64) -> Kernel {
        Kernel {
            nanoseconds,
            most_processors: f64::INFINITY,
            region_bytes: 0.0,
            encode_nanoseconds: self.cells * self.result_bands * encode_per_value,
        }
    }

    pub(super) fn per_value(&self, nanoseconds: f64, encode_per_value: f64) -> Kernel {
        self.by_chunks(
            self.cells * self.result_bands * nanoseconds,
            encode_per_value,
        )
    }

    fn by_windows(&self, radius: u32, shape: WindowShape, of_square: f64) -> Kernel {
        // 5000 x 5000 cells took up to three times as long with a round window
        let of_window = match shape {
            WindowShape::Square => of_square,
            WindowShape::Circle => 30.0 + 3.0 * of_square,
        };
        let computed = self.cells_with_margin(f64::from(radius));
        self.by_chunks(
            (self.cells * 40.0 + computed * of_window) * self.result_bands,
            210.0,
        )
    }

    fn as_a_region(&self, region: RegionKernel) -> Kernel {
        Kernel {
            nanoseconds: self.cells * region.nanoseconds,
            most_processors: 1.0,
            region_bytes: self.cells * region.bytes,
            encode_nanoseconds: self.cells * self.result_bands * region.encode,
        }
    }

    fn on_all_processors(&self, region: RegionKernel) -> Kernel {
        Kernel {
            most_processors: f64::INFINITY,
            ..self.as_a_region(region)
        }
    }
}

// all per cell
struct RegionKernel {
    nanoseconds: f64,
    bytes: f64,
    encode: f64,
}

fn drainage(depressions: DepressionRouting, further_nanoseconds: f64) -> RegionKernel {
    // breach took 180 on hills and 1830 on level ground with the noise of a scan, fill 140 to 220
    let nanoseconds = match depressions {
        DepressionRouting::Fill => 300.0,
        DepressionRouting::Breach => 2400.0,
    };
    RegionKernel {
        nanoseconds: nanoseconds + further_nanoseconds,
        bytes: 76.0,
        encode: 200.0,
    }
}

fn least_cost(nanoseconds: f64) -> RegionKernel {
    RegionKernel {
        nanoseconds,
        bytes: 46.0,
        encode: 260.0,
    }
}

const SUMMED_AREA_NANOSECONDS_PER_CELL: f64 = 40.0;
const RANKING_NANOSECONDS_PER_CELL: f64 = 150.0;

fn nanoseconds_of_lasting_flow(flow: &LastingFlowSettings) -> f64 {
    // a cell of the alps took 5 to 14 microseconds, one of a valley with 40 m of sand 113, one of a plain with 50 m of gravel 274 and one of ground whose conductivity varies ten thousandfold 318
    const LEAST: f64 = 15_000.0;
    const PER_SQUARE_METRE_A_DAY: f64 = 160.0;
    const MOST: f64 = 350_000.0;
    flow.transmissivity().map_or(MOST, |transmissivity| {
        (LEAST + PER_SQUARE_METRE_A_DAY * transmissivity).min(MOST)
    })
}

// a million cells took 14 seconds with a lasting level of 5 seconds
const NANOSECONDS_OF_PUMPING: f64 = 30_000.0;
const NANOSECONDS_PER_CELL_STEP: f64 = 40.0;

fn groundwater(bytes: f64) -> RegionKernel {
    RegionKernel {
        nanoseconds: 0.0,
        bytes,
        encode: 260.0,
    }
}

pub(crate) const TREND_NANOSECONDS_PER_CELL: f64 = 400.0;
pub(crate) const TREND_NANOSECONDS_PER_PAIR: f64 = 12.0;

fn nanoseconds_per_step_of_the_sun(level: &LevelCells) -> f64 {
    // the sunbeam of a step crosses more terrain when the sun is low: 170 to 220 on 1000 to 3000 cells a side at 47 degrees north, 260 and 340 on 1000 and 2000 at 72
    220.0 + 0.11 * level.longest_side
}

// terrano follows the sun in steps of 5 minutes
const STEPS_OF_24_HOURS: f64 = 288.0;

// measured on 5 cores of an ARM server with terrain, noise and photos of 1000 to 16000 cells a side, which took a tenth to nine tenths of these
fn kernel_of_op(op: &PublishedOp, level: &LevelCells) -> Kernel {
    match op {
        PublishedOp::Slope { .. } => level.per_value(120.0, 260.0),
        PublishedOp::Aspect => level.per_value(120.0, 220.0),
        PublishedOp::Hillshade { .. } => level.per_value(35.0, 50.0),
        PublishedOp::Tri { .. } => level.per_value(35.0, 150.0),
        PublishedOp::Tpi => level.per_value(35.0, 120.0),
        PublishedOp::Roughness => level.per_value(35.0, 130.0),
        PublishedOp::ProfileCurvature { distance_metres }
        | PublishedOp::TangentialCurvature { distance_metres } => match distance_metres {
            Some(distance) => {
                let computed = level.cells_with_margin(distance / level.cell_size);
                level.by_chunks(level.cells * 250.0 + computed * 100.0, 300.0)
            }
            None => level.per_value(120.0, 300.0),
        },
        PublishedOp::ValleyFlatness => level.as_a_region(RegionKernel {
            nanoseconds: 1800.0,
            bytes: 80.0,
            encode: 260.0,
        }),
        PublishedOp::Focal { op, radius, shape } => {
            let side = 2.0 * f64::from(*radius) + 1.0;
            let of_window = match op {
                WindowStatistic::Median => 60.0 + 5.0 * side,
                WindowStatistic::StandardDeviation => 30.0 + 6.0 * side,
                _ => 10.0 + side,
            };
            level.by_windows(*radius, *shape, of_window)
        }
        PublishedOp::MostCommonClass { radius, shape } => {
            let side = 2.0 * f64::from(*radius) + 1.0;
            level.by_windows(*radius, *shape, 60.0 + 8.0 * side)
        }
        PublishedOp::ClassDiversity { radius, shape, .. } => {
            let side = 2.0 * f64::from(*radius) + 1.0;
            level.by_windows(*radius, *shape, 700.0 + 10.0 * side)
        }
        PublishedOp::ForestFragmentation { radius, .. } => {
            let computed = level.cells_with_margin(f64::from(*radius));
            level.by_chunks(computed * 120.0, 90.0)
        }
        PublishedOp::Convolve { .. } => level.per_value(60.0, 260.0),
        PublishedOp::Bandmath { expr } => level.per_value(30.0 + 3.0 * expr.len() as f64, 170.0),
        PublishedOp::WaterMap(settings) | PublishedOp::WaterAreas(settings) => {
            match settings.removes_specks() {
                true => level.as_a_region(RegionKernel {
                    nanoseconds: 200.0,
                    bytes: 96.0,
                    encode: 60.0,
                }),
                false => level.per_value(100.0, 60.0),
            }
        }
        PublishedOp::TasseledCap { .. } => level.per_value(60.0, 260.0),
        // most of it is the latitude of the cell
        PublishedOp::PlantWaterUse { .. } | PublishedOp::PlantWaterFromTemperatures { .. } => {
            level.per_value(1000.0, 260.0)
        }
        PublishedOp::AutomaticThreshold => level.per_value(60.0, 60.0),
        PublishedOp::Trend { .. } => {
            let pairs = level.raster_bands.powi(2) / 2.0;
            level.by_chunks(
                level.cells * (TREND_NANOSECONDS_PER_CELL + pairs * TREND_NANOSECONDS_PER_PAIR),
                260.0,
            )
        }
        PublishedOp::Reclassify { classes } => {
            level.per_value(15.0 + 0.5 * classes.len() as f64, 25.0)
        }
        PublishedOp::CurveNumberRunoff { .. } => level.per_value(100.0, 260.0),
        PublishedOp::ManningRoughness { .. } => level.per_value(100.0, 260.0),
        PublishedOp::ApplyConstant { .. }
        | PublishedOp::ApplyFunction { .. }
        | PublishedOp::Cast { .. } => level.per_value(60.0, 260.0),
        PublishedOp::Mask { valid_values, .. } => {
            level.per_value(30.0 + 2.0 * valid_values.len() as f64, 200.0)
        }
        PublishedOp::Geomorphon { search_metres, .. } => {
            let search = search_metres / level.cell_size;
            level.by_chunks(
                level.cells_with_margin(search) * (120.0 + 9.0 * search),
                60.0,
            )
        }
        PublishedOp::SlopePosition {
            distance_metres, ..
        } => {
            let reach = distance_metres / level.cell_size;
            level.by_chunks(
                level.cells * 150.0
                    + level.cells_with_margin(reach) * SUMMED_AREA_NANOSECONDS_PER_CELL,
                60.0,
            )
        }
        PublishedOp::LargestDeviation {
            smallest_distance_metres,
            largest_distance_metres,
        } => {
            let smallest = (smallest_distance_metres / level.cell_size).max(1.0);
            let largest = (largest_distance_metres / level.cell_size).max(smallest);
            // each window is a tenth or one cell larger than the one before
            let windows = 1.0
                + (largest.min(10.0) - smallest.min(10.0))
                + (largest.max(10.0) / smallest.max(10.0)).ln() / 1.09f64.ln();
            level.by_chunks(
                level.cells * (100.0 + 45.0 * windows)
                    + level.cells_with_margin(largest) * SUMMED_AREA_NANOSECONDS_PER_CELL,
                260.0,
            )
        }
        PublishedOp::HeightPercentile { distance_metres } => {
            let reach = distance_metres / level.cell_size;
            // 3000 x 3000 cells took 1600 at a reach of 100 cells, 12200 at 500 and 36900 at 990
            level.by_chunks(
                level.cells * (100.0 + (25.0 + 0.04 * reach) * reach)
                    + level.cells_with_margin(reach) * RANKING_NANOSECONDS_PER_CELL,
                260.0,
            )
        }
        PublishedOp::Despeckle { radius, .. } | PublishedOp::DespeckleFrost { radius, .. } => {
            let radius = f64::from(*radius);
            let window = (2.0 * radius + 1.0).powi(2);
            let of_window_cell = match op {
                PublishedOp::DespeckleFrost { .. } => 8.0,
                _ => 4.2,
            };
            let computed = level.cells_with_margin(radius) * level.result_bands;
            level.by_chunks(computed * (160.0 + of_window_cell * window), 260.0)
        }
        PublishedOp::SmoothTerrain { .. } => {
            let computed = level.cells_with_margin(SMOOTH_TERRAIN_REACH_CELLS as f64);
            level.by_chunks(computed * 1500.0, 260.0)
        }
        PublishedOp::MeanShift { radius, .. } => {
            // a cell takes 1 to 100 steps, and all of them came to 1 to 9 on photos, hills and noise
            const NANOSECONDS_PER_WINDOW_CELL: f64 = 12.0;
            let window = (2.0 * f64::from(*radius) + 3.0).powi(2);
            level.by_chunks(
                level.cells
                    * (600.0 + window * NANOSECONDS_PER_WINDOW_CELL * (1.5 + level.raster_bands)),
                260.0,
            )
        }
        PublishedOp::Texture { bins, radius, .. } => {
            let window_side = 2.0 * f64::from(*radius) + 1.0;
            level.by_chunks(
                level.cells * (250.0 + 25.0 * window_side + 12.0 * f64::from(*bins)),
                160.0,
            )
        }
        PublishedOp::FillNodata {
            maximum_distance,
            smoothing_iterations,
        } => {
            let smoothing = f64::from(*smoothing_iterations);
            let computed = level.cells_with_margin(maximum_distance + 1.0 + smoothing);
            // the search ends at the nearest values, so its length is that of the gaps
            level.by_chunks(
                computed * (120.0 + 1.5 * maximum_distance + 15.0 * smoothing),
                260.0,
            )
        }
        PublishedOp::Pca { components } => level.by_chunks(
            level.cells * f64::from(*components) * (40.0 + 5.0 * level.raster_bands),
            260.0,
        ),
        PublishedOp::Kmeans { clusters } => level.by_chunks(
            level.cells * (60.0 + 3.0 * f64::from(*clusters) * level.raster_bands),
            90.0,
        ),
        PublishedOp::Contours { .. } => level.per_value(200.0, 0.0),
        PublishedOp::Polygonize => level.per_value(200.0, 0.0),
        PublishedOp::Patches { .. } => level.as_a_region(RegionKernel {
            nanoseconds: 550.0,
            bytes: BYTES_TO_NUMBER_PATCHES,
            encode: 0.0,
        }),
        PublishedOp::Viewshed { radius, .. } => {
            // each cell costs its distance to the observer, and least where near ground hides it
            let longest_ray = (radius / level.cell_size).min(level.longest_side * SQRT_2);
            level.as_a_region(RegionKernel {
                nanoseconds: 60.0 + 2.4 * longest_ray,
                bytes: 46.0,
                encode: 60.0,
            })
        }
        PublishedOp::SolarEnergy { month, day, .. } => {
            let nanoseconds_per_step = nanoseconds_per_step_of_the_sun(level);
            let latitude = level.latitude.expect("open sets it for this op");
            let daylight = share_of_daylight(latitude, day_of_year(*month, *day));
            level.on_all_processors(RegionKernel {
                nanoseconds: 2000.0 + daylight * STEPS_OF_24_HOURS * nanoseconds_per_step,
                bytes: 58.0,
                encode: 260.0,
            })
        }
        PublishedOp::SolarEnergyOfPeriod {
            first_year,
            first_month,
            first_day,
            last_year,
            last_month,
            last_day,
            ..
        } => {
            let latitude = level.latitude.expect("open sets it for this op");
            let day_number = |year: u16, month: u8, day: u8| {
                days_from_civil(i64::from(year), i64::from(month), i64::from(day))
            };
            let days = day_number(*last_year, *last_month, *last_day)
                - day_number(*first_year, *first_month, *first_day)
                + 1;
            let suns = days.min(MOST_SUNS_OF_A_PERIOD as i64);
            let days_per_sun = days as f64 / suns as f64;
            let first_sun = day_of_year(*first_month, *first_day) + (days_per_sun - 1.0) / 2.0;
            let daylight: f64 = (0..suns)
                .map(|sun| share_of_daylight(latitude, first_sun + sun as f64 * days_per_sun))
                .sum();
            let steps = daylight * STEPS_OF_24_HOURS;
            level.on_all_processors(RegionKernel {
                nanoseconds: 2000.0 + steps * nanoseconds_per_step_of_the_sun(level),
                bytes: 58.0,
                encode: 260.0,
            })
        }
        PublishedOp::HorizonReport { .. } => {
            // terrano's horizon halves the height 32 times in each of 360 directions
            const SUNBEAMS: f64 = 366.0 * STEPS_OF_24_HOURS + 360.0 * 32.0;
            let nanoseconds_per_sunbeam = 300.0 + 3.0 * level.longest_side;
            let of_cells = level.as_a_region(RegionKernel {
                nanoseconds: 30.0,
                // 4 million cells took 149 MiB
                bytes: 36.0,
                encode: 0.0,
            });
            Kernel {
                nanoseconds: of_cells.nanoseconds + SUNBEAMS * nanoseconds_per_sunbeam,
                ..of_cells
            }
        }
        PublishedOp::FlowDirection { depressions } => {
            level.as_a_region(drainage(*depressions, 0.0))
        }
        PublishedOp::FlowAccumulation {
            depressions,
            partition,
        } => {
            let of_partition = match partition {
                FlowPartition::Single => 60.0,
                FlowPartition::Multiple => 300.0,
            };
            level.as_a_region(drainage(*depressions, of_partition))
        }
        PublishedOp::RemoveDepressions { method } => level.as_a_region(drainage(*method, 0.0)),
        PublishedOp::BlockedCrossings {
            streams,
            road_width_metres,
            ..
        } => {
            const NANOSECONDS_PER_CELL_OF_LENGTH: f64 = 400.0;
            // the lowest way is searched in a square around each crossing
            const NANOSECONDS_PER_CELL_SEARCHED: f64 = 60.0;
            let degrees: f64 = streams
                .degrees_and_values()
                .map(|(degrees, _)| degrees)
                .sum();
            let cells = degrees * METRES_PER_DEGREE / level.cell_size;
            let side = road_width_metres / level.cell_size + 7.0;
            let crossings = level.crossings.expect("open sets it for this op") as f64;
            let of_the_heights = level.as_a_region(HEIGHTS_AS_A_WHOLE);
            Kernel {
                nanoseconds: of_the_heights.nanoseconds
                    + cells * NANOSECONDS_PER_CELL_OF_LENGTH
                    + crossings * side.powi(2) * NANOSECONDS_PER_CELL_SEARCHED,
                ..of_the_heights
            }
        }
        PublishedOp::CarveLines {
            lines,
            least_width_metres,
            ..
        } => {
            const NANOSECONDS_PER_CELL_OF_WINDOW: f64 = 25.0;
            kernel_of_lines(
                level,
                lines,
                *least_width_metres,
                NANOSECONDS_PER_CELL_OF_WINDOW,
            )
        }
        PublishedOp::RaiseWalls {
            lines,
            least_width_metres,
            ..
        } => {
            const NANOSECONDS_PER_CELL_OF_WINDOW: f64 = 2.0;
            kernel_of_lines(
                level,
                lines,
                *least_width_metres,
                NANOSECONDS_PER_CELL_OF_WINDOW,
            )
        }
        PublishedOp::Watershed { depressions } => level.as_a_region(drainage(*depressions, 60.0)),
        PublishedOp::StreamOrder { depressions, .. } => {
            level.as_a_region(drainage(*depressions, 80.0))
        }
        PublishedOp::StreamLines { .. }
        | PublishedOp::StreamBasins { .. }
        | PublishedOp::RaindropPath { .. }
        | PublishedOp::BasinReport { .. } => {
            level.as_a_region(drainage(DepressionRouting::Breach, 300.0))
        }
        PublishedOp::BestAreas { .. } => level.as_a_region(RegionKernel {
            nanoseconds: 400.0,
            bytes: 90.0,
            encode: 0.0,
        }),
        PublishedOp::WaterHollows { .. } => {
            // noise with a gap in every 20th cell is flooded twice and took 1410
            level.as_a_region(drainage(DepressionRouting::Fill, 1100.0))
        }
        PublishedOp::HollowDepth { .. } => {
            level.as_a_region(drainage(DepressionRouting::Fill, 250.0))
        }
        PublishedOp::HeightAboveDrainage { .. } => {
            level.as_a_region(drainage(DepressionRouting::Breach, 130.0))
        }
        PublishedOp::LsFactor { .. } => {
            level.as_a_region(drainage(DepressionRouting::Breach, 280.0))
        }
        PublishedOp::WetnessIndex => level.as_a_region(drainage(DepressionRouting::Breach, 330.0)),
        PublishedOp::LandslideRain { .. } => level.as_a_region(RegionKernel {
            // the second band, in the kernel and in the cache
            bytes: 100.0,
            ..drainage(DepressionRouting::Breach, 330.0)
        }),
        PublishedOp::FloodDepth { .. } => level.as_a_region(RegionKernel {
            nanoseconds: 60.0,
            bytes: 56.0,
            encode: 260.0,
        }),
        PublishedOp::Runoff {
            rainfall_mm_per_hour,
            infiltration_mm_per_hour,
            duration_minutes,
            roughness,
        } => {
            const NANOSECONDS_PER_STEP: f64 = 40.0;
            let storm = SteadyStorm {
                metres_per_second: (rainfall_mm_per_hour - infiltration_mm_per_hour).max(0.0)
                    / 1000.0
                    / 3600.0,
                seconds: duration_minutes * 60.0,
                manning_roughness: *roughness,
            };
            level.on_all_processors(RegionKernel {
                nanoseconds: storm.most_steps(level) * NANOSECONDS_PER_STEP,
                bytes: 190.0,
                encode: 260.0,
            })
        }
        PublishedOp::HeightsFromContours { .. } => {
            let plan = level.contour_plan.expect("open sets it for this op");
            let margins = 2.0 * contour_margin_cells(plan.margin, level.cell_size) as f64;
            let shorter_side = level.cells / level.longest_side;
            let solved = (level.longest_side + margins) * (shorter_side + margins) / level.cells;
            // a million cells took 2 to 4 seconds with 5 cells to the nearest line, 3 to 12 with 50, 18 to 26 with 167 and 25 to 33 with 500 and more
            let way_to_a_line = plan.longest_way_to_a_line / level.cell_size;
            let nanoseconds = (4000.0 + 1600.0 * way_to_a_line.sqrt()).min(30_000.0);
            level.as_a_region(RegionKernel {
                nanoseconds: solved * nanoseconds,
                bytes: solved * 130.0,
                encode: 260.0,
            })
        }
        // training_seconds has their time, since the overviews are averaged from the finest level
        PublishedOp::GroundwaterLevel(_) => level.as_a_region(groundwater(700.0)),
        PublishedOp::GroundwaterPollution(_) => level.as_a_region(groundwater(800.0)),
        PublishedOp::CumulativeCost { .. } => level.as_a_region(least_cost(380.0)),
        PublishedOp::LeastCostPath { .. } => level.as_a_region(least_cost(380.0)),
        PublishedOp::WalkingTime { .. } => level.as_a_region(least_cost(480.0)),
        PublishedOp::WalkingPath { .. } => level.as_a_region(least_cost(480.0)),
        PublishedOp::FireSpreadRate { .. } => level.per_value(250.0, 260.0),
        PublishedOp::FireArrivalTime { .. } | PublishedOp::FirePath { .. } => {
            level.as_a_region(RegionKernel {
                nanoseconds: 3500.0,
                bytes: 170.0,
                encode: 260.0,
            })
        }
        PublishedOp::Sieve { .. } => level.as_a_region(RegionKernel {
            nanoseconds: 120.0,
            bytes: 96.0,
            encode: 60.0,
        }),
        PublishedOp::Proximity { .. } => level.as_a_region(RegionKernel {
            nanoseconds: 90.0,
            bytes: 40.0,
            encode: 200.0,
        }),
        // up to 64 cells are read for one, the resampling itself is in the pull
        PublishedOp::Reproject { .. } => level.per_value(600.0, 260.0),
        PublishedOp::LandCover { .. }
        | PublishedOp::ClassAccuracy { .. }
        | PublishedOp::HeightAccuracy { .. }
        | PublishedOp::Objects { .. } => kernel_of_examples_op(op, level),
        PublishedOp::Combine { .. }
        | PublishedOp::HeightChange { .. }
        | PublishedOp::ClipToOutline { .. }
        | PublishedOp::StackBands { .. }
        | PublishedOp::Suitability(_)
        | PublishedOp::Mosaic { .. }
        | PublishedOp::Rasterize { .. }
        | PublishedOp::ClassStatistics { .. }
        | PublishedOp::Pansharpen { .. }
        | PublishedOp::TopographicCorrection { .. } => kernel_of_graph_op(op, level),
    }
}

// ops along lines, whose own time and memory come on top
const HEIGHTS_AS_A_WHOLE: RegionKernel = RegionKernel {
    nanoseconds: 60.0,
    bytes: 56.0,
    encode: 260.0,
};

fn kernel_of_lines(
    level: &LevelCells,
    lines: &ValuedShapes,
    least_width: f64,
    nanoseconds_per_cell_of_window: f64,
) -> Kernel {
    const NANOSECONDS_PER_CELL_OF_LENGTH: f64 = 400.0;
    // the line with the most cells is in a hash map while it is cut
    const BYTES_PER_CARVED_CELL: f64 = 60.0;
    let (mut nanoseconds, mut most_carved_cells) = (0.0, 0.0f64);
    for (degrees, width) in lines.degrees_and_values() {
        let length = degrees * METRES_PER_DEGREE / level.cell_size;
        let width = (width.max(least_width) / level.cell_size).max(1.0);
        nanoseconds += length
            * (NANOSECONDS_PER_CELL_OF_LENGTH + width.powi(2) * nanoseconds_per_cell_of_window);
        most_carved_cells = most_carved_cells.max(length * width);
    }
    let of_the_heights = level.as_a_region(HEIGHTS_AS_A_WHOLE);
    Kernel {
        nanoseconds: of_the_heights.nanoseconds + nanoseconds,
        region_bytes: of_the_heights.region_bytes
            + most_carved_cells.min(level.cells) * BYTES_PER_CARVED_CELL,
        ..of_the_heights
    }
}

fn day_of_year(month: u8, day: u8) -> f64 {
    f64::from(month - 1) * 30.4 + f64::from(day)
}

fn share_of_daylight(latitude: f64, day_of_year: f64) -> f64 {
    // cooper's formula for the declination of the sun
    let declination = 23.45f64.to_radians() * (TAU * (284.0 + day_of_year) / 365.0).sin();
    let cos_sunset = -latitude.to_radians().tan() * declination.tan();
    cos_sunset.clamp(-1.0, 1.0).acos() / PI
}

struct SteadyStorm {
    metres_per_second: f64,
    seconds: f64,
    manning_roughness: f64,
}

impl SteadyStorm {
    fn most_steps(&self, level: &LevelCells) -> f64 {
        // terrano's runoff takes steps of 0.35 cells over the fastest wave
        const COURANT_NUMBER: f64 = 0.35;
        // the wave on a pond 5 m deep
        const POND_METRES_PER_SECOND: f64 = 7.0;
        // all rain of the area runs through one cell of a channel that falls 45 degrees
        let flow = self.metres_per_second * level.cells * level.cell_size;
        // the kinematic wave of manning's formula
        let channel_wave = 5.0 / 3.0 * flow.powf(0.4) / self.manning_roughness.powf(0.6);
        let fastest_wave = channel_wave.max(POND_METRES_PER_SECOND);
        self.seconds * fastest_wave / (COURANT_NUMBER * level.cell_size)
    }
}

// the memory of one chunk of a kernel that reads far around it
struct FarWindow {
    margin_cells: f64,
    bytes_per_chunk_cell: f64,
    bytes_per_margin_cell: f64,
}

fn far_window_of_op(op: &PublishedOp, cell_size: f64, raster_bands: f64) -> Option<FarWindow> {
    match op {
        PublishedOp::Geomorphon { search_metres, .. } => Some(FarWindow {
            margin_cells: search_metres / cell_size,
            bytes_per_chunk_cell: 30.0,
            bytes_per_margin_cell: 30.0,
        }),
        PublishedOp::SmoothTerrain { .. } => Some(FarWindow {
            margin_cells: SMOOTH_TERRAIN_REACH_CELLS as f64,
            bytes_per_chunk_cell: 116.0,
            bytes_per_margin_cell: 116.0,
        }),
        PublishedOp::SlopePosition {
            distance_metres, ..
        }
        | PublishedOp::HeightPercentile { distance_metres }
        | PublishedOp::LargestDeviation {
            largest_distance_metres: distance_metres,
            ..
        } => Some(FarWindow {
            margin_cells: distance_metres / cell_size,
            bytes_per_chunk_cell: 80.0,
            bytes_per_margin_cell: 80.0,
        }),
        PublishedOp::ProfileCurvature {
            distance_metres: Some(distance),
        }
        | PublishedOp::TangentialCurvature {
            distance_metres: Some(distance),
        } => Some(FarWindow {
            margin_cells: distance / cell_size,
            bytes_per_chunk_cell: 150.0,
            bytes_per_margin_cell: 150.0,
        }),
        // 6000 x 6000 cells took 26 MiB more at radius 5 than bytes_without_large_reads, and 88 at 50
        PublishedOp::ClassDiversity { radius, .. } => Some(FarWindow {
            margin_cells: f64::from(*radius),
            bytes_per_chunk_cell: 130.0,
            bytes_per_margin_cell: 270.0,
        }),
        PublishedOp::MeanShift { radius, .. } => Some(FarWindow {
            // up to 100 steps of the radius
            margin_cells: 100.0 * f64::from(*radius) + 1.0,
            bytes_per_chunk_cell: 16.0 + 11.0 * raster_bands,
            bytes_per_margin_cell: 16.0 + 11.0 * raster_bands,
        }),
        PublishedOp::FillNodata {
            maximum_distance,
            smoothing_iterations,
        } => Some(FarWindow {
            margin_cells: maximum_distance + 1.0 + f64::from(*smoothing_iterations),
            bytes_per_chunk_cell: 40.0,
            bytes_per_margin_cell: 150.0,
        }),
        _ => None,
    }
}

const BYTES_TO_NUMBER_PATCHES: f64 = 40.0;

// features are merged as a whole, and contours and outlines have a limit on their points
struct FeatureCost {
    bytes: f64,
    seconds: f64,
}

fn cost_of_features(op: &PublishedOp, grid: &ExportGrid) -> Option<FeatureCost> {
    let cells = grid.cols as f64 * grid.rows as f64;
    let of_points = |bytes: f64, nanoseconds: f64, points: f64| {
        Some(FeatureCost {
            bytes: points * bytes,
            seconds: points * nanoseconds * 1e-9,
        })
    };
    // springs have catchments that do not overlap, and a network has less than two pieces for each spring
    let most_stream_pieces = |threshold: f64| 2.0 * cells * grid.pixel_size.powi(2) / threshold;
    match op {
        PublishedOp::Contours { .. } => Some(FeatureCost {
            // half a million points on noise took 291 MiB on 1000 columns, 351 on 5000 and 373 on 12000
            bytes: MOST_CONTOUR_POINTS * 370.0 + grid.cols as f64 * 11.0 * 1024.0,
            seconds: MOST_CONTOUR_POINTS * 2500.0 * 1e-9,
        }),
        // no more corners than cells
        PublishedOp::Polygonize | PublishedOp::BestAreas { .. } | PublishedOp::WaterAreas(_) => {
            of_points(700.0, 4500.0, MOST_OUTLINE_POINTS.min(cells))
        }
        PublishedOp::StreamLines { threshold } => {
            // a junction is a point of each piece that has an end there
            let points = (2.0 * cells).min(MOST_STREAM_POINTS as f64);
            let pieces = most_stream_pieces(*threshold).min(points / 2.0);
            // 486000 points of 270 pieces took 50 MiB, and those of 89000 pieces 560
            Some(FeatureCost {
                bytes: points * 150.0 + pieces * 8000.0,
                seconds: (points * 2500.0 + pieces * 10000.0) * 1e-9,
            })
        }
        PublishedOp::StreamBasins { threshold } => {
            let corners = (4.0 * cells).min(MOST_STREAM_BASIN_CORNERS as f64);
            let pieces = most_stream_pieces(*threshold).min(corners / 4.0);
            // the outlines of 34000 basins took 180 MiB
            Some(FeatureCost {
                bytes: corners * 200.0 + pieces * 3500.0,
                seconds: (corners * 4500.0 + pieces * 10000.0) * 1e-9,
            })
        }
        // hollows of one cell have two features for 4 points and took 1550 bytes a point
        PublishedOp::WaterHollows { .. } => {
            of_points(1700.0, 4500.0, MOST_OUTLINE_POINTS.min(cells))
        }
        PublishedOp::Patches { .. } => {
            const BYTES_OF_A_PATCH: f64 = 65.0;
            const BYTES_OF_A_POINT: f64 = 1100.0;
            const BYTES_FREE_BEFORE_OUTLINES: f64 = BYTES_TO_NUMBER_PATCHES - 4.0;
            // a corner where four sides meet counts as two points
            let points = (2.0 * cells).min(MOST_PATCH_POINTS);
            let outlines = points * BYTES_OF_A_POINT - cells * BYTES_FREE_BEFORE_OUTLINES;
            Some(FeatureCost {
                bytes: cells.min(MOST_PATCHES as f64) * BYTES_OF_A_PATCH + outlines.max(0.0),
                seconds: points * 12_000.0 * 1e-9,
            })
        }
        // bytes_of_examples_op has their bytes, since the image is cut before
        PublishedOp::Objects { .. } => of_points(0.0, 2000.0, MOST_OBJECT_POINTS.min(cells)),
        _ => None,
    }
}

// a pass over the raster before the op, one chunk at a time
fn training_seconds(op: &PublishedOp, cells: f64, raster_bands: f64) -> f64 {
    const NANOSECONDS_PER_VALUE: f64 = 60.0;
    let read = cells * raster_bands * NANOSECONDS_PER_VALUE;
    let nanoseconds = match op {
        PublishedOp::ClassStatistics { .. } => cells * 200.0,
        PublishedOp::WaterMap(_) | PublishedOp::WaterAreas(_) => read + cells * 100.0,
        // the first pass finds the lowest and the highest value
        PublishedOp::AutomaticThreshold => 2.0 * read,
        PublishedOp::TopographicCorrection { .. } => cells * (6000.0 + 200.0 * raster_bands),
        PublishedOp::Pca { .. } => read + cells * raster_bands * raster_bands * 5.0,
        // 10000 cells are grouped, over and over
        PublishedOp::Kmeans { clusters } => {
            read + 1e4 * 200.0 * f64::from(*clusters) * raster_bands
        }
        PublishedOp::LandCover { examples } => {
            read + nanoseconds_of_training(cells, raster_bands, examples)
        }
        PublishedOp::GroundwaterLevel(settings) => {
            let of_pumping = settings
                .pumping_days
                .map_or(0.0, |_| NANOSECONDS_OF_PUMPING);
            cells * (nanoseconds_of_lasting_flow(&settings.flow) + of_pumping)
        }
        PublishedOp::GroundwaterPollution(settings) => {
            cells * nanoseconds_of_lasting_flow(&settings.flow)
                + most_cell_steps(cells) * NANOSECONDS_PER_CELL_STEP
        }
        _ => 0.0,
    };
    nanoseconds * 1e-9
}

// a raster an op reads beside the first one
pub(super) struct OtherRead {
    pub(super) source: Arc<dyn Source>,
    pub(super) bands: u16,
    pub(super) regridding: Regridding,
    // in the crs of the result
    pub(super) raster_cell_size: f64,
    // of the result's area
    pub(super) share_of_grid: f64,
}

#[derive(Clone, Copy)]
pub(super) enum FileLayout {
    AsStored,
    // blocks of 512 cells a side and an overview at every power of two
    Converted,
}

#[derive(Clone, Copy)]
pub(super) struct RunCost<'a> {
    pub(super) source: &'a dyn Source,
    pub(super) layout: FileLayout,
    pub(super) op: &'a PublishedOp,
    pub(super) regridding: Regridding,
    pub(super) chunk_px: u32,
    pub(super) reads_neighbours: bool,
    // in the crs of the result
    pub(super) raster_cell_size: f64,
    pub(super) raster_bands: u16,
    pub(super) raster_dtype: Dtype,
    pub(super) bands_computed: u16,
    pub(super) result_bands: u16,
    pub(super) makes_features: bool,
    // of an op that follows the sun
    pub(super) latitude: Option<f64>,
    // of an op that searches where lines cross
    pub(super) crossings: Option<usize>,
    pub(super) contour_plan: Option<ContourPlan>,
    pub(super) others: &'a [OtherRead],
    pub(super) metres_per_crs_unit: f64,
    // read for a pixel of the finest level, a side
    pub(super) cells_per_pixel: f64,
}

pub(crate) fn processors() -> f64 {
    std::thread::available_parallelism().map_or(1, |count| count.get()) as f64
}

// the overview read for a pixel has at least half its size
fn overview_cells_per_pixel(cells_per_pixel: f64) -> f64 {
    match cells_per_pixel < 1.0 {
        true => cells_per_pixel,
        false => cells_per_pixel / cells_per_pixel.log2().floor().exp2(),
    }
}

fn bytes_per_band(grid: &ExportGrid) -> f64 {
    const BYTES_WITHOUT_COLUMNS: f64 = 30.0 * MEBIBYTE;
    let bytes_per_column = (11.0 + processors()) * 1024.0;
    BYTES_WITHOUT_COLUMNS + bytes_per_column * grid.cols as f64
}

impl RunCost<'_> {
    fn reads_of_others(&self) -> impl Iterator<Item = (&OtherRead, RunCost<'_>)> {
        self.others.iter().map(|other| {
            let of_other = RunCost {
                source: other.source.as_ref(),
                regridding: match (self.regridding, other.regridding) {
                    // cells of another size are not those of the other raster either
                    (Regridding::SameCrs | Regridding::OtherCrs, Regridding::None) => {
                        Regridding::SameCrs
                    }
                    (_, regridding) => regridding,
                },
                raster_cell_size: other.raster_cell_size,
                raster_bands: other.bands,
                others: &[],
                cells_per_pixel: 1.0,
                ..*self
            };
            (other, of_other)
        })
    }

    // of the raster, a side of a pixel
    fn input_cells_per_pixel(&self, level: u32, resolution: f64) -> f64 {
        let stored = resolution / self.source.grid().base_resolution;
        match level {
            0 => self.cells_per_pixel.min(stored).max(1.0),
            _ => 1.0,
        }
    }

    fn cells_held_by_read(&self, resolution: f64, side_px: f64) -> CellsHeldByRead {
        match self.layout {
            FileLayout::AsStored => self.source.cells_held_by_read(resolution, side_px),
            FileLayout::Converted => {
                let cells =
                    overview_cells_per_pixel(resolution / self.source.grid().base_resolution);
                CellsHeldByRead {
                    window: (side_px * cells).powi(2),
                    decoded_block: (COG_TILE_PX * COG_TILE_PX) as f64,
                }
            }
        }
    }

    fn cells_decoded_by_read(&self, resolution: f64, columns_px: f64, rows_px: f64) -> f64 {
        match self.layout {
            FileLayout::AsStored => self
                .source
                .cells_decoded_by_read(resolution, columns_px, rows_px),
            FileLayout::Converted => {
                let cells =
                    overview_cells_per_pixel(resolution / self.source.grid().base_resolution);
                let block = COG_TILE_PX as f64;
                let decoded = |pixels: f64| (pixels * cells / block).ceil() * block;
                decoded(columns_px) * decoded(rows_px)
            }
        }
    }

    fn bytes_of_large_reads(&self, reads: f64, cells: CellsHeldByRead) -> f64 {
        // 8000 x 8000 cells without overviews took 10 bytes a cell
        const BYTES_PER_WINDOW_CELL: f64 = 12.0;
        // blocks of 2048 and 4096 cells a side took 11 bytes a cell for bandmath and 26 for focal
        let bytes_per_block_cell = match self.reads_neighbours {
            true => 28.0,
            false => 16.0,
        };
        // memory_without_large_reads was measured on files with overviews and blocks up to 512 cells a side
        let window_cells = (cells.window - CHUNK_PX * CHUNK_PX).max(0.0);
        let block_cells = (cells.decoded_block - (COG_TILE_PX * COG_TILE_PX) as f64).max(0.0);
        reads * (window_cells * BYTES_PER_WINDOW_CELL + block_cells * bytes_per_block_cell)
    }

    fn bytes_of_the_largest_reads(&self, grid: &ExportGrid) -> f64 {
        let raster_resolution = self.source.grid().base_resolution;
        (0..=overview_levels(grid.cols, grid.rows))
            .map(|index| {
                let level = grid.level(index as usize);
                let resolution = level.pixel_size / self.raster_cell_size * raster_resolution;
                let finer = self.input_cells_per_pixel(index, resolution);
                let chunks_across = (level.cols as f64 / CHUNK_PX).ceil();
                let chunks_down = (level.rows as f64 / CHUNK_PX).ceil();
                self.bytes_of_large_reads(
                    (chunks_across * chunks_down).min(processors()),
                    self.cells_held_by_read(resolution / finer, CHUNK_PX * finer),
                )
            })
            .fold(0.0, f64::max)
    }

    fn bytes_of_far_windows(&self, grid: &ExportGrid) -> f64 {
        let Some(window) = far_window_of_op(self.op, grid.pixel_size, f64::from(self.raster_bands))
        else {
            return 0.0;
        };
        let chunk_px = f64::from(self.chunk_px);
        let chunks = |cells: usize| (cells as f64 / chunk_px).ceil();
        let side = |cells: usize| {
            // the first and the last chunk have the edge of the raster on one side
            let margins = if chunks(cells) > 2.0 { 2.0 } else { 1.0 };
            (chunk_px + margins * window.margin_cells).min(cells as f64)
        };
        let at_once = (chunks(grid.cols) * chunks(grid.rows)).min(processors());
        let chunk_cells = chunk_px.min(grid.cols as f64) * chunk_px.min(grid.rows as f64);
        let margin_cells = side(grid.cols) * side(grid.rows) - chunk_cells;
        at_once
            * (chunk_cells * window.bytes_per_chunk_cell
                + margin_cells * window.bytes_per_margin_cell)
    }

    fn bytes_of_resampling(&self) -> f64 {
        // 10000 x 10000 cells into another crs took up to 310 MiB, and the rest of the estimate is 309
        match self.op {
            PublishedOp::Reproject { .. } => 80.0 * MEBIBYTE,
            _ => 0.0,
        }
    }

    fn bytes_of_shapes(&self) -> f64 {
        // 99000 corners over 10000 x 10000 cells took up to 40 MiB
        const BYTES_PER_CORNER: f64 = 600.0;
        let corners = match self.op {
            PublishedOp::ClipToOutline { outline } => outline.0.corners(),
            PublishedOp::Rasterize { features } => features.0.corners(),
            PublishedOp::Suitability(map) => map.corners(),
            PublishedOp::CarveLines { lines, .. } | PublishedOp::RaiseWalls { lines, .. } => {
                lines.0.corners()
            }
            PublishedOp::BlockedCrossings { roads, streams, .. } => {
                roads.0.corners() + streams.0.corners()
            }
            PublishedOp::HeightsFromContours {
                contours,
                spot_heights,
                ..
            } => {
                let of_points = spot_heights.as_ref().map_or(0, |points| points.0.corners());
                contours.0.corners() + of_points
            }
            PublishedOp::LandCover { examples } => examples.0.corners(),
            PublishedOp::ClassAccuracy { checks } => checks.0.corners(),
            PublishedOp::HeightAccuracy { points, .. } => points.0.corners(),
            PublishedOp::GroundwaterLevel(settings) => settings.corners(),
            PublishedOp::GroundwaterPollution(settings) => settings.corners(),
            _ => 0,
        };
        corners as f64 * BYTES_PER_CORNER
    }

    fn bytes_of_shadows(&self) -> f64 {
        let PublishedOp::TopographicCorrection { sun_height, .. } = self.op else {
            return 0.0;
        };
        // SunIncidence reads the ground toward the sun for summits of 9000 m, up to 4096 cells
        const HIGHEST_SUMMIT_METRES: f64 = 9000.0;
        const LONGEST_SHADOW_CELLS: f64 = 4096.0;
        const BYTES_PER_CELL: f64 = 40.0;
        let shadow_metres = HIGHEST_SUMMIT_METRES / sun_height.to_radians().tan();
        let dem_cells = self.others.iter().map(|dem| {
            let cell_metres = dem.raster_cell_size * self.metres_per_crs_unit;
            (shadow_metres / cell_metres).min(LONGEST_SHADOW_CELLS) + CHUNK_PX
        });
        processors() * BYTES_PER_CELL * dem_cells.map(|side| side * side).sum::<f64>()
    }

    pub(super) fn memory_bytes(&self, grid: &ExportGrid) -> u64 {
        let large_reads = self.bytes_of_the_largest_reads(grid) * f64::from(self.raster_bands);
        let others: f64 = self
            .reads_of_others()
            .map(|(_, other)| {
                let bands = f64::from(other.raster_bands);
                // sheets on the same cells are read as one raster with the first
                let is_a_sheet = matches!(
                    (self.op, other.regridding),
                    (PublishedOp::Mosaic { .. }, Regridding::None)
                );
                if is_a_sheet {
                    return 0.0;
                }
                bands * (other.bytes_of_the_largest_reads(grid) + bytes_per_band(grid))
            })
            .sum();
        let features = cost_of_features(self.op, grid).map_or(0.0, |features| features.bytes);
        (self.bytes_without_large_reads(grid)
            + large_reads
            + others
            + self.bytes_of_far_windows(grid)
            + self.bytes_of_shadows()
            + self.bytes_of_shapes()
            + bytes_of_examples_op(self.op, grid, f64::from(self.raster_bands))
            + self.bytes_of_resampling()
            + features) as u64
    }

    fn bytes_without_large_reads(&self, grid: &ExportGrid) -> f64 {
        let region_bytes = self.kernel(grid).region_bytes;
        if region_bytes > 0.0 {
            // regions of 1 to 9 million cells with 5 processors took 74 to 95 % of the sum
            // sieve and proximity on 24 million cells took 9 bytes a cell more on f32 than on i32, and 14 more on f64
            const BYTES_PER_CAST_CELL: f64 = 16.0;
            let cast_bytes = match self.op.format_read(self.raster_dtype) {
                Some(_) => (grid.cols * grid.rows) as f64 * BYTES_PER_CAST_CELL,
                None => 0.0,
            };
            return (74.0 + 2.0 * processors()) * MEBIBYTE + region_bytes + cast_bytes;
        }
        let columns = grid.cols as f64;
        if self.makes_features {
            return 110.0 * MEBIBYTE + 4.5 * 1024.0 * columns;
        }
        // peaks of 1 band on 2000 to 16000 columns with 4 to 16 processors were 60 to 95 % of the sum
        const BYTES_WITHOUT_BANDS: f64 = 112.0 * MEBIBYTE;
        const BYTES_OF_THE_PROGRAM: f64 = 60.0 * MEBIBYTE;
        let bytes_per_band_computed = bytes_per_band(grid);
        // bandmath over 12 to 40 bands with 5 processors took up to 23 MiB for each band it did not compute
        let bytes_per_band_only_read = (5.0 * MEBIBYTE * processors()).min(bytes_per_band_computed);
        let computed = f64::from(self.bands_computed);
        // the 8 bands of texture over one band took 13 MiB each on 1000 columns and 38 on 5000
        let bytes_per_band_added = 12.0 * MEBIBYTE + 9.0 * 1024.0 * columns;
        let added = (f64::from(self.result_bands) - computed).max(0.0);
        if let PublishedOp::Trend { .. } = self.op {
            // 10 to 24 dates on 1000 to 3300 columns with 5 and 10 processors took up to 95 % of this
            let bytes_per_date =
                (18.0 + 2.0 * processors()) * MEBIBYTE + (5.0 + processors()) * 1024.0 * columns;
            return BYTES_OF_THE_PROGRAM
                + f64::from(self.raster_bands) * bytes_per_date.min(1.3 * bytes_per_band_computed);
        }
        // 3 to 40 bands took 1.2 of this for each band, and the first hides behind the chunk cache
        let of_computed_bands = match self.bands_computed {
            1 => BYTES_WITHOUT_BANDS + bytes_per_band_computed,
            _ => BYTES_OF_THE_PROGRAM + 1.3 * computed * bytes_per_band_computed,
        };
        of_computed_bands
            + bytes_per_band_only_read * (f64::from(self.raster_bands) - computed).max(0.0)
            + bytes_per_band_added * added
    }

    fn kernel(&self, level: &ExportGrid) -> Kernel {
        kernel_of_op(
            self.op,
            &LevelCells {
                cells: level.cols as f64 * level.rows as f64,
                longest_side: level.cols.max(level.rows) as f64,
                cell_size: level.pixel_size,
                chunk_px: f64::from(self.chunk_px),
                raster_bands: f64::from(self.raster_bands),
                result_bands: f64::from(self.result_bands),
                latitude: self.latitude,
                crossings: self.crossings,
                contour_plan: self.contour_plan,
            },
        )
    }

    fn nanoseconds_of_pull(&self, index: u32, level: &ExportGrid) -> f64 {
        // float32 cells of deflate blocks took 10 in blocks up to 512 cells a side and 40 in blocks of 4096
        const NANOSECONDS_PER_DECODED_CELL: f64 = 48.0;
        let chunk_px = f64::from(self.chunk_px);
        let rows_per_read = chunk_px.min(COG_TILE_PX as f64);
        // the chunk cache is too small for chunks of large blocks, and the rows around a strip decode them again
        let decodes_per_read = match self.reads_neighbours && chunk_px > COG_TILE_PX as f64 {
            true => 2.0,
            false => 1.0,
        };
        let raster_resolution = self.source.grid().base_resolution;
        let resolution = level.pixel_size / self.raster_cell_size * raster_resolution;
        let reads =
            (level.cols as f64 / chunk_px).ceil() * (level.rows as f64 / rows_per_read).ceil();
        let finer = self.input_cells_per_pixel(index, resolution);
        let decoded_cells =
            self.cells_decoded_by_read(resolution / finer, chunk_px * finer, rows_per_read * finer)
                * reads
                * decodes_per_read;
        let cells = level.cols as f64 * level.rows as f64;
        f64::from(self.raster_bands)
            * (decoded_cells * NANOSECONDS_PER_DECODED_CELL + cells * self.regridding.nanoseconds())
    }

    pub(super) fn seconds(&self, grid: &ExportGrid) -> f64 {
        let chunk_px = f64::from(self.chunk_px);
        let rows_per_read = chunk_px.min(COG_TILE_PX as f64);
        let coarsest = match self.makes_features {
            true => 0,
            false => overview_levels(grid.cols, grid.rows),
        };
        (0..=coarsest)
            .map(|index| {
                let level = grid.level(index as usize);
                let kernel = self.kernel(&level);
                let chunks_across = (level.cols as f64 / chunk_px).ceil();
                let reads = chunks_across * (level.rows as f64 / rows_per_read).ceil();
                let others = self.reads_of_others();
                // the report of a fire counts the classes without fuel in a second read
                let reads_of_classes = match self.op {
                    PublishedOp::FireSpreadRate { .. }
                    | PublishedOp::FireArrivalTime { .. }
                    | PublishedOp::FirePath { .. }
                        if index == 0 =>
                    {
                        2.0
                    }
                    _ => 1.0,
                };
                let pulled = self.nanoseconds_of_pull(index, &level)
                    + others
                        .map(|(read, other)| {
                            read.share_of_grid
                                * reads_of_classes
                                * other.nanoseconds_of_pull(index, &level)
                        })
                        .sum::<f64>();
                let chunks_at_once = match kernel.region_bytes > 0.0 {
                    true => reads,
                    // write_geotiff pulls one strip of blocks at a time
                    false => chunks_across * COG_TILE_PX as f64 / rows_per_read,
                }
                .min(processors());
                pulled / chunks_at_once
                    + kernel.nanoseconds
                        / match kernel.region_bytes > 0.0 {
                            true => kernel.most_processors.min(processors()),
                            false => chunks_at_once,
                        }
                    + kernel.encode_nanoseconds / processors()
            })
            .sum::<f64>()
            * 1e-9
            + self.seconds_once(grid)
    }

    fn seconds_once(&self, grid: &ExportGrid) -> f64 {
        // the summary reads the values back on one processor
        const NANOSECONDS_PER_VALUE_READ_BACK: f64 = 24.0;
        let cells = grid.cols as f64 * grid.rows as f64;
        let result = match cost_of_features(self.op, grid) {
            Some(features) => features.seconds,
            None => cells * f64::from(self.result_bands) * NANOSECONDS_PER_VALUE_READ_BACK * 1e-9,
        };
        result + training_seconds(self.op, cells, f64::from(self.raster_bands))
    }
}
