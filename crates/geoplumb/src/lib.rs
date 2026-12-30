//! geoplumb: a pull-based geospatial compute pipeline.
//!
//! build a dag of sources and transforms, negotiate caps once with the
//! solver, then pull windows: a demand (bbox + resolution) flows sink to
//! source, each element rewriting it (halo, inverse projection), and
//! chunks flow back, cached and coalesced per node. batch is a full-extent
//! pull, live is invalidation plus re-pull. see DESIGN.md

pub mod accuracy;
pub mod bands;
pub mod caps;
pub mod chunk;
pub mod classifier;
#[cfg(feature = "cuda")]
pub mod cuda;
pub mod element;
pub mod elements;
pub mod encode;
pub mod engine;
pub mod error;
pub mod export;
mod forest;
#[cfg(feature = "wgpu")]
pub mod gpu;
pub mod graph;
pub mod kmeans;
pub mod labels;
pub mod pca;
pub mod random;
pub mod resample;
pub mod segmentation;
pub mod solver;
mod spill;
pub mod tile;
pub mod topographic_correction;
pub mod training;
pub mod two_groups;
pub mod window;
pub mod zonal;

pub use bands::RasterBands;
pub use caps::{Caps, CapsSet, Constraint, Crs};
pub use chunk::{Chunk, PointChunk, RasterChunk, TensorChunk, VectorChunk, VectorFeature};
pub use element::{Adapter, Fanin, InputArea, Source, StoredCells, Transform};
pub use engine::{Engine, Invalidation, materialize};
pub use error::{Error, Result};
pub use graph::{Graph, NodeId};
pub use window::{Bbox, DirtyArea, TimeInterval, WindowReq};
pub use zonal::{
    FeatureStatistics, PixelStatistics, Statistic, window_statistics, window_time_series,
    zonal_statistics, zonal_time_series,
};
