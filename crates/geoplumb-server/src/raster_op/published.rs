use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::elements::plant_water_use::WeatherBands;
use geoplumb::elements::tasseled_cap::ReflectanceKind;
use geoplumb::elements::{
    DepressionRouting, FlowPartition, FocalOp, RaindropEnd, RuggednessAlgorithm, SlopeUnit,
    SmoothingStrength, SolarOutput,
};
use geoplumb::resample::{Footprint, Kernel, Resampling};
use schemars::JsonSchema;
use schemars::generate::SchemaSettings;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use terrano_core::SunPosition;

use super::RasterOpResult;
use super::class_shapes::ClassShapes;
use super::class_statistics::ClassStatistic;
use super::from_examples::ExamplesOp;
use super::graph_ops::{DiversityMeasure, GraphOp, WindowShape, WindowStatistic};
use super::groundwater::{GroundwaterLevelSettings, GroundwaterOp, GroundwaterPollutionSettings};
use super::land_cover::{self, ClassCurveNumbers, ClassRoughness, SoilGroup};
use super::other_rasters::{HeightUnit, RasterId};
use super::shapes::{Outline, ValuedShapes};
use super::suitability::SuitabilityMap;
use super::summary::{FirstBandDrawnAs, ShownBands};
use super::water_map::{ThresholdOp, WaterSettings};
use crate::config::{
    BinaryOpConfig, ClassRange, ConnectednessConfig, DespeckleConfig, DistanceUnitsConfig, LonLat,
    OpConfig, TravelCostConfig, UnaryOpConfig, WallBase, default_albedo,
    default_cohesion_kilopascals, default_conductivity_metres_per_day,
    default_fill_maximum_distance, default_friction_angle_degrees, default_largest_height_change,
    default_least_dam_metres, default_linke_turbidity, default_longest_slope_metres,
    default_road_width_metres, default_slope_position_flatness,
    default_smallest_hollow_cubic_metres, default_soil_depth_metres,
    default_soil_kilograms_per_cubic_metre,
};
use crate::fire::{FireConditions, FireResult, FireStart};

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum SpeckleFilter {
    Lee,
    Kuan,
    GammaMap,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum ConstantOp {
    Add,
    Multiply,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum CellFunction {
    Sqrt,
    Abs,
    Log,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum TouchingCells {
    Sides,
    SidesAndCorners,
}

impl From<TouchingCells> for ConnectednessConfig {
    fn from(touching: TouchingCells) -> ConnectednessConfig {
        match touching {
            TouchingCells::Sides => ConnectednessConfig::Four,
            TouchingCells::SidesAndCorners => ConnectednessConfig::Eight,
        }
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum NumberFormat {
    U8,
    I8,
    U16,
    I16,
    U32,
    I32,
    F32,
    F64,
}

impl NumberFormat {
    pub(super) fn is_whole_numbers(self) -> bool {
        !matches!(self, NumberFormat::F32 | NumberFormat::F64)
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            NumberFormat::U8 => "u8",
            NumberFormat::I8 => "i8",
            NumberFormat::U16 => "u16",
            NumberFormat::I16 => "i16",
            NumberFormat::U32 => "u32",
            NumberFormat::I32 => "i32",
            NumberFormat::F32 => "f32",
            NumberFormat::F64 => "f64",
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum CellResampling {
    Nearest,
    #[default]
    Bilinear,
    Cubic,
    Average,
    MostCommon,
}

impl From<CellResampling> for Resampling {
    fn from(resampling: CellResampling) -> Resampling {
        match resampling {
            CellResampling::Nearest => Resampling::Nearest,
            CellResampling::Bilinear => Resampling::Kernel(Kernel::Bilinear),
            CellResampling::Cubic => Resampling::Kernel(Kernel::Cubic),
            CellResampling::Average => Resampling::Footprint(Footprint::Average),
            CellResampling::MostCommon => Resampling::Footprint(Footprint::Mode),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
#[schemars(title = "Value")]
pub(super) struct CellValue {
    #[schemars(title = "Value")]
    value: f64,
}

// a request can name only these ops, and none of them may take a path, a url or a layer name
#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(super) enum PublishedOp {
    #[schemars(
        title = "Slope",
        description = "How steep the ground is, in degrees or in percent. 45 degrees are 100 percent.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Slope {
        #[serde(default)]
        #[schemars(title = "Unit")]
        unit: SlopeUnit,
    },
    #[schemars(
        title = "Aspect",
        description = "The compass direction a slope faces, in degrees from north. Flat ground has no value.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Aspect,
    #[schemars(
        title = "Hillshade",
        description = "The ground lit by a sun at a chosen place in the sky, from 1 for dark to 255 for bright.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Hillshade {
        #[serde(default = "default_azimuth")]
        #[schemars(title = "Direction of the sun", range(min = 0.0, max = 360.0), extend("x-unit" = "°"))]
        azimuth: f64,
        #[serde(default = "default_altitude")]
        #[schemars(title = "Height of the sun", range(min = 0.0, max = 90.0), extend("x-unit" = "°"))]
        altitude: f64,
    },
    #[schemars(
        title = "Ruggedness",
        description = "How much a cell differs from its eight neighbours, in metres.",
        extend("x-input" = "elevation")
    )]
    Tri {
        #[serde(default)]
        #[schemars(title = "Formula")]
        algorithm: RuggednessAlgorithm,
    },
    #[schemars(
        title = "Topographic position",
        description = "The height of a cell above the mean of its eight neighbours, in metres.",
        extend("x-input" = "elevation")
    )]
    Tpi,
    #[schemars(
        title = "Roughness",
        description = "The largest height difference between a cell and its eight neighbours, in metres.",
        extend("x-input" = "elevation")
    )]
    Roughness,
    #[schemars(
        title = "Curvature down the slope",
        description = "How the slope changes downhill, in 1/m. Water speeds up where it is positive and slows down where it is negative. A longer distance leaves out small bumps and the noise of a scan.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    ProfileCurvature {
        #[serde(default)]
        #[schemars(with = "f64", title = "How far around, the eight neighbours when empty", range(min = 1.0, max = 50000.0), extend("x-unit" = "m"))]
        distance_metres: Option<f64>,
    },
    #[schemars(
        title = "Curvature across the slope",
        description = "How the slope bends sideways, in 1/m. Water spreads where it is positive and gathers where it is negative. A longer distance leaves out small bumps and the noise of a scan.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    TangentialCurvature {
        #[serde(default)]
        #[schemars(with = "f64", title = "How far around, the eight neighbours when empty", range(min = 1.0, max = 50000.0), extend("x-unit" = "m"))]
        distance_metres: Option<f64>,
    },
    #[schemars(
        title = "Flat valley floors",
        description = "How flat and how low the ground is, from small valleys to wide plains. Under 0.5 a cell is no valley floor, from 0.5 to 1.5 it is a small or steep one, and higher numbers are wider and flatter floors, where rivers leave soil and floods spread. Ground outside the area is not looked at.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    ValleyFlatness,
    #[schemars(
        title = "Landforms",
        description = "One of ten landforms for each cell: 1 flat, 2 peak, 3 ridge, 4 shoulder, 5 spur, 6 slope, 7 hollow, 8 footslope, 9 valley, 10 pit. The search distance is the size of the landforms, 10 to 50 cells as a rule.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Geomorphon {
        #[schemars(title = "Search distance", range(min = 1.0, max = 10000.0), extend("x-unit" = "m"))]
        search_metres: f64,
        #[serde(default = "default_flatness")]
        #[schemars(title = "Steepest flat ground", range(min = 0.0, max = 45.0), extend("x-unit" = "°"))]
        flatness_degrees: f64,
    },
    #[schemars(
        title = "Ridges, slopes and valleys",
        description = "Where each cell lies on its slope: 1 ridge, 2 upper slope, 3 middle slope, 4 flat, 5 lower slope, 6 valley. The height is compared with the ground around it. A short distance finds small ridges and ditches, a long one finds mountains and wide valleys.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    SlopePosition {
        #[schemars(title = "How far around", range(min = 1.0, max = 50000.0), extend("x-unit" = "m"))]
        distance_metres: f64,
        #[serde(default = "default_slope_position_flatness")]
        #[schemars(title = "Steepest flat ground", range(min = 0.0, max = 45.0), extend("x-unit" = "°"))]
        flatness_degrees: f64,
    },
    #[schemars(
        title = "Height against the surroundings",
        description = "How much a cell stands out from the ground around it, looked for at every distance from the shortest to the longest. The first band is above 0 on ridges and hills and below 0 in valleys and hollows, and 1 is the usual height difference around the cell. The second band is the distance in metres where the cell stands out most, which is the size of its hill or valley.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    LargestDeviation {
        #[schemars(title = "Shortest distance", range(min = 1.0, max = 50000.0), extend("x-unit" = "m"))]
        smallest_distance_metres: f64,
        #[schemars(title = "Longest distance", range(min = 1.0, max = 50000.0), extend("x-unit" = "m"))]
        largest_distance_metres: f64,
    },
    #[schemars(
        title = "Share of lower ground nearby",
        description = "How much of the ground around each cell is lower than the cell, in percent. Hilltops are near 100, valley floors near 0. A few wrong heights change it little.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    HeightPercentile {
        #[schemars(title = "How far around", range(min = 1.0, max = 50000.0), extend("x-unit" = "m"))]
        distance_metres: f64,
    },
    #[schemars(
        title = "Visible ground",
        description = "The ground an observer sees: 1 where it is visible, 0 where terrain hides it. Ground outside the area hides nothing.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Viewshed {
        #[schemars(title = "Observer")]
        observer: LonLat,
        #[serde(default = "default_eye_height")]
        #[schemars(title = "Eye height", range(min = 0.0, max = 1000.0), extend("x-unit" = "m"))]
        height: f64,
        #[schemars(title = "How far", range(min = 1.0, max = 50000.0), extend("x-unit" = "m"))]
        radius: f64,
    },
    #[schemars(
        title = "Sun on the ground",
        description = "The energy of the sun on one clear day in Wh/m², or the hours of direct sun, with the shadows of the terrain. Terrain outside the area casts no shadow.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    SolarEnergy {
        #[serde(default = "default_year")]
        #[schemars(title = "Year", range(min = 1800, max = 2200))]
        year: u16,
        #[serde(default = "default_month")]
        #[schemars(title = "Month", range(min = 1, max = 12))]
        month: u8,
        #[serde(default = "default_day")]
        #[schemars(title = "Day", range(min = 1, max = 31))]
        day: u8,
        #[serde(default)]
        #[schemars(title = "Result")]
        output: SolarOutput,
        #[serde(default = "default_linke_turbidity")]
        #[schemars(
            title = "Haze of the air (Linke turbidity)",
            range(min = 1.0, max = 10.0)
        )]
        linke_turbidity: f64,
        #[serde(default = "default_albedo")]
        #[schemars(
            title = "Share of light the ground reflects",
            range(min = 0.0, max = 1.0)
        )]
        albedo: f64,
    },
    #[schemars(
        title = "Sun on the ground over a year or season",
        description = "The energy of the sun from one date to another in kWh/m², under a sky that is always clear, with the shadows of the terrain. Clouds are not in it, so the real energy is lower. Terrain outside the area casts no shadow.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    SolarEnergyOfPeriod {
        #[serde(default = "default_year")]
        #[schemars(title = "Year of the first day", range(min = 1800, max = 2200))]
        first_year: u16,
        #[serde(default = "default_first_of_year")]
        #[schemars(title = "Month of the first day", range(min = 1, max = 12))]
        first_month: u8,
        #[serde(default = "default_first_of_year")]
        #[schemars(title = "First day", range(min = 1, max = 31))]
        first_day: u8,
        #[serde(default = "default_year")]
        #[schemars(title = "Year of the last day", range(min = 1800, max = 2200))]
        last_year: u16,
        #[serde(default = "default_last_month")]
        #[schemars(title = "Month of the last day", range(min = 1, max = 12))]
        last_month: u8,
        #[serde(default = "default_last_day")]
        #[schemars(title = "Last day", range(min = 1, max = 31))]
        last_day: u8,
        #[serde(default = "default_linke_turbidity")]
        #[schemars(
            title = "Haze of the air (Linke turbidity)",
            range(min = 1.0, max = 10.0)
        )]
        linke_turbidity: f64,
        #[serde(default = "default_albedo")]
        #[schemars(
            title = "Share of light the ground reflects",
            range(min = 0.0, max = 1.0)
        )]
        albedo: f64,
    },
    #[schemars(
        title = "Horizon and sun at a point",
        description = "How high the terrain stands around a point in each direction, when the sun comes up and goes down behind it on one date, and the hours of direct sun in each month of that year. Terrain outside the area hides nothing, and the report says how far the area should reach.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    HorizonReport {
        #[schemars(title = "Point")]
        point: LonLat,
        #[serde(default = "default_year")]
        #[schemars(title = "Year", range(min = 1800, max = 2200))]
        year: u16,
        #[serde(default = "default_month")]
        #[schemars(title = "Month", range(min = 1, max = 12))]
        month: u8,
        #[serde(default = "default_day")]
        #[schemars(title = "Day", range(min = 1, max = 31))]
        day: u8,
    },
    #[schemars(
        title = "Flow direction",
        description = "The direction water leaves each cell in: 1 east, 2 south-east, 4 south, 8 south-west, 16 west, 32 north-west, 64 north, 128 north-east. It is 0 where water leaves the area.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    FlowDirection {
        #[serde(default)]
        #[schemars(title = "Hollows: fill them, or breach what dams them, dikes too")]
        depressions: DepressionRouting,
    },
    #[schemars(
        title = "Contributing area",
        description = "The ground that drains through each cell, in m². Water from outside the area is not counted.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    FlowAccumulation {
        #[serde(default)]
        #[schemars(title = "Hollows: fill them, or breach what dams them, dikes too")]
        depressions: DepressionRouting,
        #[serde(default)]
        #[schemars(title = "Lower neighbours the water goes to")]
        partition: FlowPartition,
    },
    #[schemars(
        title = "Remove depressions",
        description = "The heights without the hollows that hold water back, for other flood software. Fill raises a hollow to its lowest rim, breach cuts a channel through what dams it.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    RemoveDepressions {
        #[serde(default)]
        #[schemars(title = "Method")]
        method: DepressionRouting,
    },
    #[schemars(
        title = "Smooth terrain",
        description = "Smoothing for a height model from lidar, with cells up to 2 m. It takes noise out before slope or contour lines and keeps ditches, ridges and banks several cells wide. Low or narrow ones shrink or vanish, and the top or foot of a dike or wall can move by up to the largest change. Take heights for a flood from the original.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    SmoothTerrain {
        #[serde(default)]
        #[schemars(title = "Strength, a higher one also takes wider ditches and banks")]
        strength: SmoothingStrength,
        #[serde(default = "default_largest_height_change")]
        #[schemars(title = "Largest change of a height, the top of a dike too", range(min = 0.01, max = 100.0), extend("x-unit" = "m"))]
        largest_change_metres: f64,
    },
    #[schemars(
        title = "Roads that dam a stream",
        description = "Points where a road or path crosses a stream and holds its water back in the heights, so that a culvert or bridge is missing there. Each has the height of the dam in metres and the numbers of its road and stream. The streams have to follow the lowest ground of the heights, and one that is split at a road is not found there.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    BlockedCrossings {
        #[schemars(
            title = "Roads, and a column with their numbers",
            length(min = 1, max = 10000)
        )]
        roads: ValuedShapes,
        #[schemars(
            title = "Streams, and a column with their numbers",
            length(min = 1, max = 10000)
        )]
        streams: ValuedShapes,
        #[serde(default = "default_road_width_metres")]
        #[schemars(title = "Widest road, with its slopes", range(min = 1.0, max = 500.0), extend("x-unit" = "m"))]
        road_width_metres: f64,
        #[serde(default = "default_least_dam_metres")]
        #[schemars(title = "Lowest dam that counts", range(min = 0.01, max = 100.0), extend("x-unit" = "m"))]
        least_dam_metres: f64,
    },
    #[schemars(
        title = "Cut culverts and streams into the ground",
        description = "The heights with the lines of a layer cut into them, such as culverts, so that water passes roads that dam it. Each line falls from its higher to its lower end and never rises. Lines have to follow the lowest ground of the heights, a culvert from above the road to below it. Follow with contributing area or runoff.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    CarveLines {
        #[schemars(
            title = "Lines, and the column with their width in metres",
            length(min = 1, max = 10000)
        )]
        lines: ValuedShapes,
        #[serde(default)]
        #[schemars(title = "Least width, one cell as a minimum", range(min = 0.0, max = 100.0), extend("x-unit" = "m"))]
        least_width_metres: f64,
        #[serde(default)]
        #[schemars(title = "Extra depth", range(min = 0.0, max = 100.0), extend("x-unit" = "m"))]
        extra_depth_metres: f64,
    },
    #[schemars(
        title = "Put a dike or wall on the ground",
        description = "The heights with a dike, wall or berm along the lines of a layer, to find out whether it keeps a site dry. Draw it until the ground is as high as its top, or water goes around the end. Then run flood depth or runoff of a storm, with the same cell size. If that tool needs larger cells, set them here first, because averaging lowers a dike. In flow direction, contributing area, drainage basins and stream order set hollows to fill, because breach cuts through a dike. Height above the stream, basin above a point and slope length and steepness always cut through it.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    RaiseWalls {
        #[schemars(
            title = "Lines, and the column with their width in metres",
            length(min = 1, max = 10000)
        )]
        lines: ValuedShapes,
        #[schemars(title = "Top of the wall, at most 100 above the ground", range(min = -500.0, max = 9000.0), extend("x-unit" = "m"))]
        top_metres: f64,
        #[schemars(title = "The top is measured from")]
        top_measured_from: WallBase,
        #[serde(default)]
        #[schemars(title = "Least width, one cell as a minimum", range(min = 0.0, max = 100.0), extend("x-unit" = "m"))]
        least_width_metres: f64,
    },
    #[schemars(
        title = "Drainage basins",
        description = "A number for each basin that drains to one outlet at the edge of the area.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Watershed {
        #[serde(default)]
        #[schemars(title = "Hollows: fill them, or breach what dams them, dikes too")]
        depressions: DepressionRouting,
    },
    #[schemars(
        title = "Basin above a point",
        description = "The ground that drains through a point, with its area, slope, height curve, longest flow path and time of concentration. The point moves to the nearest stream first. With a rain and a curve number the report has the runoff too, after the NRCS curve number method.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    BasinReport {
        #[schemars(title = "Point at the stream")]
        outlet: LonLat,
        #[serde(default = "default_snap_metres")]
        #[schemars(title = "Farthest the point may move", range(min = 0.0, max = 10000.0), extend("x-unit" = "m"))]
        snap_metres: f64,
        #[schemars(title = "Smallest catchment of a stream", range(min = 1.0), extend("x-unit" = "m²"))]
        threshold: f64,
        #[serde(default)]
        #[schemars(with = "f64", title = "Rain of the storm", range(min = 0.1, max = 2000.0), extend("x-unit" = "mm"))]
        storm_depth_mm: Option<f64>,
        #[serde(default)]
        #[schemars(
            with = "f64",
            title = "Curve number of the basin",
            range(min = 1.0, max = 100.0)
        )]
        curve_number: Option<f64>,
    },
    #[schemars(
        title = "Streams as lines",
        description = "A line for each piece of stream between two junctions, with its Strahler, Shreve and Horton order, length, fall, slope, the ground that drains through its end, and the number of the piece it flows into. Water from outside the area is not counted.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    StreamLines {
        #[schemars(title = "Smallest catchment of a stream", range(min = 1.0), extend("x-unit" = "m²"))]
        threshold: f64,
    },
    #[schemars(
        title = "Basins of the stream pieces",
        description = "The ground that drains into each piece of stream between two junctions, as an area with the number the piece has in Streams as lines.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    StreamBasins {
        #[schemars(title = "Smallest catchment of a stream", range(min = 1.0), extend("x-unit" = "m²"))]
        threshold: f64,
    },
    #[schemars(
        title = "Path of a raindrop",
        description = "The way water takes downhill from a point, with its length and fall. It crosses hollows and ends at the edge of the area, or it ends in the first hollow or on flat ground.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    RaindropPath {
        #[schemars(title = "Where the drop falls")]
        start: LonLat,
        #[serde(default)]
        #[schemars(title = "Where the path ends")]
        ends_at: RaindropEnd,
    },
    #[schemars(
        title = "Hollows that hold water",
        description = "Where water stands when each hollow is full to the point where it spills over: an outline with its area, volume, depth and water level, and that point. A hollow inside another counts with the outer one. Rain, seepage, pipes and culverts are not known, so the ground behind a road with a culvert counts as a hollow. Water leaves over the edge of the area and into gaps in the heights, such as ponds a laser scan has no heights of, so a hollow there is missing or too small. For the water of a storm, use Runoff of a storm.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    WaterHollows {
        #[serde(default = "default_smallest_hollow_cubic_metres")]
        #[schemars(title = "Smallest hollow that counts", range(min = 0.0, max = 1e9), extend("x-unit" = "m³"))]
        smallest_cubic_metres: f64,
    },
    #[schemars(
        title = "Depth of water in hollows",
        description = "The depth of the water in metres when each hollow is full to the point where it spills over. Dry ground has no value. Rain, seepage, pipes and culverts are not known, so the ground behind a road with a culvert counts as a hollow. Water leaves over the edge of the area and into gaps in the heights, so a hollow there is missing or too small. Hollows that hold water gives the outlines and volumes.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    HollowDepth {
        #[serde(default = "default_smallest_hollow_cubic_metres")]
        #[schemars(title = "Smallest hollow that counts", range(min = 0.0, max = 1e9), extend("x-unit" = "m³"))]
        smallest_cubic_metres: f64,
    },
    #[schemars(
        title = "Stream order",
        description = "Streams numbered after Strahler, 1 for those without a tributary. Water from outside the area is not counted.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    StreamOrder {
        #[serde(default)]
        #[schemars(title = "Hollows: fill them, or breach what dams them, dikes too")]
        depressions: DepressionRouting,
        #[schemars(title = "Smallest catchment of a stream", range(min = 1.0), extend("x-unit" = "m²"))]
        threshold: f64,
    },
    #[schemars(
        title = "Height above the stream",
        description = "How far each cell lies above the stream its water reaches, in metres. A river that rises by 2 m reaches the cells under 2.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    HeightAboveDrainage {
        #[schemars(title = "Smallest catchment of a stream", range(min = 1.0), extend("x-unit" = "m²"))]
        threshold: f64,
    },
    #[schemars(
        title = "Flood depth",
        description = "The depth of water at one level, in metres, where it is connected to a starting point in the water.",
        extend("x-input" = "elevation")
    )]
    FloodDepth {
        #[schemars(title = "Water level", range(min = -12000.0, max = 9000.0), extend("x-unit" = "m"))]
        water_level: f64,
        #[schemars(title = "Points in the water", length(min = 1, max = 100))]
        starting_points: Vec<LonLat>,
    },
    #[schemars(
        title = "Runoff of a storm",
        description = "Steady rain on dry ground, in three bands: water depth in metres at the end, the flow that leaves each cell in m³/s, and the flow per metre of width in m²/s.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    Runoff {
        #[schemars(title = "Rain", range(min = 0.1, max = 500.0), extend("x-unit" = "mm/h"))]
        rainfall_mm_per_hour: f64,
        #[serde(default)]
        #[schemars(title = "Rain that seeps in", range(min = 0.0, max = 500.0), extend("x-unit" = "mm/h"))]
        infiltration_mm_per_hour: f64,
        #[schemars(title = "Length of the storm", range(min = 1.0, max = 1440.0), extend("x-unit" = "min"))]
        duration_minutes: f64,
        #[serde(default = "default_roughness")]
        #[schemars(
            title = "Roughness of the ground (Manning), 0.011 asphalt, 0.03 short grass, 0.1 brush",
            range(min = 0.01, max = 1.0)
        )]
        roughness: f64,
    },
    #[schemars(
        title = "Groundwater level",
        description = "The level of the groundwater in one layer of ground, in metres, from the rain that seeps in, rivers, lakes and wells. With wells, a second band has how far they lower it. The raster has the heights of the ground, or for a confined layer those of its top. It is a first estimate: flow between layers, muddy river beds and seasons are left out, and no water crosses the edge of the area.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    GroundwaterLevel(GroundwaterLevelSettings),
    #[schemars(
        title = "Spread of a pollutant in groundwater",
        description = "How far a dissolved pollutant has moved in the groundwater after a time, in milligrams per litre. It works out the lasting level of the groundwater first, and the pollutant drifts with that flow, spreads, clings to the ground and breaks down. You choose how much it spreads, the dispersivity: about a tenth of the way from the pollutant to the place you ask about. Run it with a small and a large value, such as a third and three times of that. A small one gives a stronger cloud that arrives later, a large one a weaker cloud that arrives earlier. Use cells of at most half the dispersivity. It is a first estimate: nothing passes under a river, and pollutants that float or sink, cracks in rock and flow between layers are left out.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    GroundwaterPollution(GroundwaterPollutionSettings),
    #[schemars(
        title = "Slope length and steepness",
        description = "The LS factor of the soil loss equation RUSLE. Ground steeper than 60 percent has no value.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    LsFactor {
        #[serde(default = "default_longest_slope_metres")]
        #[schemars(title = "Longest slope", range(min = 1.0, max = 304.8), extend("x-unit" = "m"))]
        longest_slope_metres: f64,
    },
    #[schemars(
        title = "Wetness",
        description = "Where the ground stays wet: high where much ground drains through a gentle slope, low on ridges and steep slopes. Most values are from 4 to 20, and flat ground and lakes are among the highest. Water from outside the area is not counted. Compare values only on maps with the same cell size.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    WetnessIndex,
    #[schemars(
        title = "Rain that starts landslides",
        description = "The steady rain, in mm a day, at which thin soil slides on each slope. The lower it is, the more likely a landslide. A second band has the state of each slope: 1 slides even when dry, 2 slides in rain, 3 never slides, not even when soaked. The rain is 0 in state 1 and empty in state 3. Where the heights have a gap or end, both bands are empty. The rain is one that lasts for days, less what plants and deep ground take up. It is a first map of where to look, not a check of a building site.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    LandslideRain {
        #[serde(default = "default_soil_depth_metres")]
        #[schemars(title = "Depth of the soil", range(min = 0.1, max = 10.0), extend("x-unit" = "m"))]
        soil_depth_metres: f64,
        #[serde(default = "default_soil_kilograms_per_cubic_metre")]
        #[schemars(title = "Weight of the wet soil", range(min = 1100.0, max = 2700.0), extend("x-unit" = "kg/m³"))]
        soil_kilograms_per_cubic_metre: f64,
        #[serde(default = "default_friction_angle_degrees")]
        #[schemars(title = "Friction angle, the steepest slope of the dry soil: 45 without a cohesion, else 30 to 40", range(min = 10.0, max = 60.0), extend("x-unit" = "°"))]
        friction_angle_degrees: f64,
        #[serde(default = "default_cohesion_kilopascals")]
        #[schemars(title = "Hold of roots and clay (cohesion)", range(min = 0.0, max = 100.0), extend("x-unit" = "kPa"))]
        cohesion_kilopascals: f64,
        #[serde(default = "default_conductivity_metres_per_day")]
        #[schemars(title = "Speed of water in the soaked soil", range(min = 0.001, max = 1000.0), extend("x-unit" = "m/day"))]
        conductivity_metres_per_day: f64,
    },
    #[schemars(
        title = "Contour lines",
        description = "Lines of equal height, each with its elevation.",
        extend("x-input" = "elevation", "x-output" = "features")
    )]
    Contours {
        #[schemars(title = "Height between two lines", range(min = 0.01, max = 5000.0), extend("x-unit" = "m"))]
        interval: f64,
        #[serde(default)]
        #[schemars(title = "Height of one line", range(min = -12000.0, max = 9000.0), extend("x-unit" = "m"))]
        base: f64,
    },
    #[schemars(
        title = "Walking time",
        description = "The time a walker needs from the nearest start, in seconds. Cells without a height are barriers.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    WalkingTime {
        #[schemars(title = "Starts", length(min = 1, max = 100))]
        starts: Vec<LonLat>,
    },
    #[schemars(
        title = "Fastest walk",
        description = "The path a walker takes from the nearest start to a destination, with its time in seconds.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    WalkingPath {
        #[schemars(title = "Starts", length(min = 1, max = 100))]
        starts: Vec<LonLat>,
        #[schemars(title = "Destination")]
        destination: LonLat,
    },
    #[schemars(
        title = "Travel cost",
        description = "The cost of the cheapest way from the nearest start, for a raster with the cost of one metre in each cell. Cells without a value are barriers.",
        extend("x-input" = "cost", "x-metres" = true)
    )]
    CumulativeCost {
        #[schemars(title = "Starts", length(min = 1, max = 100))]
        starts: Vec<LonLat>,
    },
    #[schemars(
        title = "Cheapest path",
        description = "The cheapest way from the nearest start to a destination, for a raster with the cost of one metre in each cell.",
        extend("x-input" = "cost", "x-metres" = true, "x-output" = "features")
    )]
    LeastCostPath {
        #[schemars(title = "Starts", length(min = 1, max = 100))]
        starts: Vec<LonLat>,
        #[schemars(title = "Destination")]
        destination: LonLat,
    },
    #[schemars(
        title = "Fire spread rate",
        description = "How fast a fire in grass, shrubs and litter spreads where it is fastest, in metres a minute, and the direction it heads to in a second band. It reads the heights, a map of fuel and the weather. It leaves out fire in tree crowns, flying sparks, changing weather and firefighting. An estimate for planning, not for decisions during a fire.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    FireSpreadRate {
        #[schemars(title = "Map of fuel", extend("x-values" = "classes"))]
        fuel: RasterId,
        #[serde(flatten)]
        conditions: FireConditions,
    },
    #[schemars(
        title = "Fire spread over time",
        description = "The hours a fire in grass, shrubs and litter needs to each cell, from the places where it starts, in one steady wind. It leaves out fire in tree crowns, flying sparks, changing weather and firefighting. An estimate for planning, not for decisions during a fire.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    FireArrivalTime {
        #[schemars(title = "Map of fuel", extend("x-values" = "classes"))]
        fuel: RasterId,
        #[serde(flatten)]
        start: FireStart,
        #[schemars(title = "How long the fire spreads", range(min = 0.1, max = 24.0), extend("x-unit" = "h"))]
        hours: f64,
        #[serde(flatten)]
        conditions: FireConditions,
    },
    #[schemars(
        title = "Way of a fire to a place",
        description = "The way a fire in grass, shrubs and litter takes to a place first, with its hours, in one steady wind. It leaves out fire in tree crowns, flying sparks, changing weather and firefighting. An estimate for planning, not for decisions during a fire.",
        extend("x-input" = "elevation", "x-metres" = true, "x-output" = "features")
    )]
    FirePath {
        #[schemars(title = "Map of fuel", extend("x-values" = "classes"))]
        fuel: RasterId,
        #[serde(flatten)]
        start: FireStart,
        #[schemars(title = "Place the fire comes to")]
        destination: LonLat,
        #[serde(flatten)]
        conditions: FireConditions,
    },
    #[schemars(
        title = "Neighbourhood statistics",
        description = "The mean, median, lowest or highest value of the cells around each cell, their sum, the range from the lowest to the highest, or the standard deviation.",
        extend("x-input" = "raster")
    )]
    Focal {
        #[serde(default = "default_statistic")]
        #[schemars(title = "Statistic")]
        op: WindowStatistic,
        #[serde(default = "default_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 50), extend("x-unit" = "cells"))]
        radius: u32,
        #[serde(default)]
        #[schemars(title = "Shape")]
        shape: WindowShape,
    },
    #[schemars(
        title = "Weighted neighbourhood",
        description = "The sum of a cell and its eight neighbours, each times its weight.",
        extend("x-input" = "raster")
    )]
    Convolve {
        #[serde(default)]
        #[schemars(title = "Weight north-west")]
        north_west: f32,
        #[serde(default)]
        #[schemars(title = "Weight north")]
        north: f32,
        #[serde(default)]
        #[schemars(title = "Weight north-east")]
        north_east: f32,
        #[serde(default)]
        #[schemars(title = "Weight west")]
        west: f32,
        #[serde(default = "default_centre_weight")]
        #[schemars(title = "Weight of the cell")]
        centre: f32,
        #[serde(default)]
        #[schemars(title = "Weight east")]
        east: f32,
        #[serde(default)]
        #[schemars(title = "Weight south-west")]
        south_west: f32,
        #[serde(default)]
        #[schemars(title = "Weight south")]
        south: f32,
        #[serde(default)]
        #[schemars(title = "Weight south-east")]
        south_east: f32,
    },
    #[schemars(
        title = "Radar speckle filter",
        description = "Takes the speckle out of a radar image. The looks are the independent pictures averaged in it, and fewer looks smooth more.",
        extend("x-input" = "raster")
    )]
    Despeckle {
        #[serde(default = "default_speckle_filter")]
        #[schemars(title = "Filter")]
        filter: SpeckleFilter,
        #[serde(default = "default_speckle_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 15), extend("x-unit" = "cells"))]
        radius: u32,
        #[serde(default = "default_looks")]
        #[schemars(title = "Looks", range(min = 0.1, max = 1000.0))]
        looks: f64,
    },
    #[schemars(
        title = "Radar speckle filter, Frost",
        description = "Takes the speckle out of a radar image with weights that fall with the distance. A larger falloff keeps more detail.",
        extend("x-input" = "raster")
    )]
    DespeckleFrost {
        #[serde(default = "default_speckle_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 15), extend("x-unit" = "cells"))]
        radius: u32,
        #[serde(default = "default_frost_falloff")]
        #[schemars(title = "Falloff", range(min = 0.001, max = 100.0))]
        falloff: f64,
    },
    #[schemars(
        title = "Smooth an image, keep edges",
        description = "Moves each cell to the mean of the near cells with a similar value, so that fields and roofs become even and their edges stay. For images. On a height model it leaves steps, and Smooth terrain does not.",
        extend("x-input" = "raster")
    )]
    MeanShift {
        #[serde(default = "default_mean_shift_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 10), extend("x-unit" = "cells"))]
        radius: u32,
        #[schemars(title = "Largest difference of a similar value", range(min = 0.000001))]
        range: f64,
    },
    #[schemars(
        title = "Texture",
        description = "Eight Haralick features of the values around each cell, one band each: energy, entropy, correlation, inverse difference moment, inertia, cluster shade, cluster prominence and Haralick correlation.",
        extend("x-input" = "raster", "x-one-band" = true)
    )]
    Texture {
        #[schemars(title = "Lowest value")]
        min: f64,
        #[schemars(title = "Highest value")]
        max: f64,
        #[serde(default = "default_bins")]
        #[schemars(title = "Grey levels", range(min = 2, max = 64))]
        bins: u16,
        #[serde(default = "default_texture_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 15), extend("x-unit" = "cells"))]
        radius: u32,
        #[serde(default = "default_offset")]
        #[schemars(title = "Compared with the cell this many columns to the right", range(min = -15, max = 15), extend("x-unit" = "cells"))]
        offset_columns: i32,
        #[serde(default = "default_offset")]
        #[schemars(title = "Compared with the cell this many rows down", range(min = -15, max = 15), extend("x-unit" = "cells"))]
        offset_rows: i32,
    },
    #[schemars(
        title = "Fill gaps",
        description = "Fills cells without a value from the nearest cells around them. Gaps wider than the search stay open in the middle.",
        extend("x-input" = "raster", "x-one-band" = true)
    )]
    FillNodata {
        #[serde(default = "default_fill_maximum_distance")]
        #[schemars(title = "Longest search", range(min = 1.0, max = 500.0), extend("x-unit" = "cells"))]
        maximum_distance: f64,
        #[serde(default)]
        #[schemars(
            title = "Times the filled cells are smoothed",
            range(min = 0, max = 20)
        )]
        smoothing_iterations: u32,
    },
    #[schemars(
        title = "Band math",
        description = "One band from a formula over the raster's bands, b0 for the first, such as (b1 - b0) / (b1 + b0).",
        extend("x-input" = "raster")
    )]
    Bandmath {
        #[schemars(title = "Formula", length(min = 1, max = 500))]
        expr: String,
    },
    #[schemars(
        title = "Water map",
        description = "Open water in a satellite image: 1 for water, 0 for land. It reads the water index NDWI, or an image whose green and infrared bands you set. The limit between water and land is found from the image after Otsu 1979, and an image without clear water is refused. Snow, cloud and deep shadow can look like water.",
        extend("x-input" = "raster", "x-metres" = true)
    )]
    WaterMap(WaterSettings),
    #[schemars(
        title = "Water areas",
        description = "The lakes, ponds and rivers in a satellite image as polygons, each with its area. It reads the water index NDWI, or an image whose green and infrared bands you set. The limit between water and land is found from the image, and an image without clear water is refused. Snow, cloud and deep shadow can look like water.",
        extend("x-input" = "raster", "x-metres" = true, "x-output" = "features")
    )]
    WaterAreas(WaterSettings),
    #[schemars(
        title = "Split into low and high",
        description = "Finds the value that separates the cells of a raster into two groups, after Otsu 1979, and gives 0 below it and 1 from it on. A raster whose values form one group is refused. Calm water is low in a radar image, so it is 0 there.",
        extend("x-input" = "raster", "x-one-band" = true)
    )]
    AutomaticThreshold,
    #[schemars(
        title = "Brightness, greenness and wetness",
        description = "The tasseled cap: three bands from six, how bright the ground is, how green, and how wet its soil and plants are. The raster needs reflectance from 0 to 1 in the order blue, green, red, near infrared, shortwave infrared 1.6 and 2.2 µm. The tool for bands of several rasters in one puts them in order.",
        extend("x-input" = "raster")
    )]
    TasseledCap {
        #[schemars(
            title = "Kind of image: Landsat 8 and 9 on the ground (level 2) or at the satellite (level 1), or Sentinel-2 at the satellite (level 1C)"
        )]
        reflectance: ReflectanceKind,
    },
    #[schemars(
        title = "Water that plants use",
        description = "The water a field of short grass with enough water uses in one day, in mm, after Penman and Monteith (FAO 56). Times the crop coefficient it is the need of a crop. The raster has six bands: highest and lowest temperature in °C, mean relative humidity in %, wind at 2 m in m/s (0.75 times that at 10 m), solar radiation of the day in MJ/m² and height above the sea in m.",
        extend("x-input" = "raster")
    )]
    PlantWaterUse {
        #[serde(default = "default_year")]
        #[schemars(title = "Year", range(min = 1800, max = 2200))]
        year: u16,
        #[schemars(title = "Month", range(min = 1, max = 12))]
        month: u8,
        #[schemars(title = "Day", range(min = 1, max = 31))]
        day: u8,
    },
    #[schemars(
        title = "Water that plants use, from temperatures",
        description = "The water a field of short grass with enough water uses in one day, in mm, from the highest and the lowest temperature of the day alone, two bands in °C, after Hargreaves (FAO 56). It is rougher than the tool that reads all weather, too low where it is windy and too high where the air is humid.",
        extend("x-input" = "raster")
    )]
    PlantWaterFromTemperatures {
        #[serde(default = "default_year")]
        #[schemars(title = "Year", range(min = 1800, max = 2200))]
        year: u16,
        #[schemars(title = "Month", range(min = 1, max = 12))]
        month: u8,
        #[schemars(title = "Day", range(min = 1, max = 31))]
        day: u8,
    },
    #[schemars(
        title = "Trend over time",
        description = "How much each cell changes per year, from a raster with one band for each date, in three bands: the change where it is significant, the change of every cell, and the chance of such a trend in values without one. Significant is a chance of 0.05 or less. A cell needs a value on 5 dates.",
        extend("x-input" = "raster")
    )]
    Trend {
        #[schemars(
            title = "Date of each band, separated by commas, such as 2019, 2020 or 2019-06-30",
            length(min = 1, max = 2000)
        )]
        dates: String,
    },
    #[schemars(
        title = "Add or multiply",
        description = "The same number added to every value of every band, or multiplied with it.",
        extend("x-input" = "raster")
    )]
    ApplyConstant {
        #[schemars(title = "Operation")]
        op: ConstantOp,
        #[schemars(title = "Number")]
        constant: f64,
    },
    #[schemars(
        title = "Square root, absolute value or logarithm",
        description = "One function applied to every value of every band. The logarithm is the natural one.",
        extend("x-input" = "raster")
    )]
    ApplyFunction {
        #[schemars(title = "Function")]
        function: CellFunction,
    },
    #[schemars(
        title = "Number format",
        description = "The same values stored in another number format. Whole number formats round, and values outside their range become the nearest one inside.",
        extend("x-input" = "raster")
    )]
    Cast {
        #[schemars(title = "Format")]
        dtype: NumberFormat,
        #[serde(default)]
        #[schemars(with = "f64", title = "Number for no value, whole number formats only")]
        nodata: Option<f64>,
    },
    #[schemars(
        title = "Keep good cells",
        description = "Keeps the cells whose quality band has one of the listed values, such as clear ground in a satellite image, and empties the others.",
        extend("x-input" = "raster")
    )]
    Mask {
        #[schemars(title = "Quality band, 0 for the first", range(min = 0, max = 1000))]
        band: usize,
        #[schemars(title = "Values to keep", length(min = 1, max = 256))]
        valid_values: Vec<CellValue>,
    },
    #[schemars(
        title = "Reclassify",
        description = "A new value for each range of values. Cells in no range have no value.",
        extend("x-input" = "raster")
    )]
    Reclassify {
        #[schemars(title = "Classes", length(min = 1, max = 256))]
        classes: Vec<ClassRange>,
    },
    #[schemars(
        title = "Principal components",
        description = "The bands combined into fewer bands that differ most from each other, the one with the largest differences first.",
        extend("x-input" = "raster")
    )]
    Pca {
        #[serde(default = "default_components")]
        #[schemars(title = "Bands of the result", range(min = 1, max = 16))]
        components: u16,
    },
    #[schemars(
        title = "Groups of similar cells",
        description = "Sorts the cells into groups with similar values in all bands, numbered from 0. The numbers have no order.",
        extend("x-input" = "raster")
    )]
    Kmeans {
        #[serde(default = "default_clusters")]
        #[schemars(title = "Groups", range(min = 2, max = 50))]
        clusters: u16,
    },
    #[schemars(
        title = "Land cover from examples",
        description = "A map of classes, such as forest, water and fields, learned from places where you know the class. It reads all bands of an image, with a random forest. Give at least two classes, and about ten places of each in different parts of the image. The result says how often it was right on places it had not seen.",
        extend("x-input" = "raster")
    )]
    LandCover {
        #[schemars(
            title = "Examples and the column with their class",
            length(min = 2, max = 10000)
        )]
        examples: ClassShapes,
    },
    #[schemars(
        title = "Objects of an image",
        description = "Cuts an image into even areas such as fields and roofs, as polygons with the mean and spread of each band. With examples each object gets a class. Start with a difference of about a tenth of the range of the values.",
        extend("x-input" = "raster", "x-output" = "features")
    )]
    Objects {
        #[schemars(title = "Largest difference of a similar value", range(min = 0.000001))]
        range: f64,
        #[serde(default = "default_smallest_object")]
        #[schemars(title = "Smallest object", range(min = 1, max = 100000), extend("x-unit" = "cells"))]
        smallest: u32,
        #[serde(default = "default_mean_shift_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 10), extend("x-unit" = "cells"))]
        radius: u32,
        #[serde(default)]
        #[schemars(
            with = "ClassShapes",
            title = "Examples and the column with their class",
            length(min = 2, max = 10000)
        )]
        examples: Option<ClassShapes>,
    },
    #[schemars(
        title = "Accuracy of a class map",
        description = "Compares a map of classes with places where you know the class: error table, share that is right, kappa, and precision and recall of each class. Use places that were not examples for the map, since a map is right there more often than elsewhere.",
        extend("x-input" = "classes", "x-one-band" = true, "x-output" = "features")
    )]
    ClassAccuracy {
        #[schemars(
            title = "Check places and the column with their class",
            length(min = 1, max = 10000)
        )]
        checks: ClassShapes,
    },
    #[schemars(
        title = "Accuracy of a terrain model",
        description = "Compares the heights of a terrain model with points you measured, such as those of a survey with GPS. The report has the mean error, the root mean square error and the error that 95 % of the points stay within, and each point gets its own error. The heights of both have to be above the same level.",
        extend("x-input" = "elevation", "x-output" = "features")
    )]
    HeightAccuracy {
        #[schemars(
            title = "Survey points and the column with their height",
            length(min = 1, max = 10000)
        )]
        points: ValuedShapes,
        #[serde(default)]
        #[schemars(title = "Unit of the survey heights")]
        points_unit: HeightUnit,
    },
    #[schemars(
        title = "Remove small patches",
        description = "Gives each patch of one class that is smaller than the limit the class of its largest neighbour.",
        extend("x-input" = "classes", "x-one-band" = true)
    )]
    Sieve {
        #[serde(default = "default_smallest_patch")]
        #[schemars(title = "Smallest patch that stays", range(min = 2, max = 1000000), extend("x-unit" = "cells"))]
        threshold: u32,
        #[serde(default = "default_touching_cells")]
        #[schemars(title = "Cells of a patch touch at")]
        connectedness: TouchingCells,
    },
    #[schemars(
        title = "Most common class nearby",
        description = "Gives each cell the class that most cells around it have, which cleans a map of land cover. Two classes with as many cells give the lower number.",
        extend("x-input" = "classes", "x-one-band" = true)
    )]
    MostCommonClass {
        #[serde(default = "default_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 50), extend("x-unit" = "cells"))]
        radius: u32,
        #[serde(default)]
        #[schemars(title = "Shape")]
        shape: WindowShape,
    },
    #[schemars(
        title = "Distance to a class",
        description = "How far each cell is from the nearest cell with one of the listed values, in metres.",
        extend("x-input" = "classes", "x-metres" = true)
    )]
    Proximity {
        #[schemars(title = "Values to measure from", length(min = 1, max = 256))]
        values: Vec<CellValue>,
        #[serde(default)]
        #[schemars(with = "f64", title = "Longest distance, all when empty", range(min = 0.001), extend("x-unit" = "m"))]
        maximum_distance: Option<f64>,
    },
    #[schemars(
        title = "Runoff from land cover",
        description = "The part of a storm's rain that runs off, in mm, after the NRCS curve number method, and the curve number in a second band. It reads the classes of ESA WorldCover, or those of your own table. The soil group is one for the whole area.",
        extend("x-input" = "classes", "x-one-band" = true)
    )]
    CurveNumberRunoff {
        #[schemars(title = "Rain of the storm", range(min = 0.1, max = 2000.0), extend("x-unit" = "mm"))]
        storm_depth_mm: f64,
        #[schemars(title = "Soil group, A takes in the most water and D the least")]
        soil_group: SoilGroup,
        #[serde(default)]
        #[schemars(title = "Your own curve numbers", length(max = 256))]
        curve_numbers: Vec<ClassCurveNumbers>,
    },
    #[schemars(
        title = "Roughness from land cover",
        description = "Manning's roughness of each cell, for the runoff of a storm. It reads the classes of ESA WorldCover, or those of your own table.",
        extend("x-input" = "classes", "x-one-band" = true)
    )]
    ManningRoughness {
        #[serde(default)]
        #[schemars(title = "Your own roughnesses", length(max = 256))]
        roughnesses: Vec<ClassRoughness>,
    },
    #[schemars(
        title = "Outlines of classes",
        description = "One set of polygons for each class of the raster, with its value.",
        extend("x-input" = "classes", "x-output" = "features")
    )]
    Polygonize,
    #[schemars(
        title = "Patches of land cover",
        description = "How broken up a map of classes is. The map has each patch with its size, its shape and the distance to the nearest patch of its class. The report has the number and size of the patches, the length of their edges and the diversity, for the whole map and for each class. A map with too many corners to draw gives the report alone. Land cover with cells of 10 m has a map up to about 20 by 20 km.",
        extend("x-input" = "classes", "x-one-band" = true, "x-metres" = true, "x-output" = "features")
    )]
    Patches {
        #[serde(default = "default_touching_cells")]
        #[schemars(title = "Cells of a patch touch at")]
        connectedness: TouchingCells,
        #[serde(default)]
        #[schemars(title = "Smallest patch on the map, which leaves out corners. The report has all", range(min = 0.0, max = 1e12), extend("x-unit" = "m²"))]
        smallest_drawn_square_metres: f64,
    },
    #[schemars(
        title = "Breakup of forest",
        description = "How whole the forest is around each forest cell: 1 interior, 2 perforated by holes, 3 at an edge, 4 transitional, with 40 to 60 percent of forest around it, 5 a patch, with less than that, 6 undetermined. Other cells have no value. A larger radius finds less interior. Set a cell size in metres for a raster in degrees, or the window is higher than it is wide.",
        extend("x-input" = "classes", "x-one-band" = true)
    )]
    ForestFragmentation {
        #[schemars(
            title = "Classes that are forest, 10 for ESA WorldCover",
            length(min = 1, max = 256)
        )]
        forest_classes: Vec<CellValue>,
        #[serde(default = "default_forest_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 50), extend("x-unit" = "cells"))]
        radius: u32,
    },
    #[schemars(
        title = "Diversity of classes nearby",
        description = "How mixed the classes around each cell are. Shannon and Simpson are 0 for one class and grow with their number and with even shares. Pielou goes up to 1 for even shares, whatever the number, and is 0 for one class. Richness is the number of classes. Set a cell size in metres for a raster in degrees, or the window is higher than it is wide.",
        extend("x-input" = "classes", "x-one-band" = true)
    )]
    ClassDiversity {
        #[serde(default)]
        #[schemars(title = "Measure")]
        measure: DiversityMeasure,
        #[serde(default = "default_diversity_radius")]
        #[schemars(title = "Radius", range(min = 1, max = 50), extend("x-unit" = "cells"))]
        radius: u32,
        #[serde(default)]
        #[schemars(title = "Window")]
        shape: WindowShape,
    },
    #[schemars(
        title = "Change the coordinate system",
        description = "The raster in another coordinate system, with a cell size of your choice. For classes such as land cover take nearest or most common, which keep the codes.",
        extend("x-input" = "raster", "x-sets-cells" = true)
    )]
    Reproject {
        #[schemars(title = "EPSG code", range(min = 1, max = 999999))]
        epsg: u32,
        #[serde(default)]
        #[schemars(
            with = "f64",
            title = "Cell size, in the unit of the system",
            range(min = 0.000000001)
        )]
        cell_size: Option<f64>,
        #[serde(default)]
        #[schemars(title = "Resampling")]
        resampling: CellResampling,
    },
    #[schemars(
        title = "Combine two rasters",
        description = "Adds, subtracts, multiplies or divides two rasters cell by cell, or takes the lower or higher value. The result has the cells of the first raster where both have a value.",
        extend("x-input" = "raster")
    )]
    Combine {
        #[schemars(title = "Second raster", extend("x-values" = "raster"))]
        other: RasterId,
        #[schemars(title = "Operation")]
        op: BinaryOpConfig,
    },
    #[schemars(
        title = "Change between two surveys",
        description = "Heights of the later survey minus those of the earlier one, in metres, with the volumes of cut, fill and both together. The heights of both have to be above the same level.",
        extend("x-input" = "elevation", "x-metres" = true)
    )]
    HeightChange {
        #[schemars(title = "Earlier heights", extend("x-values" = "elevation"))]
        earlier: RasterId,
        #[serde(default)]
        #[schemars(title = "Error limit, a smaller change counts as none", range(min = 0.0, max = 1000.0), extend("x-unit" = "m"))]
        error_limit: f64,
        #[serde(default)]
        #[schemars(with = "HeightUnit", title = "Unit of the earlier heights")]
        earlier_unit: Option<HeightUnit>,
    },
    #[schemars(
        title = "Cut to an outline",
        description = "Keeps the cells whose middle is inside the polygons of a layer, such as a site or a parcel, and empties the others.",
        extend("x-input" = "raster")
    )]
    ClipToOutline {
        #[schemars(title = "Outline", length(min = 1, max = 1000))]
        outline: Outline,
    },
    #[schemars(
        title = "Bands of several rasters in one",
        description = "Puts the bands of other rasters behind those of the first, on its cells, so that band math works on all of them. b0 is the first band of the first raster.",
        extend("x-input" = "raster")
    )]
    StackBands {
        #[schemars(title = "Other rasters, in order", length(min = 1, max = 15), extend("x-values" = "raster"))]
        others: Vec<RasterId>,
    },
    #[schemars(
        title = "Suitability map",
        description = "How suitable each place is for something, from 0 to 1. Each raster gets a score from 0 to 1, and the scores are added up by their weights. The tables name a raster by its number: 0 is the first one, then the other rasters of numbers in the order you pick them, then the rasters of classes. A raster with several bands takes one number for each band. Messages write b1 for number 1. Type the weights, or compare the rasters in pairs and they are worked out. Ground that is ruled out has no score, however good the rest is.",
        extend("x-input" = "raster")
    )]
    Suitability(SuitabilityMap),
    #[schemars(
        title = "Best areas",
        description = "The best connected areas of a suitability map, or of any raster where more is better, as polygons. The one with the highest mean score is number 1, and each has its mean score and its size. Give the lowest score a cell may have, or the total area you need, and the limit that gives it is found. Where many cells have the same score, the areas can be larger than that total. Cells that touch only at a corner are not connected.",
        extend("x-input" = "raster", "x-one-band" = true, "x-metres" = true, "x-output" = "features")
    )]
    BestAreas {
        #[schemars(title = "Smallest area", range(min = 0.000001), extend("x-unit" = "m²"))]
        smallest_square_metres: f64,
        #[serde(default)]
        #[schemars(with = "f64", title = "Lowest score, or give the total")]
        lowest_score: Option<f64>,
        #[serde(default)]
        #[schemars(with = "f64", title = "Total area you need, or give the lowest score", range(min = 0.000001), extend("x-unit" = "m²"))]
        total_square_metres: Option<f64>,
    },
    #[schemars(
        title = "Join map sheets",
        description = "One raster from several that lie side by side, on the cells of the first. Where two overlap, the one named first is used.",
        extend("x-input" = "raster")
    )]
    Mosaic {
        #[schemars(title = "Other rasters", length(min = 1, max = 15), extend("x-values" = "raster"))]
        others: Vec<RasterId>,
    },
    #[schemars(
        title = "Shapes to raster",
        description = "Writes a number of each area, line or point of a layer into the cells it covers, on the cells of the raster. Cells without a shape are empty.",
        extend("x-input" = "raster")
    )]
    Rasterize {
        #[schemars(title = "Layer and column", length(min = 1, max = 10000))]
        features: ValuedShapes,
    },
    #[schemars(
        title = "Heights from contour lines",
        description = "A terrain model from the contour lines of a plan, and from measured heights of single points if there are any. How high a hilltop rises above its last line is a guess from the slope around it, so add its height as a point if you know it. The raster gives the place and the cell size, not the heights, so any map of the site will do.",
        extend("x-input" = "raster", "x-metres" = true)
    )]
    HeightsFromContours {
        #[schemars(
            title = "Contour lines and the column with their height",
            length(min = 1, max = 10000)
        )]
        contours: ValuedShapes,
        #[serde(default)]
        #[schemars(
            with = "ValuedShapes",
            title = "Points with a height, such as hilltops",
            length(min = 1, max = 10000)
        )]
        spot_heights: Option<ValuedShapes>,
        #[serde(default)]
        #[schemars(title = "Unit of the heights")]
        height_unit: HeightUnit,
    },
    #[schemars(
        title = "Statistics for each class",
        description = "The mean, lowest, highest, sum and spread of the raster for each class of another one, such as the mean slope of each land cover. The map shows the one you choose.",
        extend("x-input" = "raster", "x-one-band" = true)
    )]
    ClassStatistics {
        #[schemars(title = "Raster of classes", extend("x-values" = "classes"))]
        classes: RasterId,
        #[serde(default)]
        #[schemars(title = "On the map")]
        statistic: ClassStatistic,
    },
    #[schemars(
        title = "Sharpen a colour image",
        description = "Gives a colour satellite image the detail of its finer black and white band. The first raster is the black and white band, and both have the same coordinate system.",
        extend("x-input" = "raster", "x-one-band" = true, "x-sets-cells" = true)
    )]
    Pansharpen {
        #[schemars(title = "Colour image", extend("x-values" = "raster"))]
        colours: RasterId,
    },
    #[schemars(
        title = "Even out mountain light",
        description = "Removes the bright and dark sides of mountains from a satellite image before land cover is mapped. Not for an image that is corrected for the terrain already, such as Sentinel-2 L2A. Slopes the sun does not reach have no value.",
        extend("x-input" = "raster")
    )]
    TopographicCorrection {
        #[schemars(title = "Heights", extend("x-values" = "elevation"))]
        dem: RasterId,
        #[schemars(title = "Height of the sun, from the data of the scene", range(min = 5.0, max = 90.0), extend("x-unit" = "°"))]
        sun_height: f64,
        #[schemars(title = "Direction of the sun, from north", range(min = 0.0, max = 360.0), extend("x-unit" = "°"))]
        sun_direction: f64,
        #[serde(default)]
        #[schemars(with = "HeightUnit", title = "Unit of the heights")]
        height_unit: Option<HeightUnit>,
    },
}

fn default_azimuth() -> f64 {
    315.0
}

fn default_altitude() -> f64 {
    45.0
}

fn default_statistic() -> WindowStatistic {
    WindowStatistic::Mean
}

fn default_radius() -> u32 {
    1
}

fn default_forest_radius() -> u32 {
    // riitters and others 2000 take 9 x 9 cells
    4
}

fn default_diversity_radius() -> u32 {
    5
}

fn default_flatness() -> f64 {
    // r.geomorphon's flat
    1.0
}

fn default_eye_height() -> f64 {
    2.0
}

fn default_year() -> u16 {
    2026
}

fn default_month() -> u8 {
    6
}

fn default_day() -> u8 {
    21
}

fn default_first_of_year() -> u8 {
    1
}

fn default_last_month() -> u8 {
    12
}

fn default_last_day() -> u8 {
    31
}

fn default_roughness() -> f64 {
    0.03
}

fn default_snap_metres() -> f64 {
    100.0
}

fn default_centre_weight() -> f32 {
    1.0
}

fn default_speckle_filter() -> SpeckleFilter {
    SpeckleFilter::Lee
}

fn default_speckle_radius() -> u32 {
    2
}

fn default_looks() -> f64 {
    1.0
}

fn default_frost_falloff() -> f64 {
    // the deramp of otb's Despeckle
    0.1
}

fn default_mean_shift_radius() -> u32 {
    5
}

fn default_bins() -> u16 {
    8
}

fn default_texture_radius() -> u32 {
    2
}

fn default_offset() -> i32 {
    1
}

fn default_components() -> u16 {
    1
}

fn default_clusters() -> u16 {
    5
}

fn default_smallest_object() -> u32 {
    // the minsize of otb's LargeScaleMeanShift
    50
}

fn default_smallest_patch() -> u32 {
    10
}

fn default_touching_cells() -> TouchingCells {
    TouchingCells::Sides
}

// ops that read the whole raster once before they compute
#[derive(Debug, Clone, Copy)]
pub(super) enum TrainedOp {
    PrincipalComponents { components: usize },
    KMeans { clusters: usize },
    TopographicCorrection { sun: SunPosition, image_bands: u16 },
}

#[derive(Debug, Clone)]
pub(super) enum OpAfterReading {
    Trained(TrainedOp),
    ClassStatistics(ClassStatistic),
    Groundwater(Box<GroundwaterOp>),
}

impl OpAfterReading {
    pub(super) fn result(&self) -> RasterOpResult {
        let (is_categorical, bands) = match self {
            OpAfterReading::Trained(TrainedOp::PrincipalComponents { components }) => {
                (false, *components as u16)
            }
            OpAfterReading::Trained(TrainedOp::KMeans { .. }) => (true, 1),
            OpAfterReading::Trained(TrainedOp::TopographicCorrection { image_bands, .. }) => {
                (false, *image_bands)
            }
            OpAfterReading::ClassStatistics(_) => (false, 1),
            OpAfterReading::Groundwater(op) => (false, op.result_bands()),
        };
        RasterOpResult::Raster {
            is_categorical,
            bands,
        }
    }
}

pub(super) enum ChainOp {
    Layer(Box<OpConfig>),
    Trained(TrainedOp),
    FromExamples(ExamplesOp),
    ByThreshold(ThresholdOp),
    Graph(GraphOp),
    GraphThen {
        graph_op: GraphOp,
        then: OpAfterReading,
    },
}

impl PublishedOp {
    pub(super) fn chain_op(self, raster_bands: u16) -> ChainOp {
        let listed = |values: Vec<CellValue>| values.iter().map(|listed| listed.value).collect();
        ChainOp::Layer(Box::new(match self {
            PublishedOp::Slope { unit } => OpConfig::Slope { unit },
            PublishedOp::Aspect => OpConfig::Aspect,
            PublishedOp::Hillshade { azimuth, altitude } => {
                OpConfig::Hillshade { azimuth, altitude }
            }
            PublishedOp::Tri { algorithm } => OpConfig::Ruggedness { algorithm },
            PublishedOp::Tpi => OpConfig::TopographicPosition,
            PublishedOp::Roughness => OpConfig::Roughness,
            PublishedOp::ProfileCurvature { distance_metres } => {
                OpConfig::ProfileCurvature { distance_metres }
            }
            PublishedOp::TangentialCurvature { distance_metres } => {
                OpConfig::TangentialCurvature { distance_metres }
            }
            PublishedOp::ValleyFlatness => OpConfig::ValleyFlatness,
            PublishedOp::Geomorphon {
                search_metres,
                flatness_degrees,
            } => OpConfig::Geomorphon {
                search_metres,
                flatness_degrees,
            },
            PublishedOp::SlopePosition {
                distance_metres,
                flatness_degrees,
            } => OpConfig::SlopePosition {
                distance_metres,
                flatness_degrees,
            },
            PublishedOp::LargestDeviation {
                smallest_distance_metres,
                largest_distance_metres,
            } => OpConfig::LargestDeviation {
                smallest_distance_metres,
                largest_distance_metres,
            },
            PublishedOp::HeightPercentile { distance_metres } => {
                OpConfig::HeightPercentile { distance_metres }
            }
            PublishedOp::Viewshed {
                observer,
                height,
                radius,
            } => OpConfig::Viewshed {
                observer,
                height,
                radius,
            },
            PublishedOp::SolarEnergy {
                year,
                month,
                day,
                output,
                linke_turbidity,
                albedo,
            } => OpConfig::SolarEnergy {
                date: format!("{year:04}-{month:02}-{day:02}"),
                linke_turbidity,
                albedo,
                output,
            },
            PublishedOp::SolarEnergyOfPeriod {
                first_year,
                first_month,
                first_day,
                last_year,
                last_month,
                last_day,
                linke_turbidity,
                albedo,
            } => OpConfig::SolarEnergyOfPeriod {
                first_date: format!("{first_year:04}-{first_month:02}-{first_day:02}"),
                last_date: format!("{last_year:04}-{last_month:02}-{last_day:02}"),
                linke_turbidity,
                albedo,
            },
            PublishedOp::HorizonReport {
                point,
                year,
                month,
                day,
            } => OpConfig::HorizonReport {
                point,
                date: format!("{year:04}-{month:02}-{day:02}"),
            },
            PublishedOp::FlowDirection { depressions } => OpConfig::FlowDirection { depressions },
            PublishedOp::FlowAccumulation {
                depressions,
                partition,
            } => OpConfig::FlowAccumulation {
                depressions,
                partition,
            },
            PublishedOp::RemoveDepressions { method } => {
                return ChainOp::Graph(GraphOp::RemoveDepressions { method });
            }
            PublishedOp::SmoothTerrain {
                strength,
                largest_change_metres,
            } => OpConfig::SmoothTerrain {
                strength,
                largest_change_metres,
            },
            PublishedOp::BlockedCrossings {
                roads,
                streams,
                road_width_metres,
                least_dam_metres,
            } => {
                return ChainOp::Graph(GraphOp::BlockedCrossings {
                    roads,
                    streams,
                    road_width_metres,
                    least_dam_metres,
                });
            }
            PublishedOp::CarveLines {
                lines,
                least_width_metres,
                extra_depth_metres,
            } => {
                return ChainOp::Graph(GraphOp::CarveLines {
                    lines,
                    least_width_metres,
                    extra_depth_metres,
                });
            }
            PublishedOp::RaiseWalls {
                lines,
                top_metres,
                top_measured_from,
                least_width_metres,
            } => {
                return ChainOp::Graph(GraphOp::RaiseWalls {
                    lines,
                    least_width_metres,
                    top_metres,
                    top_measured_from,
                });
            }
            PublishedOp::Watershed { depressions } => OpConfig::Watershed { depressions },
            PublishedOp::StreamLines { threshold } => OpConfig::StreamLines { threshold },
            PublishedOp::StreamBasins { threshold } => OpConfig::StreamBasins { threshold },
            PublishedOp::RaindropPath { start, ends_at } => {
                OpConfig::RaindropPath { start, ends_at }
            }
            PublishedOp::BasinReport {
                outlet,
                snap_metres,
                threshold,
                storm_depth_mm,
                curve_number,
            } => OpConfig::BasinReport {
                outlet,
                snap_metres,
                threshold,
                storm_depth_mm,
                curve_number,
            },
            PublishedOp::BestAreas {
                smallest_square_metres,
                lowest_score,
                total_square_metres,
            } => OpConfig::BestAreas {
                smallest_square_metres,
                lowest_score,
                total_square_metres,
            },
            PublishedOp::WaterHollows {
                smallest_cubic_metres,
            } => OpConfig::WaterHollows {
                smallest_cubic_metres,
            },
            PublishedOp::HollowDepth {
                smallest_cubic_metres,
            } => OpConfig::HollowDepth {
                smallest_cubic_metres,
            },
            PublishedOp::CurveNumberRunoff {
                storm_depth_mm,
                soil_group,
                curve_numbers,
            } => OpConfig::CurveNumberRunoff {
                storm_depth_mm,
                curve_numbers: land_cover::curve_numbers(&curve_numbers, soil_group),
            },
            PublishedOp::ManningRoughness { roughnesses } => OpConfig::ClassValues {
                values: land_cover::roughnesses(&roughnesses),
            },
            PublishedOp::StreamOrder {
                depressions,
                threshold,
            } => OpConfig::StreamOrder {
                depressions,
                threshold,
            },
            PublishedOp::HeightAboveDrainage { threshold } => {
                OpConfig::HeightAboveDrainage { threshold }
            }
            PublishedOp::FloodDepth {
                water_level,
                starting_points,
            } => OpConfig::FloodDepth {
                water_level,
                starting_points,
            },
            PublishedOp::Runoff {
                rainfall_mm_per_hour,
                infiltration_mm_per_hour,
                duration_minutes,
                roughness,
            } => OpConfig::Runoff {
                rainfall_mm_per_hour,
                infiltration_mm_per_hour,
                duration_minutes,
                roughness,
            },
            PublishedOp::GroundwaterLevel(settings) => {
                return GroundwaterOp::from(settings).chain_op();
            }
            PublishedOp::GroundwaterPollution(settings) => {
                return GroundwaterOp::from(settings).chain_op();
            }
            PublishedOp::LsFactor {
                longest_slope_metres,
            } => OpConfig::LsFactor {
                longest_slope_metres,
            },
            PublishedOp::WetnessIndex => OpConfig::WetnessIndex,
            PublishedOp::LandslideRain {
                soil_depth_metres,
                soil_kilograms_per_cubic_metre,
                friction_angle_degrees,
                cohesion_kilopascals,
                conductivity_metres_per_day,
            } => OpConfig::LandslideRain {
                soil_depth_metres,
                soil_kilograms_per_cubic_metre,
                friction_angle_degrees,
                cohesion_kilopascals,
                conductivity_metres_per_day,
            },
            PublishedOp::Contours { interval, base } => OpConfig::Contours { interval, base },
            PublishedOp::WalkingTime { starts } => OpConfig::WalkingTime { starts },
            PublishedOp::WalkingPath {
                starts,
                destination,
            } => OpConfig::LeastCostPath {
                starts,
                destination,
                minimize: TravelCostConfig::WalkingTime,
            },
            PublishedOp::CumulativeCost { starts } => OpConfig::CumulativeCost { starts },
            PublishedOp::LeastCostPath {
                starts,
                destination,
            } => OpConfig::LeastCostPath {
                starts,
                destination,
                minimize: TravelCostConfig::Cost,
            },
            PublishedOp::FireSpreadRate { fuel, conditions } => {
                return ChainOp::Graph(GraphOp::Fire {
                    fuel,
                    conditions,
                    result: FireResult::SpreadRate,
                });
            }
            PublishedOp::FireArrivalTime {
                fuel,
                start,
                hours,
                conditions,
            } => {
                return ChainOp::Graph(GraphOp::Fire {
                    fuel,
                    conditions,
                    result: FireResult::ArrivalTime { start, hours },
                });
            }
            PublishedOp::FirePath {
                fuel,
                start,
                destination,
                conditions,
            } => {
                return ChainOp::Graph(GraphOp::Fire {
                    fuel,
                    conditions,
                    result: FireResult::Path { start, destination },
                });
            }
            PublishedOp::Focal { op, radius, shape } => {
                return ChainOp::Graph(GraphOp::Focal {
                    statistic: op.into(),
                    radius,
                    shape,
                });
            }
            PublishedOp::MostCommonClass { radius, shape } => {
                return ChainOp::Graph(GraphOp::Focal {
                    statistic: FocalOp::Majority,
                    radius,
                    shape,
                });
            }
            PublishedOp::ClassDiversity {
                measure,
                radius,
                shape,
            } => {
                return ChainOp::Graph(GraphOp::Focal {
                    statistic: measure.into(),
                    radius,
                    shape,
                });
            }
            PublishedOp::ForestFragmentation {
                forest_classes,
                radius,
            } => OpConfig::ForestFragmentation {
                forest_classes: listed(forest_classes),
                radius,
            },
            PublishedOp::Convolve {
                north_west,
                north,
                north_east,
                west,
                centre,
                east,
                south_west,
                south,
                south_east,
            } => OpConfig::Convolve {
                kernel: [
                    [north_west, north, north_east],
                    [west, centre, east],
                    [south_west, south, south_east],
                ],
                scales: vec![1.0; usize::from(raster_bands)],
                offsets: vec![0.0; usize::from(raster_bands)],
            },
            PublishedOp::Despeckle {
                filter,
                radius,
                looks,
            } => OpConfig::Despeckle(match filter {
                SpeckleFilter::Lee => DespeckleConfig::Lee { radius, looks },
                SpeckleFilter::Kuan => DespeckleConfig::Kuan { radius, looks },
                SpeckleFilter::GammaMap => DespeckleConfig::GammaMap { radius, looks },
            }),
            PublishedOp::DespeckleFrost { radius, falloff } => {
                OpConfig::Despeckle(DespeckleConfig::Frost {
                    radius,
                    deramp: falloff,
                })
            }
            PublishedOp::MeanShift { radius, range } => OpConfig::MeanShift { radius, range },
            PublishedOp::Texture {
                min,
                max,
                bins,
                radius,
                offset_columns,
                offset_rows,
            } => OpConfig::Texture {
                min,
                max,
                bins,
                radius,
                offset: [offset_columns, offset_rows],
            },
            PublishedOp::FillNodata {
                maximum_distance,
                smoothing_iterations,
            } => OpConfig::FillNodata {
                maximum_distance,
                smoothing_iterations,
            },
            // only png tiles use the range of a bandmath
            PublishedOp::Bandmath { expr } => OpConfig::Bandmath {
                expr,
                min: 0.0,
                max: 1.0,
            },
            PublishedOp::TasseledCap { reflectance } => OpConfig::TasseledCap { reflectance },
            PublishedOp::PlantWaterUse { year, month, day } => OpConfig::PlantWaterUse {
                date: format!("{year:04}-{month:02}-{day:02}"),
                weather: WeatherBands::Every,
            },
            PublishedOp::PlantWaterFromTemperatures { year, month, day } => {
                OpConfig::PlantWaterUse {
                    date: format!("{year:04}-{month:02}-{day:02}"),
                    weather: WeatherBands::Temperatures,
                }
            }
            PublishedOp::WaterMap(settings) => {
                return ChainOp::ByThreshold(ThresholdOp::WaterMap(settings));
            }
            PublishedOp::WaterAreas(settings) => {
                return ChainOp::ByThreshold(ThresholdOp::WaterAreas(settings));
            }
            PublishedOp::AutomaticThreshold => {
                return ChainOp::ByThreshold(ThresholdOp::LowAndHigh);
            }
            PublishedOp::Trend { dates } => OpConfig::Trend { dates },
            PublishedOp::ApplyConstant { op, constant } => OpConfig::Unary {
                op: match op {
                    ConstantOp::Add => UnaryOpConfig::Add(constant),
                    ConstantOp::Multiply => UnaryOpConfig::Multiply(constant),
                },
            },
            PublishedOp::ApplyFunction { function } => OpConfig::Unary {
                op: match function {
                    CellFunction::Sqrt => UnaryOpConfig::Sqrt,
                    CellFunction::Abs => UnaryOpConfig::Abs,
                    CellFunction::Log => UnaryOpConfig::Log,
                },
            },
            PublishedOp::Cast { dtype, nodata } => OpConfig::Cast {
                dtype: dtype.name().to_string(),
                nodata,
            },
            PublishedOp::Mask { band, valid_values } => OpConfig::Mask {
                band,
                valid_values: listed(valid_values),
            },
            PublishedOp::Reclassify { classes } => OpConfig::Reclassify { classes },
            PublishedOp::Pca { components } => {
                return ChainOp::Trained(TrainedOp::PrincipalComponents {
                    components: usize::from(components),
                });
            }
            PublishedOp::Kmeans { clusters } => {
                return ChainOp::Trained(TrainedOp::KMeans {
                    clusters: usize::from(clusters),
                });
            }
            PublishedOp::LandCover { examples } => {
                return ChainOp::FromExamples(ExamplesOp::LandCover { examples });
            }
            PublishedOp::ClassAccuracy { checks } => {
                return ChainOp::FromExamples(ExamplesOp::ClassAccuracy { checks });
            }
            PublishedOp::HeightAccuracy {
                points,
                points_unit,
            } => {
                return ChainOp::FromExamples(ExamplesOp::HeightAccuracy {
                    points,
                    points_unit,
                });
            }
            PublishedOp::Objects {
                range,
                smallest,
                radius,
                examples,
            } => {
                return ChainOp::FromExamples(ExamplesOp::Objects {
                    range,
                    smallest,
                    radius,
                    examples,
                });
            }
            PublishedOp::Sieve {
                threshold,
                connectedness,
            } => OpConfig::Sieve {
                threshold,
                connectedness: connectedness.into(),
            },
            PublishedOp::Proximity {
                values,
                maximum_distance,
            } => OpConfig::Proximity {
                values: listed(values),
                distance_units: DistanceUnitsConfig::Georeferenced,
                maximum_distance,
                nodata: f64::NAN,
                use_input_nodata: true,
                fixed_buffer_value: None,
            },
            PublishedOp::Polygonize => OpConfig::Polygonize,
            PublishedOp::Patches {
                connectedness,
                smallest_drawn_square_metres,
            } => OpConfig::Patches {
                connectedness: connectedness.into(),
                smallest_drawn_square_metres,
            },
            PublishedOp::Reproject { .. } => return ChainOp::Graph(GraphOp::WorkGridOnly),
            PublishedOp::Combine { other, op } => {
                return ChainOp::Graph(GraphOp::Combine { other, op });
            }
            PublishedOp::HeightChange {
                earlier,
                error_limit,
                earlier_unit,
            } => {
                return ChainOp::Graph(GraphOp::HeightChange {
                    earlier,
                    earlier_unit,
                    error_limit,
                });
            }
            PublishedOp::ClipToOutline { outline } => {
                return ChainOp::Graph(GraphOp::ClipToOutline { outline });
            }
            PublishedOp::StackBands { others } => {
                return ChainOp::Graph(GraphOp::StackBands { others });
            }
            PublishedOp::Suitability(map) => {
                return ChainOp::Graph(GraphOp::Suitability(Box::new(map)));
            }
            PublishedOp::Mosaic { others } => {
                return ChainOp::Graph(GraphOp::Mosaic { others });
            }
            PublishedOp::Rasterize { features } => {
                return ChainOp::Graph(GraphOp::Rasterize { features });
            }
            PublishedOp::HeightsFromContours {
                contours,
                spot_heights,
                height_unit,
            } => {
                return ChainOp::Graph(GraphOp::HeightsFromContours {
                    contours,
                    spot_heights,
                    height_unit,
                });
            }
            PublishedOp::ClassStatistics { classes, statistic } => {
                return ChainOp::GraphThen {
                    graph_op: GraphOp::WithClasses { classes },
                    then: OpAfterReading::ClassStatistics(statistic),
                };
            }
            PublishedOp::Pansharpen { colours } => {
                return ChainOp::Graph(GraphOp::Pansharpen { colours });
            }
            PublishedOp::TopographicCorrection {
                dem,
                sun_height,
                sun_direction,
                height_unit,
            } => {
                let sun = SunPosition {
                    zenith_degrees: 90.0 - sun_height,
                    azimuth_degrees: sun_direction,
                };
                return ChainOp::GraphThen {
                    graph_op: GraphOp::WithSunIncidence {
                        dem,
                        height_unit,
                        sun,
                    },
                    then: OpAfterReading::Trained(TrainedOp::TopographicCorrection {
                        sun,
                        image_bands: raster_bands,
                    }),
                };
            }
        }))
    }

    // the number format an op reads, when it does not read every one
    pub(super) fn format_read(&self, stored: Dtype) -> Option<NumberFormat> {
        let is_float = matches!(stored, Dtype::F32 | Dtype::F64);
        match self {
            PublishedOp::Sieve { .. } | PublishedOp::Proximity { .. } if is_float => {
                Some(NumberFormat::I32)
            }
            PublishedOp::FillNodata { .. } if !is_float => Some(NumberFormat::F32),
            PublishedOp::Mask { .. }
            | PublishedOp::ClipToOutline { .. }
            | PublishedOp::Patches { .. }
            | PublishedOp::ForestFragmentation { .. }
            | PublishedOp::ClassDiversity { .. }
                if !stored.marks_absent_cells() =>
            {
                Some(NumberFormat::F64)
            }
            _ => None,
        }
    }

    pub(super) fn class_name(&self, value: f64) -> Option<&'static str> {
        let names: &[(f64, &'static str)] = match self {
            PublishedOp::Viewshed { .. } => &[(0.0, "hidden"), (1.0, "visible")],
            PublishedOp::WaterMap(_) => &[(0.0, "land"), (1.0, "water")],
            PublishedOp::AutomaticThreshold => &[(0.0, "low"), (1.0, "high")],
            PublishedOp::Geomorphon { .. } => &[
                (1.0, "flat"),
                (2.0, "peak"),
                (3.0, "ridge"),
                (4.0, "shoulder"),
                (5.0, "spur"),
                (6.0, "slope"),
                (7.0, "hollow"),
                (8.0, "footslope"),
                (9.0, "valley"),
                (10.0, "pit"),
            ],
            PublishedOp::SlopePosition { .. } => &[
                (1.0, "ridge"),
                (2.0, "upper slope"),
                (3.0, "middle slope"),
                (4.0, "flat"),
                (5.0, "lower slope"),
                (6.0, "valley"),
            ],
            PublishedOp::ForestFragmentation { .. } => &[
                (1.0, "interior"),
                (2.0, "perforated"),
                (3.0, "edge"),
                (4.0, "transitional"),
                (5.0, "patch"),
                (6.0, "undetermined"),
            ],
            PublishedOp::FlowDirection { .. } => &[
                (0.0, "out of the area"),
                (1.0, "east"),
                (2.0, "south-east"),
                (4.0, "south"),
                (8.0, "south-west"),
                (16.0, "west"),
                (32.0, "north-west"),
                (64.0, "north"),
                (128.0, "north-east"),
            ],
            _ => &[],
        };
        let (_, name) = names.iter().find(|(class, _)| *class == value)?;
        Some(name)
    }

    pub(super) fn shown_bands(&self) -> Option<ShownBands> {
        match self {
            PublishedOp::Trend { .. } => Some(ShownBands::of_a_trend()),
            PublishedOp::LandslideRain { .. } => Some(ShownBands {
                band_names: vec![
                    "Rain that starts a slide, in mm a day",
                    "State: 1 slides even when dry, 2 slides in rain, 3 never slides",
                ],
                first_band_drawn_as: FirstBandDrawnAs::Values,
            }),
            PublishedOp::LargestDeviation { .. } => Some(ShownBands {
                band_names: vec!["Height against the surroundings", "Distance in metres"],
                first_band_drawn_as: FirstBandDrawnAs::FallAndRise,
            }),
            PublishedOp::TasseledCap { .. } => Some(ShownBands::of_the_tasseled_cap()),
            _ => None,
        }
    }

    pub(super) fn bands_needed(&self) -> Option<u16> {
        // the order of the bands is in the description
        match self {
            PublishedOp::TasseledCap { .. } | PublishedOp::PlantWaterUse { .. } => Some(6),
            PublishedOp::PlantWaterFromTemperatures { .. } => Some(2),
            _ => None,
        }
    }

    // its result has the codes of the raster it reads
    pub(super) fn keeps_classes(&self) -> bool {
        matches!(
            self,
            PublishedOp::Sieve { .. }
                | PublishedOp::MostCommonClass { .. }
                | PublishedOp::Polygonize
                | PublishedOp::Patches { .. }
                | PublishedOp::Reproject { .. }
        )
    }

    pub(super) fn transparent_class(&self) -> Option<f64> {
        matches!(
            self,
            PublishedOp::Viewshed { .. } | PublishedOp::WaterMap(_)
        )
        .then_some(0.0)
    }

    // for an op that computes its whole area at once
    pub(super) fn bands_of_region(&self) -> Option<u16> {
        match self {
            PublishedOp::Runoff { .. } => Some(3),
            PublishedOp::LandslideRain { .. } => Some(2),
            PublishedOp::WaterMap(settings) | PublishedOp::WaterAreas(settings) => {
                settings.removes_specks().then_some(1)
            }
            PublishedOp::Viewshed { .. }
            | PublishedOp::SolarEnergy { .. }
            | PublishedOp::SolarEnergyOfPeriod { .. }
            | PublishedOp::FlowDirection { .. }
            | PublishedOp::FlowAccumulation { .. }
            | PublishedOp::Watershed { .. }
            | PublishedOp::RemoveDepressions { .. }
            | PublishedOp::CarveLines { .. }
            | PublishedOp::RaiseWalls { .. }
            | PublishedOp::BlockedCrossings { .. }
            | PublishedOp::StreamOrder { .. }
            | PublishedOp::BasinReport { .. }
            | PublishedOp::StreamLines { .. }
            | PublishedOp::StreamBasins { .. }
            | PublishedOp::RaindropPath { .. }
            | PublishedOp::BestAreas { .. }
            | PublishedOp::WaterHollows { .. }
            | PublishedOp::HollowDepth { .. }
            | PublishedOp::HorizonReport { .. }
            | PublishedOp::HeightAboveDrainage { .. }
            | PublishedOp::FloodDepth { .. }
            | PublishedOp::LsFactor { .. }
            | PublishedOp::WetnessIndex
            | PublishedOp::ValleyFlatness
            | PublishedOp::WalkingTime { .. }
            | PublishedOp::WalkingPath { .. }
            | PublishedOp::CumulativeCost { .. }
            | PublishedOp::LeastCostPath { .. }
            | PublishedOp::FireArrivalTime { .. }
            | PublishedOp::FirePath { .. }
            | PublishedOp::HeightsFromContours { .. }
            | PublishedOp::Sieve { .. }
            | PublishedOp::Proximity { .. } => Some(1),
            _ => None,
        }
    }
}

pub fn published_ops() -> Vec<Value> {
    entries_of::<PublishedOp>()
}

pub(super) fn entries_of<Ops: JsonSchema>() -> Vec<Value> {
    let generator = SchemaSettings::draft2020_12()
        .with(|settings| settings.inline_subschemas = true)
        .into_generator();
    let mut schema = generator.into_root_schema_for::<Ops>().to_value();
    let Value::Array(variants) = schema["oneOf"].take() else {
        unreachable!("schemars writes a tagged enum as oneOf")
    };
    variants
        .into_iter()
        // an op without x-input stays private
        .filter(|variant| variant["x-input"].is_string())
        .map(|mut variant| {
            let mut settings: Map<String, Value> =
                serde_json::from_value(variant["properties"].take())
                    .expect("schemars writes properties as an object");
            let kind = settings
                .shift_remove("kind")
                .expect("every variant has the kind tag")["const"]
                .take();
            for setting in settings.values_mut() {
                // schemars writes the default of an absent option as null
                if let Value::Object(setting) = setting
                    && setting.get("default") == Some(&Value::Null)
                {
                    setting.remove("default");
                }
            }
            let required: Vec<&Value> = variant["required"]
                .as_array()
                .expect("every variant requires its kind")
                .iter()
                .filter(|name| *name != "kind")
                .collect();
            let output = match &variant["x-output"] {
                Value::Null => "raster",
                _ => "features",
            };
            json!({
                "kind": kind,
                "title": variant["title"],
                "description": variant["description"],
                "x-input": variant["x-input"],
                "x-one-band": variant["x-one-band"] == true || variant["x-input"] != "raster",
                "x-metres": variant["x-metres"] == true,
                "x-output": output,
                "x-sets-cells": variant["x-sets-cells"] == true,
                "properties": settings,
                "required": required,
            })
        })
        .collect()
}

pub fn works_on_single_cells(op: &Value) -> bool {
    const KINDS: [&str; 26] = [
        "apply_constant",
        "apply_function",
        "automatic_threshold",
        "bandmath",
        "cast",
        "class_accuracy",
        "class_statistics",
        "clip_to_outline",
        "combine",
        "curve_number_runoff",
        "height_change",
        "kmeans",
        "land_cover",
        "manning_roughness",
        "mask",
        "mosaic",
        "pca",
        "plant_water_from_temperatures",
        "plant_water_use",
        "rasterize",
        "reclassify",
        "stack_bands",
        "suitability",
        "tasseled_cap",
        "topographic_correction",
        "trend",
    ];
    op["kind"]
        .as_str()
        .is_some_and(|kind| KINDS.contains(&kind))
}

pub(super) fn check_limits(name: &str, value: &Value, limits: &Value) -> Result<(), String> {
    let (size, lowest, highest, unit) = match value {
        Value::Number(number) => (number.as_f64(), "minimum", "maximum", ""),
        Value::String(text) => (
            Some(text.chars().count() as f64),
            "minLength",
            "maxLength",
            " characters",
        ),
        Value::Array(entries) => {
            for entry in entries {
                check_limits(name, entry, &limits["items"])?;
            }
            (
                Some(entries.len() as f64),
                "minItems",
                "maxItems",
                " entries",
            )
        }
        Value::Object(fields) => {
            for (field, value) in fields {
                check_limits(field, value, &limits["properties"][field])?;
            }
            return Ok(());
        }
        Value::Null | Value::Bool(_) => return Ok(()),
    };
    let Some(size) = size else {
        return Err(format!("{name} is not a number this server can read"));
    };
    if let Some(lowest) = limits[lowest].as_f64()
        && size < lowest
    {
        return Err(format!("{name} is {size}{unit}, the least is {lowest}"));
    }
    if let Some(highest) = limits[highest].as_f64()
        && size > highest
    {
        return Err(format!("{name} is {size}{unit}, the most is {highest}"));
    }
    Ok(())
}

pub(super) fn published_op(settings: &Value) -> Result<Value, String> {
    let kind = settings["kind"]
        .as_str()
        .ok_or("the op has no kind, such as {\"kind\": \"slope\"}")?;
    let mut published = published_ops();
    match published.iter().position(|entry| entry["kind"] == kind) {
        Some(index) => Ok(published.swap_remove(index)),
        None => {
            let kinds: Vec<&str> = published
                .iter()
                .filter_map(|e| e["kind"].as_str())
                .collect();
            Err(format!(
                "no op is named {kind}, the ops are {}",
                kinds.join(", ")
            ))
        }
    }
}

pub(super) fn value_kind_of_values(values: &Value) -> ValueKind {
    match values == "classes" {
        true => ValueKind::Categorical,
        false => ValueKind::Continuous,
    }
}

fn value_kind_read(op: &Value, entry: &Value) -> ValueKind {
    // overviews of codes have averages of them
    let keeps_codes = op["kind"] == "reproject"
        && ["nearest", "most_common"].contains(&op["resampling"].as_str().unwrap_or_default());
    match keeps_codes {
        true => ValueKind::Categorical,
        false => value_kind_of_values(&entry["x-input"]),
    }
}

// the kind of values a source of the op's raster has to be opened with
pub fn value_kind_of_input(op: &Value) -> Result<ValueKind, String> {
    published_op(op).map(|entry| value_kind_read(op, &entry))
}

pub(super) struct ReadOp {
    pub(super) op: PublishedOp,
    pub(super) reads_elevation: bool,
    pub(super) value_kind: ValueKind,
    pub(super) reads_one_band: bool,
    pub(super) measures_ground: bool,
    pub(super) sets_cells: bool,
}

pub(super) fn read_op(settings: &Value) -> Result<ReadOp, String> {
    let entry = published_op(settings)?;
    let kind = settings["kind"].as_str().expect("published_op reads it");
    // serde accepts unknown fields on the unit variants of a tagged enum
    let unknown = settings.as_object().and_then(|fields| {
        fields
            .keys()
            .find(|name| *name != "kind" && entry["properties"].get(name.as_str()).is_none())
    });
    if let Some(unknown) = unknown {
        return Err(format!("{kind} has no setting {unknown}"));
    }
    check_limits(kind, settings, &entry).map_err(|reason| format!("{kind}: {reason}"))?;
    let op: PublishedOp =
        serde_json::from_value(settings.clone()).map_err(|error| format!("{kind}: {error}"))?;
    if let PublishedOp::Reclassify { classes } = &op
        && let Some(empty) = classes.iter().find(|class| class.min >= class.max)
    {
        return Err(format!(
            "reclassify: no value is in the class from {} to {}",
            empty.min, empty.max
        ));
    }
    Ok(ReadOp {
        op,
        reads_elevation: entry["x-input"] == "elevation",
        value_kind: value_kind_read(settings, &entry),
        reads_one_band: entry["x-one-band"] == true,
        measures_ground: entry["x-metres"] == true,
        sets_cells: entry["x-sets-cells"] == true,
    })
}
