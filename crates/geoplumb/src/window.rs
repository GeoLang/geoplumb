//! window requests, the resolution ladder, and chunk snapping.
//! a pull names a bbox and a target resolution. the engine snaps it to a
//! node's grid: a power-of-two resolution ladder over the node's base
//! resolution, tiled from the grid origin, so cache keys stay discrete.

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bbox {
    pub min_x: f64,
    pub min_y: f64,
    pub max_x: f64,
    pub max_y: f64,
}

impl Bbox {
    pub fn new(min_x: f64, min_y: f64, max_x: f64, max_y: f64) -> Self {
        Bbox {
            min_x,
            min_y,
            max_x,
            max_y,
        }
    }

    pub fn width(&self) -> f64 {
        self.max_x - self.min_x
    }

    pub fn height(&self) -> f64 {
        self.max_y - self.min_y
    }

    pub fn union(&self, other: &Bbox) -> Bbox {
        Bbox {
            min_x: self.min_x.min(other.min_x),
            min_y: self.min_y.min(other.min_y),
            max_x: self.max_x.max(other.max_x),
            max_y: self.max_y.max(other.max_y),
        }
    }

    pub fn expand(&self, margin: f64) -> Bbox {
        Bbox {
            min_x: self.min_x - margin,
            min_y: self.min_y - margin,
            max_x: self.max_x + margin,
            max_y: self.max_y + margin,
        }
    }

    pub fn intersection(&self, other: &Bbox) -> Option<Bbox> {
        let out = Bbox {
            min_x: self.min_x.max(other.min_x),
            min_y: self.min_y.max(other.min_y),
            max_x: self.max_x.min(other.max_x),
            max_y: self.max_y.min(other.max_y),
        };
        (out.width() > 0.0 && out.height() > 0.0).then_some(out)
    }

    pub(crate) fn clamped_to(&self, bounds: &Bbox, cell_size: f64) -> Bbox {
        // windows off the bounds become one cell at their edge, which has no data for them
        Bbox {
            min_x: self.min_x.clamp(bounds.min_x, bounds.max_x - cell_size),
            min_y: self.min_y.clamp(bounds.min_y, bounds.max_y - cell_size),
            max_x: self.max_x.clamp(bounds.min_x + cell_size, bounds.max_x),
            max_y: self.max_y.clamp(bounds.min_y + cell_size, bounds.max_y),
        }
    }

    pub fn intersects(&self, other: &Bbox) -> bool {
        self.min_x < other.max_x
            && other.min_x < self.max_x
            && self.min_y < other.max_y
            && other.min_y < self.max_y
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DirtyArea {
    Bbox(Bbox),
    All,
}

impl DirtyArea {
    pub fn union(&self, other: &DirtyArea) -> DirtyArea {
        match (self, other) {
            (DirtyArea::Bbox(a), DirtyArea::Bbox(b)) => DirtyArea::Bbox(a.union(b)),
            (DirtyArea::All, _) | (_, DirtyArea::All) => DirtyArea::All,
        }
    }

    pub fn intersects(&self, bbox: &Bbox) -> bool {
        match self {
            DirtyArea::Bbox(area) => area.intersects(bbox),
            DirtyArea::All => true,
        }
    }
}

/// half-open utc instant range in epoch milliseconds: `start_ms` is in,
/// `end_ms` is out. the engine core holds only numbers, rfc 3339 parsing
/// and formatting live with the source that speaks it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TimeInterval {
    pub start_ms: i64,
    pub end_ms: i64,
}

impl TimeInterval {
    pub fn new(start_ms: i64, end_ms: i64) -> TimeInterval {
        TimeInterval { start_ms, end_ms }
    }
}

/// a pull: give me this window at this ground resolution, optionally at
/// this instant
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WindowReq {
    pub bbox: Bbox,
    pub resolution: f64,
    /// `None` leaves a time-varying source on its own configured
    /// interval, `Some` overrides it for this pull
    pub time: Option<TimeInterval>,
}

impl WindowReq {
    /// the same pull over another window: how a `plan` rewrites its
    /// upstream request, so the pull's time rides along untouched
    pub fn with_window(&self, bbox: Bbox, resolution: f64) -> WindowReq {
        WindowReq {
            bbox,
            resolution,
            time: self.time,
        }
    }

    pub fn with_time(&self, time: Option<TimeInterval>) -> WindowReq {
        WindowReq { time, ..*self }
    }
}

/// a node's native pixel grid, anchor of its resolution ladder.
/// y grows downward from the origin, the raster convention
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GridSpec {
    pub origin_x: f64,
    pub origin_y: f64,
    pub base_resolution: f64,
    pub chunk_px: u32,
    pub chunk_px_halving_levels: u8,
}

/// cache-addressable unit: ladder level plus tile indices in the node
/// grid, plus the pull time at nodes whose data varies with it
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkKey {
    pub level: i8,
    pub ix: i64,
    pub iy: i64,
    /// `None` at a node nothing upstream resolves per pull time, so a
    /// time-invariant graph keeps one entry per tile however many
    /// instants are pulled
    pub time: Option<TimeInterval>,
}

impl ChunkKey {
    pub fn at_time(&self, time: Option<TimeInterval>) -> ChunkKey {
        ChunkKey { time, ..*self }
    }
}

pub const MAX_LEVEL: i8 = 31;
pub const MIN_LEVEL: i8 = -31;

impl GridSpec {
    pub fn resolution_at(&self, level: i8) -> f64 {
        self.base_resolution * 2f64.powi(i32::from(level))
    }

    /// finest level whose resolution is coarse enough to be sampled from,
    /// yet not coarser than the request: the finest level >= requested
    /// quality is level floor(log2(req/base)), clamped to the ladder
    pub fn snap_level(&self, resolution: f64) -> i8 {
        self.snap_level_below_base(resolution).max(0)
    }

    pub fn snap_level_below_base(&self, resolution: f64) -> i8 {
        let ratio = resolution / self.base_resolution;
        // pixel sizes reach here an ulp under a level's, as size * columns / columns, and read that level
        (ratio.log2() + 1e-9)
            .floor()
            .clamp(f64::from(MIN_LEVEL), f64::from(MAX_LEVEL)) as i8
    }

    pub fn chunk_ground_size(&self, level: i8) -> f64 {
        let halvings = i32::from(level).clamp(0, i32::from(self.chunk_px_halving_levels));
        let chunk_px = self.chunk_px.div_ceil(1 << halvings);
        self.resolution_at(level) * f64::from(chunk_px)
    }

    pub fn chunk_bbox(&self, key: ChunkKey) -> Bbox {
        let size = self.chunk_ground_size(key.level);
        Bbox {
            min_x: self.origin_x + key.ix as f64 * size,
            max_x: self.origin_x + (key.ix + 1) as f64 * size,
            max_y: self.origin_y - key.iy as f64 * size,
            min_y: self.origin_y - (key.iy + 1) as f64 * size,
        }
    }

    /// tile index bounds covering the bbox at a level, inclusive
    pub(crate) fn tile_range(&self, bbox: &Bbox, level: i8) -> (i64, i64, i64, i64) {
        let size = self.chunk_ground_size(level);
        let eps = size * 1e-9;
        let ix0 = ((bbox.min_x - self.origin_x + eps) / size).floor() as i64;
        let ix1 = ((bbox.max_x - self.origin_x - eps) / size).floor() as i64;
        let iy0 = ((self.origin_y - bbox.max_y + eps) / size).floor() as i64;
        let iy1 = ((self.origin_y - bbox.min_y - eps) / size).floor() as i64;
        (ix0, ix1, iy0, iy1)
    }

    /// chunk keys covering the bbox at the given level, row-major, at the
    /// source's own time. the engine stamps the pull time onto them
    pub fn cover(&self, bbox: &Bbox, level: i8) -> Vec<ChunkKey> {
        let (ix0, ix1, iy0, iy1) = self.tile_range(bbox, level);
        let mut keys = Vec::new();
        for iy in iy0..=iy1 {
            for ix in ix0..=ix1 {
                keys.push(ChunkKey {
                    level,
                    ix,
                    iy,
                    time: None,
                });
            }
        }
        keys
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_resolution_an_ulp_finer_than_a_level_reads_that_level() {
        let grid = GridSpec {
            origin_x: 0.0,
            origin_y: 0.0,
            base_resolution: 1.5767769268541043,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        };
        let finer = |resolution: f64| f64::from_bits(resolution.to_bits() - 1);
        assert_eq!(grid.snap_level_below_base(finer(grid.base_resolution)), 0);
        assert_eq!(grid.snap_level_below_base(finer(grid.resolution_at(2))), 2);
        assert_eq!(grid.snap_level_below_base(grid.base_resolution * 0.75), -1);
    }
}
