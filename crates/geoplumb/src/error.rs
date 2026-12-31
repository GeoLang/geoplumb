use terrano_core::SampleFormat;

use crate::caps::{CapsSet, gdal_type_name};
use crate::graph::NodeId;
use crate::window::TimeInterval;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("negotiation failed between node {upstream:?} and node {downstream:?}: {detail}")]
    EmptyLink {
        upstream: NodeId,
        downstream: NodeId,
        detail: String,
    },
    #[error("link between {upstream:?} and {downstream:?} cannot fixate: {remaining:?}")]
    Unfixable {
        upstream: NodeId,
        downstream: NodeId,
        remaining: CapsSet,
    },
    #[error("{0}")]
    InvalidGraph(String),
    #[error("source read failed: {0}")]
    Source(String),
    #[error("classifier: {0}")]
    Classifier(String),
    #[error("labels: {0}")]
    Labels(String),
    #[error("pca: {0}")]
    PrincipalComponents(String),
    #[error("topographic_correction: {0}")]
    TopographicCorrection(String),
    #[error("sun angles: {0}")]
    SunPosition(String),
    #[error("kmeans: {0}")]
    KMeans(String),
    #[error("plant water use: {0}")]
    Weather(String),
    #[error("tasseled cap: {0}")]
    Reflectance(String),
    #[error("threshold: {0}")]
    Threshold(String),
    #[error("segmentation: {0}")]
    Segmentation(String),
    #[error("more than {most} segments before small ones are merged, take a wider range")]
    TooManySegments { most: u32 },
    #[error("write failed: {0}")]
    Write(String),
    #[error("compute failed at node {node:?}: {detail}")]
    Compute { node: NodeId, detail: String },
    #[error("reprojection failed: {0}")]
    Projection(String),
    #[error("crs: {0}")]
    Crs(String),
    #[error("expression: {0}")]
    Expression(String),
    #[error("trend: {0}")]
    Trend(String),
    #[error("chunk kind mismatch: expected {0}")]
    Kind(&'static str),
    #[error("gpu: {0}")]
    Gpu(String),
    #[error(
        "node {node:?} carries a transparency mask and no nodata, which this output cannot hold, so name a nodata for the source"
    )]
    MaskedPull { node: NodeId },
    #[error(
        "node {node:?}: {} bands are only read, cut to a window, translated band by band and exported, with every cell unchanged, and no other step takes them",
        gdal_type_name(*.format)
    )]
    CopyOnlyBands { node: NodeId, format: SampleFormat },
    #[error("pull covers {tiles} tiles, over the {cap} cap")]
    PullTooLarge { tiles: i128, cap: i128 },
    #[error(
        "region is {pixels} pixels at {resolution} per pixel, over the {cap} pixel cap, the finest resolution that fits is {finest_resolution}"
    )]
    RegionTooLarge {
        pixels: u64,
        cap: u64,
        resolution: f64,
        finest_resolution: f64,
    },
    #[error(
        "flood depth starting point {x}, {y} is {}, not below the water level {water_level}",
        ground.map_or("on nodata".into(), |ground| format!("on ground at {ground}"))
    )]
    DryStartingPoint {
        x: f64,
        y: f64,
        ground: Option<f64>,
        water_level: f64,
    },
    #[error(
        "{setting} = {search_metres} is over {cap} cells at this resolution, the longest search that fits is {longest_search_metres} m"
    )]
    SearchTooLong {
        setting: &'static str,
        search_metres: f64,
        cap: u32,
        longest_search_metres: f64,
    },
    #[error(
        "a gapfill composite fills the holes of one utc date, and {} covers more than one",
        time.to_stac_datetime()
    )]
    SeveralDates { time: TimeInterval },
    #[error(
        "runoff duration_minutes = {duration_minutes} is too long for a map tile of this region at {cell_metres} m per cell, the longest storm that fits is {longest} minutes. geoplumb run has no such limit",
        longest = (.longest_duration_minutes * 10.0).floor() / 10.0
    )]
    RunoffTooLong {
        duration_minutes: f64,
        cell_metres: f64,
        longest_duration_minutes: f64,
    },
    #[error(
        "the solar energy of a period takes too long for a map tile of a region of {cells} cells, the most is {most}. geoplumb run has no such limit"
    )]
    SolarPeriodTooLarge { cells: u64, most: u64 },
    #[error("groundwater: {0}")]
    Groundwater(String),
    #[error("least cost search: {0}")]
    LeastCostInput(String),
    #[error("best areas: {0}")]
    NoBestAreas(String),
    #[error("fire: {0}")]
    FireInput(String),
    #[error("basin: {0}")]
    NoStreamAtOutlet(String),
    #[error("{0}")]
    StreamInput(String),
    #[error(
        "the outlines of the {hollows} hollows have {points} points, and {most} is the most: {}choose a larger cell size or a smaller area",
        fitting_cubic_metres.map_or(String::new(), |volume| format!("raise the smallest hollow that counts to {volume} m³, or "))
    )]
    TooManyHollows {
        hollows: usize,
        points: f64,
        most: f64,
        fitting_cubic_metres: Option<f64>,
    },
    #[error("horizon: {0}")]
    NoHorizon(String),
    #[error(
        "the outlines of the patches have more than {most} points, which is the most for a map: take a smaller area or larger cells, or draw only larger patches"
    )]
    TooManyPatchPoints { most: f64 },
    #[error(
        "the raster has {found} patches, and the most is {most}: remove small ones with sieve first, or take a smaller area or larger cells"
    )]
    TooManyPatches { found: usize, most: usize },
    #[error("raise walls: {0}")]
    NoWallAboveGround(String),
    #[error(transparent)]
    Terrano(#[from] terrano_core::Error),
}

impl From<geoplumb_filegdb::Error> for Error {
    fn from(error: geoplumb_filegdb::Error) -> Error {
        Error::Source(error.to_string())
    }
}

pub type Result<T> = core::result::Result<T, Error>;
