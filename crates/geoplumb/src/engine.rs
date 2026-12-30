//! the pull runtime. one map per engine serves as both cache and coalescing
//! table: a chunk is Ready (cached) or Pending (in flight), so concurrent
//! pulls of one chunk share a single computation. a cancelled computer's
//! guard removes its Pending entry and wakes waiters, one of which takes
//! over, so cancellation never wedges a chunk

use std::borrow::Cow;
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use futures::future::BoxFuture;
use futures::{StreamExt, TryStreamExt};
use terrano_core::TypedBand;
use tokio::sync::{broadcast, oneshot};

use crate::bands::{PixelOffset, RasterBands, absent_band, mosaicked};
use crate::caps::{Caps, Domain, Dtype, TensorCaps};
#[cfg(any(feature = "wgpu", feature = "cuda"))]
use crate::chunk::WindowCopy;
use crate::chunk::{
    Chunk, PointChunk, RasterChunk, TensorChunk, TensorData, VectorChunk, VectorFeature,
    clip_geometry, tile_contains,
};
use crate::element::{BatchSource, Fanin, FaninInput, InputArea, Source, Transform};
use crate::error::{Error, Result};
use crate::graph::{Graph, Node, NodeId};
use crate::solver;
use crate::spill::{self, SpillStore, StoredChunk};
use crate::window::{Bbox, ChunkKey, DirtyArea, GridSpec, MAX_LEVEL, TimeInterval, WindowReq};

/// generous per-pull bound: a million 256 px tiles is far past what
/// assembly could hold in memory anyway
const MAX_TILES_PER_PULL: i128 = 1 << 20;

// terrano's fill_sinks, flow_direction and flow_accumulation peak near this many bytes per pixel and band
const REGION_BYTES_PER_PIXEL: u64 = 60;

enum RtElem {
    Source(Arc<dyn Source>),
    Transform {
        parent: usize,
        element: Arc<dyn Transform>,
    },
    Fanin {
        parents: Vec<usize>,
        element: Arc<dyn Fanin>,
    },
}

struct RtNode {
    elem: RtElem,
    caps: Caps,
    /// this node or anything upstream of it resolves data per pull time,
    /// so its chunks are cached per time
    time_varying: bool,
    survives_restart: bool,
    region: Option<Bbox>,
    palette: Option<Vec<[u16; 3]>>,
    area: InputArea,
    levels_below_base: bool,
    advised_read: AtomicBool,
}

#[derive(Clone, Copy, PartialEq)]
enum PullPurpose {
    Tile,
    Export,
}

#[derive(Debug, Clone, Copy)]
pub struct Invalidation {
    pub node: NodeId,
    pub area: DirtyArea,
}

enum Entry {
    Ready {
        chunk: Arc<Chunk>,
        bytes: usize,
        last_used: u64,
        /// a copy of this chunk sits in the spill store, so memory
        /// eviction demotes to `Spilled` instead of dropping
        spilled: bool,
        domain: Domain,
    },
    /// on disk only, reloaded through the pending machinery on a hit
    Spilled { bytes: usize, last_used: u64 },
    Pending {
        pending_id: u64,
        waiters: Vec<oneshot::Sender<Arc<Chunk>>>,
    },
}

#[derive(Default)]
struct CacheState {
    entries: HashMap<(usize, ChunkKey), Entry>,
    bytes: usize,
    disk_bytes: usize,
    gpu_bytes: usize,
    tick: u64,
    last_pending_id: u64,
}

impl CacheState {
    fn insert_pending(&mut self, key: (usize, ChunkKey)) -> u64 {
        self.last_pending_id += 1;
        self.entries.insert(
            key,
            Entry::Pending {
                pending_id: self.last_pending_id,
                waiters: Vec::new(),
            },
        );
        self.last_pending_id
    }
}

struct SpillState {
    store: SpillStore,
    budget_bytes: usize,
}

struct ChunkCache {
    state: Mutex<CacheState>,
    budget_bytes: usize,
    gpu_budget_bytes: Option<usize>,
    spill: Option<SpillState>,
}

pub struct Engine {
    nodes: Vec<RtNode>,
    topo: Vec<usize>,
    cache: Arc<ChunkCache>,
    events: broadcast::Sender<Invalidation>,
}

impl Engine {
    /// solve the graph (splicing reprojects onto crs-mismatched edges),
    /// configure every transform with its fixated caps, and derive each
    /// node's grid from its source up. spliced nodes sit after their
    /// consumers in index order, so construction walks the topo order
    pub fn new(graph: Graph, budget_bytes: usize) -> Result<Engine> {
        let mut graph = graph;
        let gpu_budget_bytes = graph.gpu_budget_bytes;
        let caps = solver::solve(&mut graph)?;
        let topo = graph.topo_order();
        let mut boxes: Vec<Option<Node>> = graph.nodes.into_iter().map(Some).collect();
        let mut nodes: Vec<Option<RtNode>> = (0..boxes.len()).map(|_| None).collect();
        for &i in &topo {
            let built = |p: usize| -> &RtNode { nodes[p].as_ref().expect("parents built first") };
            let (elem, mut area) = match boxes[i].take().expect("topo visits each node once") {
                Node::Source(s) => {
                    let area = InputArea {
                        grid: s.grid(),
                        extent: s.extent(),
                        data_bounds: s.data_bounds(),
                    };
                    (RtElem::Source(s), area)
                }
                Node::Transform {
                    parent,
                    mut element,
                } => {
                    let input = built(parent.0);
                    element.configure(&caps[parent.0], input.area, &caps[i])?;
                    let (grid, extent) =
                        element.output_grid(&input.area.grid, input.area.extent)?;
                    let area = InputArea {
                        grid,
                        extent,
                        data_bounds: input.area.data_bounds.and(extent),
                    };
                    (
                        RtElem::Transform {
                            parent: parent.0,
                            element: Arc::from(element),
                        },
                        area,
                    )
                }
                Node::Fanin {
                    parents,
                    mut element,
                } => {
                    let inputs: Vec<FaninInput> = parents
                        .iter()
                        .map(|p| FaninInput {
                            caps: caps[p.0].clone(),
                            area: built(p.0).area,
                        })
                        .collect();
                    element.configure(&inputs, &caps[i])?;
                    let grids: Vec<GridSpec> = inputs.iter().map(|input| input.area.grid).collect();
                    let extent = element.output_extent(&inputs);
                    let all_bounded = inputs.iter().all(|input| input.area.data_bounds.is_some());
                    let area = InputArea {
                        grid: element.output_grid(&grids),
                        extent,
                        data_bounds: extent.filter(|_| all_bounded),
                    };
                    (
                        RtElem::Fanin {
                            parents: parents.iter().map(|p| p.0).collect(),
                            element: Arc::from(element),
                        },
                        area,
                    )
                }
            };
            if area.grid.chunk_px != caps[i].chunk_px() {
                area.grid.chunk_px = caps[i].chunk_px();
                area.grid.chunk_px_halving_levels = 0;
            }
            let up = |p: usize| nodes[p].as_ref().expect("parents built first").time_varying;
            let time_varying = match &elem {
                RtElem::Source(s) => s.time_varying(),
                RtElem::Transform { parent, element } => element.time_varying() || up(*parent),
                RtElem::Fanin { parents, element } => {
                    element.time_varying() || parents.iter().copied().any(up)
                }
            };
            let parent_survives = |p: usize| {
                let parent = nodes[p].as_ref().expect("parents built first");
                parent.survives_restart
            };
            let survives_restart = !time_varying
                && match &elem {
                    RtElem::Source(s) => s.identity_names_data_version(),
                    RtElem::Transform { parent, .. } => parent_survives(*parent),
                    RtElem::Fanin { parents, .. } => parents.iter().copied().all(parent_survives),
                };
            let region = match &elem {
                RtElem::Transform { element, .. } => element.region(),
                RtElem::Source(_) | RtElem::Fanin { .. } => None,
            };
            let parent_palette =
                |p: usize| &nodes[p].as_ref().expect("parents built first").palette;
            let palette = match &elem {
                RtElem::Source(s) => s.palette(),
                RtElem::Transform { parent, element }
                    if element.constraint().passes_dtypes_through() =>
                {
                    parent_palette(*parent).clone()
                }
                RtElem::Fanin { parents, element }
                    if element.constraint().passes_dtypes_through() =>
                {
                    let first = parent_palette(parents[0]);
                    let shared = parents.iter().all(|p| parent_palette(*p) == first);
                    first.clone().filter(|_| shared)
                }
                RtElem::Transform { .. } | RtElem::Fanin { .. } => None,
            };
            // a raster warp samples its source at each output pixel, so it can compute finer than its base resolution as gdal2tiles does
            let levels_below_base = match &elem {
                RtElem::Transform { parent, .. } => {
                    matches!(caps[i], Caps::Raster(_)) && caps[i].crs() != caps[*parent].crs()
                }
                RtElem::Source(_) | RtElem::Fanin { .. } => false,
            };
            nodes[i] = Some(RtNode {
                elem,
                caps: caps[i].clone(),
                time_varying,
                survives_restart,
                region,
                palette,
                area,
                levels_below_base,
                advised_read: AtomicBool::new(false),
            });
        }
        let (events, _) = broadcast::channel(64);
        Ok(Engine {
            nodes: nodes.into_iter().map(|n| n.expect("all built")).collect(),
            topo,
            cache: Arc::new(ChunkCache {
                state: Mutex::new(CacheState::default()),
                budget_bytes,
                gpu_budget_bytes,
                spill: None,
            }),
            events,
        })
    }

    /// like `new`, with evicted chunks demoted to a disk tier instead of
    /// dropped. the tier is the subdir of `dir` named by the graph
    /// identity, it persists after the engine and the next engine over the
    /// same graph reuses its files. files of time-varying nodes and of
    /// nodes over a source whose identity names no data version are deleted
    /// at open instead, their chunks can go stale
    pub fn with_disk_cache(
        graph: Graph,
        budget_bytes: usize,
        dir: impl AsRef<std::path::Path>,
        disk_budget_bytes: usize,
    ) -> Result<Engine> {
        spill::running_build()?;
        let mut engine = Engine::new(graph, budget_bytes)?;
        let store_dir = dir
            .as_ref()
            .join(format!("geoplumb-{:016x}", engine.graph_identity()));
        let (store, stored) = SpillStore::open(store_dir)?;
        Arc::get_mut(&mut engine.cache)
            .expect("a new engine's cache has no other owner")
            .spill = Some(SpillState {
            store,
            budget_bytes: disk_budget_bytes,
        });
        engine.restore_spilled(stored, disk_budget_bytes);
        Ok(engine)
    }

    /// hash of every node's index, kind, parents, element identity and
    /// fixated caps, after the solve so spliced adapters count
    pub fn graph_identity(&self) -> u64 {
        let mut canonical = String::new();
        for &i in &self.topo {
            let node = &self.nodes[i];
            let (kind, parents, identity) = match &node.elem {
                RtElem::Source(s) => ("source", Vec::new(), s.identity()),
                RtElem::Transform { parent, element } => {
                    ("transform", vec![*parent], element.identity())
                }
                RtElem::Fanin { parents, element } => {
                    ("fanin", parents.clone(), element.identity())
                }
            };
            for line in [
                i.to_string(),
                kind.to_string(),
                format!("{parents:?}"),
                identity,
                format!("{:?}", node.caps),
            ] {
                canonical.push_str(&line);
                canonical.push('\n');
            }
        }
        spill::fnv1a(canonical.as_bytes())
    }

    /// turns the files a reopened store holds into spilled entries, newest
    /// first up to the disk budget. the rest, and every file of a node that
    /// does not survive a restart, is deleted
    fn restore_spilled(&self, mut stored: Vec<StoredChunk>, disk_budget_bytes: usize) {
        stored.sort_by_key(|c| Reverse(c.modified));
        let mut state = self.cache.state.lock().unwrap();
        let mut deletions = Vec::new();
        let mut over_budget = false;
        for c in stored {
            let trusted = self
                .nodes
                .get(c.node)
                .is_some_and(|n| n.survives_restart && c.key.time.is_none());
            over_budget =
                over_budget || (trusted && state.disk_bytes + c.bytes > disk_budget_bytes);
            if !trusted || over_budget {
                deletions.push((c.node, c.key));
                continue;
            }
            state.disk_bytes += c.bytes;
            state.entries.insert(
                (c.node, c.key),
                Entry::Spilled {
                    bytes: c.bytes,
                    last_used: 0,
                },
            );
        }
        drop(state);
        self.cache.delete_spill_files(&deletions);
    }

    pub fn caps(&self, node: NodeId) -> &Caps {
        &self.nodes[node.0].caps
    }

    pub fn grid(&self, node: NodeId) -> &GridSpec {
        &self.nodes[node.0].area.grid
    }

    pub fn extent(&self, node: NodeId) -> Option<Bbox> {
        self.nodes[node.0].area.extent
    }

    pub fn data_bounds(&self, node: NodeId) -> Option<Bbox> {
        self.nodes[node.0].area.data_bounds
    }

    pub fn planned_inputs(&self, node: NodeId, out: &WindowReq) -> Result<Vec<WindowReq>> {
        match &self.nodes[node.0].elem {
            RtElem::Source(_) => Ok(Vec::new()),
            RtElem::Transform { element, .. } => element.plan_windows(out),
            RtElem::Fanin { parents, element } => {
                Ok((0..parents.len()).map(|k| element.plan(out, k)).collect())
            }
        }
    }

    pub fn palette(&self, node: NodeId) -> Option<&[[u16; 3]]> {
        self.nodes[node.0].palette.as_deref()
    }

    pub fn time_varying(&self, node: NodeId) -> bool {
        self.nodes[node.0].time_varying
    }

    pub fn survives_restart(&self, node: NodeId) -> bool {
        self.nodes[node.0].survives_restart
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn system_bytes(&self) -> usize {
        self.cache.state.lock().unwrap().bytes
    }

    pub fn gpu_bytes(&self) -> usize {
        self.cache.state.lock().unwrap().gpu_bytes
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Invalidation> {
        self.events.subscribe()
    }

    /// pull a window from a node: snap to the node's ladder, pull the
    /// covering chunks concurrently, mosaic, crop to the aligned window
    pub async fn pull(&self, node: NodeId, req: WindowReq) -> Result<Chunk> {
        if let Caps::Raster(caps) = &self.nodes[node.0].caps {
            if caps.masked {
                return Err(Error::MaskedPull { node });
            }
            if let Some(copy_only) = caps.dtypes.copy_only() {
                return Err(Error::CopyOnlyBands {
                    node,
                    format: copy_only.format(),
                });
            }
        }
        self.pull_assembled(node.0, req, PullPurpose::Export).await
    }

    pub async fn pull_for_tile(&self, node: NodeId, req: WindowReq) -> Result<Chunk> {
        self.pull_assembled(node.0, req, PullPurpose::Tile).await
    }

    pub async fn pull_as_stored(&self, node: NodeId, req: WindowReq) -> Result<Chunk> {
        self.pull_assembled(node.0, req, PullPurpose::Export).await
    }

    fn coarsest_cached_level(&self, node: usize) -> i8 {
        let state = self.cache.state.lock().unwrap();
        state
            .entries
            .keys()
            .filter(|(idx, _)| *idx == node)
            .map(|(_, k)| k.level)
            .max()
            .unwrap_or(0)
    }

    pub async fn refresh_sources(&self) -> Result<()> {
        for (index, node) in self.nodes.iter().enumerate() {
            let RtElem::Source(source) = &node.elem else {
                continue;
            };
            if let Some(changed) = source.refresh().await? {
                self.invalidate(NodeId(index), changed);
            }
        }
        Ok(())
    }

    /// declare a window of a node dirty: drop overlapping cache entries at
    /// the node and its descendants, publish one event per affected node
    pub fn invalidate(&self, node: NodeId, bbox: Bbox) {
        let mut dirty: Vec<Option<DirtyArea>> = vec![None; self.nodes.len()];
        dirty[node.0] = Some(DirtyArea::Bbox(bbox));
        for &j in &self.topo {
            let n = &self.nodes[j];
            let from_parents: Vec<DirtyArea> = match &n.elem {
                RtElem::Source(_) => Vec::new(),
                RtElem::Transform { parent, .. } => dirty[*parent].into_iter().collect(),
                RtElem::Fanin { parents, .. } => parents.iter().filter_map(|p| dirty[*p]).collect(),
            };
            if !from_parents.is_empty() {
                // spread at the coarsest cached level so a coarse chunk's
                // wider halo is still covered
                let res = n.area.grid.resolution_at(self.coarsest_cached_level(j));
                for d in from_parents {
                    let spread = match (&n.elem, d) {
                        (_, DirtyArea::All) => DirtyArea::All,
                        (RtElem::Source(_), _) => unreachable!("sources have no parents"),
                        (RtElem::Transform { element, .. }, DirtyArea::Bbox(d)) => {
                            element.spread(&d, res)
                        }
                        (RtElem::Fanin { element, .. }, DirtyArea::Bbox(d)) => {
                            DirtyArea::Bbox(element.spread(&d, res))
                        }
                    };
                    dirty[j] = Some(match dirty[j] {
                        None => spread,
                        Some(prev) => prev.union(&spread),
                    });
                }
            }
            let Some(mut d) = dirty[j] else { continue };
            if let Some(region) = n.region {
                let region = align_region(&n.area.grid, &region, self.coarsest_cached_level(j));
                if !d.intersects(&region) {
                    dirty[j] = None;
                    continue;
                }
                d = DirtyArea::Bbox(region);
                dirty[j] = Some(d);
            }
            let grid = n.area.grid;
            let region_node = n.region.is_some();
            let mut state = self.cache.state.lock().unwrap();
            let mut freed = 0usize;
            let mut freed_disk = 0usize;
            let mut freed_gpu = 0usize;
            let mut deletions = Vec::new();
            state.entries.retain(|(n_idx, key), entry| {
                if *n_idx != j {
                    return true;
                }
                let keep = !region_node && !d.intersects(&grid.chunk_bbox(*key));
                if !keep {
                    match entry {
                        Entry::Ready {
                            bytes,
                            spilled,
                            domain,
                            ..
                        } => {
                            match cache_budget(*domain) {
                                CacheBudget::System => freed += *bytes,
                                CacheBudget::Gpu => freed_gpu += *bytes,
                            }
                            if *spilled {
                                deletions.push((*n_idx, *key));
                            }
                        }
                        Entry::Spilled { bytes, .. } => {
                            freed_disk += *bytes;
                            deletions.push((*n_idx, *key));
                        }
                        Entry::Pending { .. } => {}
                    }
                }
                keep
            });
            state_bytes_sub(&mut state.bytes, freed);
            state_bytes_sub(&mut state.disk_bytes, freed_disk);
            state_bytes_sub(&mut state.gpu_bytes, freed_gpu);
            drop(state);
            self.cache.delete_spill_files(&deletions);
            let _ = self.events.send(Invalidation {
                node: NodeId(j),
                area: d,
            });
        }
    }

    // the least cache a region op of that many cells runs with
    pub fn region_bytes(cells: f64, bands: u16) -> f64 {
        cells * f64::from(bands) * REGION_BYTES_PER_PIXEL as f64
    }

    fn check_region_size(&self, node: usize, region: &Bbox, level: i8) -> Result<()> {
        let grid = self.nodes[node].area.grid;
        let bands = match &self.nodes[node].caps {
            Caps::Raster(raster) => raster.bands,
            Caps::Tensor(tensor) => tensor.channels,
            Caps::PointCloud(_) | Caps::Vector(_) => 1,
        };
        let cap = self.cache.budget_bytes as u64 / (REGION_BYTES_PER_PIXEL * u64::from(bands));
        let pixels_at = |level: i8| {
            let window = align_region(&grid, region, level);
            let res = grid.resolution_at(level);
            ((window.width() / res).round() * (window.height() / res).round()) as u64
        };
        let pixels = pixels_at(level);
        if pixels <= cap {
            return Ok(());
        }
        let finest_resolution = (level + 1..=MAX_LEVEL)
            .find(|coarser| pixels_at(*coarser) <= cap)
            .map_or(f64::INFINITY, |coarser| grid.resolution_at(coarser));
        Err(Error::RegionTooLarge {
            pixels,
            cap,
            resolution: grid.resolution_at(level),
            finest_resolution,
        })
    }

    fn pull_assembled<'a>(
        &'a self,
        node: usize,
        req: WindowReq,
        purpose: PullPurpose,
    ) -> BoxFuture<'a, Result<Chunk>> {
        Box::pin(async move {
            let grid = self.nodes[node].area.grid;
            let level = match self.nodes[node].levels_below_base {
                true => grid.snap_level_below_base(req.resolution),
                false => grid.snap_level(req.resolution),
            };
            let res = grid.resolution_at(level);
            let aligned = align_outward(&req.bbox, grid.origin_x, grid.origin_y, res);
            // a mis-scaled source grid (base resolution far finer than the
            // request) would enumerate an astronomical key vector and abort,
            // so refuse before allocating. i128 keeps saturated index bounds
            // from overflowing the product
            let (ix0, ix1, iy0, iy1) = grid.tile_range(&aligned, level);
            let tiles =
                (i128::from(ix1) - i128::from(ix0) + 1) * (i128::from(iy1) - i128::from(iy0) + 1);
            if tiles > MAX_TILES_PER_PULL {
                return Err(Error::PullTooLarge {
                    tiles,
                    cap: MAX_TILES_PER_PULL,
                });
            }
            let time = self.chunk_time(node, req.time);
            let caps = &self.nodes[node].caps;
            if let Some(region) = self.nodes[node].region {
                let region_window = align_region(&grid, &region, level);
                if !aligned.intersects(&region_window) {
                    return assemble(&[], &[], &aligned, res, caps);
                }
                self.check_region_size(node, &region, level)?;
                let key = ChunkKey {
                    level,
                    ix: 0,
                    iy: 0,
                    time,
                };
                let chunk = self.chunk(node, key, purpose).await?;
                return assemble_pulled(vec![region_window], vec![chunk], aligned, res, caps).await;
            }
            let data_bounds = match &self.nodes[node].elem {
                RtElem::Source(source) => source.data_bounds(),
                _ => None,
            };
            let keys: Vec<ChunkKey> = grid
                .cover(&aligned, level)
                .into_iter()
                .filter(|k| {
                    let chunk = grid.chunk_bbox(*k);
                    // tile membership is half-open, x in [min, max) and y in (min, max], so a feature on the
                    // extent's right or bottom edge belongs to the chunk past it
                    data_bounds.is_none_or(|bounds| {
                        chunk.min_x <= bounds.max_x
                            && bounds.min_x < chunk.max_x
                            && chunk.min_y < bounds.max_y
                            && bounds.min_y <= chunk.max_y
                    })
                })
                .map(|k| k.at_time(time))
                .collect();
            let (chunk_bboxes, chunks) = match self.batch_reader(NodeId(node)) {
                Some(batch_reader) => {
                    self.batch_chunks(node, batch_reader, &keys, &aligned, purpose)
                        .await?
                }
                None => {
                    let in_flight = match &self.nodes[node].elem {
                        // remote sources wait on the network, not on a core
                        RtElem::Source(_) => keys.len().max(1),
                        RtElem::Transform { .. } | RtElem::Fanin { .. } => {
                            std::thread::available_parallelism().map_or(1, NonZeroUsize::get)
                        }
                    };
                    let chunks: Vec<_> =
                        keys.iter().map(|k| self.chunk(node, *k, purpose)).collect();
                    let chunks = futures::stream::iter(chunks)
                        .buffered(in_flight)
                        .try_collect()
                        .await?;
                    (keys.iter().map(|k| grid.chunk_bbox(*k)).collect(), chunks)
                }
            };
            assemble_pulled(chunk_bboxes, chunks, aligned, res, caps).await
        })
    }

    async fn batch_chunks(
        &self,
        node: usize,
        batch_reader: &dyn BatchSource,
        keys: &[ChunkKey],
        window: &Bbox,
        purpose: PullPurpose,
    ) -> Result<(Vec<Bbox>, Vec<Arc<Chunk>>)> {
        let Some(first_key) = keys.first() else {
            return Ok((Vec::new(), Vec::new()));
        };
        let grid = self.nodes[node].area.grid;
        // gdal reads an advised window once and in order, past its block cache
        let caches_chunks =
            self.cache.budget_bytes > 0 && !self.nodes[node].advised_read.load(Ordering::Relaxed);
        let mut known = Vec::new();
        let mut whole = Vec::new();
        let mut partial: Vec<Bbox> = Vec::new();
        let mut last_partial: Option<ChunkKey> = None;
        {
            let mut state = self.cache.state.lock().unwrap();
            for key in keys {
                if state.entries.contains_key(&(node, *key)) {
                    known.push(*key);
                    continue;
                }
                let bbox = grid.chunk_bbox(*key);
                let clipped = bbox
                    .intersection(window)
                    .expect("cover returns chunks overlapping the window");
                let pixel = grid.resolution_at(key.level);
                let inside = clipped.width() > bbox.width() - pixel / 2.0
                    && clipped.height() > bbox.height() - pixel / 2.0;
                if inside && caches_chunks {
                    let guard = PendingGuard {
                        cache: Arc::clone(&self.cache),
                        key: (node, *key),
                        pending_id: state.insert_pending((node, *key)),
                        done: false,
                    };
                    whole.push((bbox, Some((*key, guard))));
                    continue;
                }
                let follows_last_partial =
                    last_partial.is_some_and(|last| last.iy == key.iy && last.ix + 1 == key.ix);
                match (follows_last_partial, partial.last_mut()) {
                    (true, Some(merged)) => *merged = merged.union(&clipped),
                    _ => partial.push(clipped),
                }
                last_partial = Some(*key);
            }
        }
        // a pull with no chunk in the cache reads its window as one piece, which is the pull's result
        let read_whole_window = known.is_empty();
        if read_whole_window {
            partial = vec![*window];
        }
        let mut batch: Vec<(Bbox, Option<(ChunkKey, PendingGuard)>)> =
            partial.into_iter().map(|bbox| (bbox, None)).collect();
        let pieces = batch.len();
        batch.extend(whole);
        let reqs = batch
            .iter()
            .map(|(bbox, _)| WindowReq {
                bbox: *bbox,
                resolution: grid.resolution_at(first_key.level),
                time: first_key.time,
            })
            .collect();
        let mut chunks: Vec<Option<Arc<Chunk>>> = vec![None; batch.len()];
        let mut bboxes: Vec<Bbox> = batch.iter().map(|(bbox, _)| *bbox).collect();
        let mut cached: Vec<_> = batch.into_iter().map(|(_, cached)| Some(cached)).collect();
        let mut read = batch_reader.read_batch(reqs);
        let loaded =
            futures::future::try_join_all(known.iter().map(|key| self.chunk(node, *key, purpose)));
        let reading = async {
            while let Some((index, chunk)) = read.next().await {
                let cached = cached[index]
                    .take()
                    .expect("a batch read sends each chunk once");
                chunks[index] = Some(match cached {
                    Some((key, guard)) => {
                        self.cache.finish_and_spill(guard, chunk, node, key).await?
                    }
                    // pieces of chunks the pull window covers in part, or of an advised read, are not cached
                    None => Arc::new(chunk?),
                });
            }
            Ok::<_, Error>(())
        };
        let (loaded, ()) = futures::future::try_join(loaded, reading).await?;
        let mut chunks: Vec<Arc<Chunk>> = chunks
            .into_iter()
            .map(|chunk| chunk.expect("a batch read sends every chunk"))
            .collect();
        if read_whole_window {
            bboxes.truncate(pieces);
            chunks.truncate(pieces);
        }
        bboxes.extend(known.iter().map(|key| grid.chunk_bbox(*key)));
        chunks.extend(loaded);
        Ok((bboxes, chunks))
    }

    pub fn batch_reader(&self, node: NodeId) -> Option<&dyn BatchSource> {
        match &self.nodes[node.0].elem {
            RtElem::Source(source) => source.batch_reader(),
            _ => None,
        }
    }

    pub fn advise_read(&self, node: NodeId, advised: bool) {
        self.nodes[node.0]
            .advised_read
            .store(advised, Ordering::Relaxed);
    }

    async fn chunk(&self, node: usize, key: ChunkKey, purpose: PullPurpose) -> Result<Arc<Chunk>> {
        enum Action {
            Wait(oneshot::Receiver<Arc<Chunk>>),
            Compute { pending_id: u64 },
            Load { pending_id: u64 },
        }
        loop {
            let action = {
                let mut state = self.cache.state.lock().unwrap();
                state.tick += 1;
                let tick = state.tick;
                match state.entries.get_mut(&(node, key)) {
                    Some(Entry::Ready {
                        chunk, last_used, ..
                    }) => {
                        *last_used = tick;
                        return Ok(chunk.clone());
                    }
                    Some(Entry::Pending { waiters, .. }) => {
                        let (tx, rx) = oneshot::channel();
                        waiters.push(tx);
                        Action::Wait(rx)
                    }
                    Some(Entry::Spilled { bytes, .. }) => {
                        let bytes = *bytes;
                        let pending_id = state.insert_pending((node, key));
                        state_bytes_sub(&mut state.disk_bytes, bytes);
                        Action::Load { pending_id }
                    }
                    None => Action::Compute {
                        pending_id: state.insert_pending((node, key)),
                    },
                }
            };
            let guard = |pending_id| PendingGuard {
                cache: Arc::clone(&self.cache),
                key: (node, key),
                pending_id,
                done: false,
            };
            match action {
                Action::Wait(rx) => {
                    // the sender is dropped when the compute is cancelled or its entry invalidated
                    if let Ok(chunk) = rx.await {
                        return Ok(chunk);
                    }
                }
                Action::Load { pending_id } => {
                    let guard = guard(pending_id);
                    let store = &self
                        .cache
                        .spill
                        .as_ref()
                        .expect("spilled entries need a store")
                        .store;
                    let path = store.path(node, key);
                    let read = path.clone();
                    return match offload(move || spill::read_chunk(&read)).await {
                        Ok(chunk) => self.cache.finish_chunk(guard, Ok(chunk), true),
                        Err(_) => {
                            let _ = std::fs::remove_file(&path);
                            self.compute_and_cache(guard, node, key, purpose).await
                        }
                    };
                }
                Action::Compute { pending_id } => {
                    return self
                        .compute_and_cache(guard(pending_id), node, key, purpose)
                        .await;
                }
            }
        }
    }

    fn chunk_time(&self, node: usize, time: Option<TimeInterval>) -> Option<TimeInterval> {
        if self.nodes[node].time_varying {
            time
        } else {
            None
        }
    }

    async fn compute_and_cache(
        &self,
        guard: PendingGuard,
        node: usize,
        key: ChunkKey,
        purpose: PullPurpose,
    ) -> Result<Arc<Chunk>> {
        let grid = self.nodes[node].area.grid;
        let bbox = match self.nodes[node].region {
            Some(region) => align_region(&grid, &region, key.level),
            None => grid.chunk_bbox(key),
        };
        let out = WindowReq {
            bbox,
            resolution: grid.resolution_at(key.level),
            time: key.time,
        };
        let computed = match &self.nodes[node].elem {
            RtElem::Source(s) => s.read(&out).await,
            RtElem::Transform { parent, element } => {
                // the pull's time is the engine's to carry, not an
                // element's to rewrite: a plan that dropped it would ask
                // upstream for the wrong instant
                let planned = element.plan_windows(&out)?.into_iter();
                let inputs = futures::future::try_join_all(
                    planned
                        .map(|req| self.pull_assembled(*parent, req.with_time(out.time), purpose)),
                )
                .await?;
                let element = element.clone();
                let compute = move || {
                    if purpose == PullPurpose::Tile {
                        element.check_tile_run(&out, &inputs[0])?;
                    }
                    element.compute_windows(&out, &inputs)
                };
                if self.nodes[node].region.is_some() {
                    let cache = Arc::clone(&self.cache);
                    let task = async move {
                        let computed = offload(compute).await;
                        cache.finish_and_spill(guard, computed, node, key).await
                    };
                    // tokio runs a spawned task to the end after its JoinHandle is dropped
                    return match tokio::runtime::Handle::try_current() {
                        Ok(runtime) => runtime
                            .spawn(task)
                            .await
                            .expect("region compute task panicked"),
                        Err(_) => task.await,
                    };
                }
                offload(compute).await
            }
            RtElem::Fanin { parents, element } => {
                let inputs =
                    futures::future::try_join_all(parents.iter().enumerate().map(|(k, p)| {
                        let planned = element.plan(&out, k);
                        let request = if element.plans_own_time() {
                            planned
                        } else {
                            planned.with_time(out.time)
                        };
                        self.pull_assembled(*p, request, purpose)
                    }))
                    .await?;
                let element = element.clone();
                offload(move || element.compute(&out, &inputs)).await
            }
        };
        self.cache
            .finish_and_spill(guard, computed, node, key)
            .await
    }
}

impl ChunkCache {
    fn is_cached(&self, node: usize, key: ChunkKey, chunk: &Arc<Chunk>) -> bool {
        let state = self.state.lock().unwrap();
        matches!(
            state.entries.get(&(node, key)),
            Some(Entry::Ready { chunk: ready, .. }) if Arc::ptr_eq(ready, chunk)
        )
    }

    /// cache a fresh chunk and write it through to the disk tier, marking
    /// the entry spilled only once the file is safely on disk
    async fn finish_and_spill(
        &self,
        guard: PendingGuard,
        result: Result<Chunk>,
        node: usize,
        key: ChunkKey,
    ) -> Result<Arc<Chunk>> {
        let chunk = self.finish_chunk(guard, result, false)?;
        if let Some(sp) = &self.spill
            && memory_domain(&chunk) == Domain::System
            && self.is_cached(node, key, &chunk)
        {
            let path = sp.store.path(node, key);
            let c = chunk.clone();
            if let Ok(temporary) = offload(move || spill::write_temporary_chunk(&path, &c)).await {
                self.install_spill_file(node, key, &chunk, &temporary);
            }
        }
        Ok(chunk)
    }

    fn install_spill_file(
        &self,
        node: usize,
        key: ChunkKey,
        chunk: &Arc<Chunk>,
        temporary: &std::path::Path,
    ) {
        let store = &self.spill.as_ref().expect("spill files need a store").store;
        let mut state = self.state.lock().unwrap();
        // chunks invalidated mid-write overwrite or delete their successor's file when the rename runs outside the lock
        if let Some(Entry::Ready {
            chunk: ready,
            spilled,
            ..
        }) = state.entries.get_mut(&(node, key))
            && Arc::ptr_eq(ready, chunk)
            && std::fs::rename(temporary, store.path(node, key)).is_ok()
        {
            *spilled = true;
            return;
        }
        drop(state);
        let _ = std::fs::remove_file(temporary);
    }

    fn finish_chunk(
        &self,
        mut guard: PendingGuard,
        result: Result<Chunk>,
        spilled: bool,
    ) -> Result<Arc<Chunk>> {
        let chunk = Arc::new(result?);
        guard.done = true;
        let bytes = chunk.byte_size();
        let domain = memory_domain(&chunk);
        let mut state = self.state.lock().unwrap();
        // invalidate removed the entry during the compute, so the chunk can hold pre-edit data
        if !guard.pending_entry_matches(&state) {
            return Ok(chunk);
        }
        state.tick += 1;
        let tick = state.tick;
        if let Some(Entry::Pending { waiters, .. }) = state.entries.insert(
            guard.key,
            Entry::Ready {
                chunk: chunk.clone(),
                bytes,
                last_used: tick,
                spilled,
                domain,
            },
        ) {
            for w in waiters {
                let _ = w.send(chunk.clone());
            }
        }
        match cache_budget(domain) {
            CacheBudget::System => state.bytes += bytes,
            CacheBudget::Gpu => state.gpu_bytes += bytes,
        }
        let deletions = evict_over_budget(
            &mut state,
            self.budget_bytes,
            self.spill.as_ref().map(|s| s.budget_bytes),
            self.gpu_budget_bytes,
        );
        drop(state);
        self.delete_spill_files(&deletions);
        Ok(chunk)
    }

    fn delete_spill_files(&self, keys: &[(usize, ChunkKey)]) {
        if let Some(sp) = &self.spill {
            for &(node, key) in keys {
                let _ = std::fs::remove_file(sp.store.path(node, key));
            }
        }
    }
}

struct PendingGuard {
    cache: Arc<ChunkCache>,
    key: (usize, ChunkKey),
    pending_id: u64,
    done: bool,
}

impl PendingGuard {
    fn pending_entry_matches(&self, state: &CacheState) -> bool {
        matches!(
            state.entries.get(&self.key),
            Some(Entry::Pending { pending_id, .. }) if *pending_id == self.pending_id
        )
    }
}

impl Drop for PendingGuard {
    fn drop(&mut self) {
        if self.done {
            return;
        }
        let mut state = self.cache.state.lock().unwrap();
        if self.pending_entry_matches(&state)
            && let Some(Entry::Pending { waiters, .. }) = state.entries.remove(&self.key)
        {
            drop(waiters);
        }
    }
}

pub(crate) async fn offload<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => h.spawn_blocking(f).await.expect("compute task panicked"),
        Err(_) => f(),
    }
}

/// returns the keys whose spill files must be deleted, for the caller to
/// remove outside the cache lock
fn evict_over_budget(
    state: &mut CacheState,
    budget: usize,
    disk_budget: Option<usize>,
    gpu_budget: Option<usize>,
) -> Vec<(usize, ChunkKey)> {
    let mut deletions = Vec::new();
    while state.bytes > budget {
        let Some(key) = least_recently_used_ready(state, CacheBudget::System) else {
            break;
        };
        let Some(Entry::Ready {
            bytes,
            last_used,
            spilled,
            ..
        }) = state.entries.remove(&key)
        else {
            unreachable!("picked from ready entries");
        };
        state_bytes_sub(&mut state.bytes, bytes);
        if spilled && disk_budget.is_some() {
            state
                .entries
                .insert(key, Entry::Spilled { bytes, last_used });
            state.disk_bytes += bytes;
        } else if spilled {
            deletions.push(key);
        }
    }
    if let Some(disk_budget) = disk_budget {
        while state.disk_bytes > disk_budget {
            let oldest = state
                .entries
                .iter()
                .filter_map(|(k, e)| match e {
                    Entry::Spilled { last_used, .. } => Some((*last_used, *k)),
                    Entry::Ready { .. } | Entry::Pending { .. } => None,
                })
                .min();
            let Some((_, key)) = oldest else { break };
            if let Some(Entry::Spilled { bytes, .. }) = state.entries.remove(&key) {
                state_bytes_sub(&mut state.disk_bytes, bytes);
                deletions.push(key);
            }
        }
    }
    if let Some(gpu_budget) = gpu_budget {
        while state.gpu_bytes > gpu_budget {
            let Some(key) = least_recently_used_ready(state, CacheBudget::Gpu) else {
                break;
            };
            if let Some(Entry::Ready { bytes, .. }) = state.entries.remove(&key) {
                state_bytes_sub(&mut state.gpu_bytes, bytes);
            }
        }
    }
    deletions
}

fn least_recently_used_ready(
    state: &CacheState,
    in_budget: CacheBudget,
) -> Option<(usize, ChunkKey)> {
    state
        .entries
        .iter()
        .filter_map(|(k, e)| match e {
            Entry::Ready {
                last_used, domain, ..
            } if cache_budget(*domain) == in_budget => Some((*last_used, *k)),
            Entry::Ready { .. } | Entry::Spilled { .. } | Entry::Pending { .. } => None,
        })
        .min()
        .map(|(_, key)| key)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheBudget {
    System,
    Gpu,
}

fn cache_budget(domain: Domain) -> CacheBudget {
    match domain {
        Domain::System => CacheBudget::System,
        Domain::Wgpu | Domain::Cuda => CacheBudget::Gpu,
    }
}

fn memory_domain(chunk: &Chunk) -> Domain {
    match chunk {
        Chunk::Tensor(t) => t.domain(),
        Chunk::Raster(_) | Chunk::PointCloud(_) | Chunk::Vector(_) => Domain::System,
    }
}

fn state_bytes_sub(total: &mut usize, bytes: usize) {
    *total = total.saturating_sub(bytes);
}

/// widen a bbox outward onto the pixel grid this origin and resolution
/// describe
pub(crate) fn align_outward(bbox: &Bbox, origin_x: f64, origin_y: f64, res: f64) -> Bbox {
    // eps is in cells, and f64 rounding of a coordinate grows with it, to about 4e-9 m near x = 2e7
    let magnitude = [
        origin_x, origin_y, bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y,
    ]
    .into_iter()
    .map(f64::abs)
    .fold(0.0, f64::max);
    let eps = (magnitude * 1e-12 / res).max(1e-9);
    let min_x = origin_x + (((bbox.min_x - origin_x) / res + eps).floor()) * res;
    let max_x = origin_x + (((bbox.max_x - origin_x) / res - eps).ceil()) * res;
    let max_y = origin_y - (((origin_y - bbox.max_y) / res + eps).floor()) * res;
    let min_y = origin_y - (((origin_y - bbox.min_y) / res - eps).ceil()) * res;
    Bbox {
        min_x,
        min_y,
        max_x,
        max_y,
    }
}

fn align_region(grid: &GridSpec, region: &Bbox, level: i8) -> Bbox {
    align_outward(
        region,
        grid.origin_x,
        grid.origin_y,
        grid.resolution_at(level),
    )
}

async fn assemble_pulled(
    chunk_bboxes: Vec<Bbox>,
    chunks: Vec<Arc<Chunk>>,
    window: Bbox,
    res: f64,
    caps: &Caps,
) -> Result<Chunk> {
    if let ([bbox], [_]) = (chunk_bboxes.as_slice(), chunks.as_slice())
        && (bbox.min_x - window.min_x).abs() < res / 2.0
        && (bbox.max_y - window.max_y).abs() < res / 2.0
        && (bbox.width() - window.width()).abs() < res / 2.0
        && (bbox.height() - window.height()).abs() < res / 2.0
        && matches!(chunks[0].as_ref(), Chunk::Raster(_))
    {
        let chunk = chunks.into_iter().next().expect("one chunk");
        let raster = Arc::try_unwrap(chunk)
            .unwrap_or_else(|shared| (*shared).clone())
            .into_raster()?;
        return Ok(Chunk::Raster(RasterChunk {
            bbox: window,
            ..raster
        }));
    }
    let on_device = chunks
        .first()
        .is_some_and(|c| cache_budget(memory_domain(c)) == CacheBudget::Gpu);
    if !on_device {
        return assemble(&chunk_bboxes, &chunks, &window, res, caps);
    }
    // device assembly blocks on device calls, which must not sit on a tokio worker
    let caps = caps.clone();
    offload(move || assemble(&chunk_bboxes, &chunks, &window, res, &caps)).await
}

fn merge_fragments_by_id(chunks: Vec<Vec<VectorFeature>>) -> Vec<VectorFeature> {
    let mut merged = Vec::with_capacity(chunks.iter().map(Vec::len).sum());
    let mut chunks: Vec<_> = chunks
        .into_iter()
        .map(|chunk| chunk.into_iter().peekable())
        .collect();
    let mut next_ids: BinaryHeap<Reverse<(u64, usize)>> = chunks
        .iter_mut()
        .enumerate()
        .filter_map(|(index, chunk)| Some(Reverse((chunk.peek()?.id, index))))
        .collect();
    // overlapping fragments lie in one chunk, whose order is burn order and not id order for GeoJSON ids
    while let Some(Reverse((_, index))) = next_ids.pop() {
        merged.extend(chunks[index].next());
        if let Some(fragment) = chunks[index].peek() {
            next_ids.push(Reverse((fragment.id, index)));
        }
    }
    merged
}

/// stitch same-level chunks into one chunk covering `window`, per kind
fn assemble(
    chunk_bboxes: &[Bbox],
    chunks: &[Arc<Chunk>],
    window: &Bbox,
    res: f64,
    caps: &Caps,
) -> Result<Chunk> {
    match caps {
        Caps::Raster(_) => {
            let rasters: Vec<&RasterChunk> =
                chunks.iter().map(|c| c.raster()).collect::<Result<_>>()?;
            Ok(Chunk::Raster(assemble_raster(
                chunk_bboxes,
                &rasters,
                window,
                res,
                caps,
            )?))
        }
        Caps::PointCloud(p) => {
            let mut pts = Vec::new();
            for chunk in chunks {
                let pc = chunk.points()?;
                pts.extend(
                    pc.points
                        .points()
                        .iter()
                        .filter(|pt| tile_contains(window, pt.x, pt.y))
                        .copied(),
                );
            }
            Ok(Chunk::PointCloud(Box::new(PointChunk {
                points: nubis_core::PointCloud::from_points(pts),
                bbox: *window,
                resolution: res,
                crs: p.crs.clone(),
            })))
        }
        Caps::Vector(v) => {
            let mut fragments_by_chunk = Vec::with_capacity(chunks.len());
            for chunk in chunks {
                let mut fragments = Vec::new();
                for f in &chunk.vector()?.features {
                    for geometry in clip_geometry(&f.geometry, window) {
                        fragments.push(VectorFeature {
                            id: f.id,
                            geometry,
                            properties: f.properties.clone(),
                        });
                    }
                }
                fragments_by_chunk.push(fragments);
            }
            Ok(Chunk::Vector(VectorChunk::new(
                merge_fragments_by_id(fragments_by_chunk),
                *window,
                res,
                v.crs.clone(),
            )))
        }
        Caps::Tensor(t) => {
            let tensors: Vec<&TensorChunk> =
                chunks.iter().map(|c| c.tensor()).collect::<Result<_>>()?;
            Ok(Chunk::Tensor(assemble_tensor(
                chunk_bboxes,
                &tensors,
                window,
                res,
                t,
            )?))
        }
    }
}

fn assemble_raster(
    chunk_bboxes: &[Bbox],
    chunks: &[&RasterChunk],
    window: &Bbox,
    res: f64,
    caps: &Caps,
) -> Result<RasterChunk> {
    let cols = (window.width() / res).round() as usize;
    let rows = (window.height() / res).round() as usize;
    let offsets: Vec<PixelOffset> = chunk_bboxes
        .iter()
        .map(|chunk_bbox| PixelOffset {
            col: ((chunk_bbox.min_x - window.min_x) / res).round() as isize,
            row: ((window.max_y - chunk_bbox.max_y) / res).round() as isize,
        })
        .collect();
    let raster_caps = caps.raster();
    let band_count = chunks
        .first()
        .map(|chunk| chunk.bands.band_count())
        .unwrap_or(usize::from(raster_caps.bands));
    let bands = (0..band_count)
        .map(|bi| {
            if chunks.is_empty() {
                return Ok(absent_band(raster_caps.dtypes.band(bi), cols, rows, res));
            }
            let placed: Vec<_> = chunks
                .iter()
                .zip(&offsets)
                .map(|(chunk, offset)| (chunk.bands.band(bi).expect("negotiated bands"), *offset))
                .collect();
            mosaicked(&placed, cols, rows, res)
        })
        .collect::<Result<Vec<_>>>()?;
    let has_mask = raster_caps.masked || chunks.iter().any(|chunk| chunk.bands.mask().is_some());
    let bands = match has_mask {
        true => {
            let masks: Vec<Cow<'_, TypedBand>> = chunks
                .iter()
                .map(|chunk| match raster_caps.masked {
                    true => Cow::Borrowed(chunk.bands.mask().expect("a masked link carries masks")),
                    false => chunk.bands.mask_or_all_valid(),
                })
                .collect();
            let placed: Vec<(&TypedBand, PixelOffset)> = masks
                .iter()
                .zip(&offsets)
                .map(|(mask, offset)| (&**mask, *offset))
                .collect();
            let mask = match placed.is_empty() {
                true => absent_band(Dtype::U8 { nodata: None }, cols, rows, res),
                false => mosaicked(&placed, cols, rows, res)?,
            };
            RasterBands::with_mask(bands, mask)?
        }
        false => RasterBands::new(bands)?,
    };
    Ok(RasterChunk {
        bands,
        bbox: *window,
        resolution: res,
        crs: raster_caps.crs.clone(),
    })
}

/// mosaic same-level tensor chunks into one tensor covering `window`
fn assemble_tensor(
    chunk_bboxes: &[Bbox],
    chunks: &[&TensorChunk],
    window: &Bbox,
    res: f64,
    caps: &TensorCaps,
) -> Result<TensorChunk> {
    let cols = (window.width() / res).round() as usize;
    let rows = (window.height() / res).round() as usize;
    let channels = chunks.first().map_or(caps.channels, |c| c.channels) as usize;
    let placements: Vec<Placement> = chunk_bboxes
        .iter()
        .zip(chunks)
        .map(|(chunk_bbox, chunk)| Placement::new(chunk_bbox, chunk, window, res))
        .collect();
    let data = mosaic(chunks, &placements, channels, cols, rows)?;
    Ok(TensorChunk {
        data,
        channels: channels as u16,
        bbox: *window,
        resolution: res,
        crs: caps.crs.clone(),
    })
}

fn mosaic(
    chunks: &[&TensorChunk],
    placements: &[Placement],
    channels: usize,
    cols: usize,
    rows: usize,
) -> Result<TensorData> {
    #[cfg(any(feature = "wgpu", feature = "cuda"))]
    let window_copy = |chunk: &TensorChunk, placement: &Placement| WindowCopy {
        source_cols: chunk.width(),
        source_rows: chunk.height(),
        destination_cols: cols,
        destination_rows: rows,
        channels,
        source_col0: placement.columns.source_start,
        source_row0: placement.rows.source_start,
        destination_col0: placement.columns.destination_start,
        destination_row0: placement.rows.destination_start,
        cols: placement.columns.length,
        rows: placement.rows.length,
    };
    #[cfg(feature = "wgpu")]
    if let Some(TensorData::Wgpu { context, .. }) = chunks.first().map(|c| &c.data) {
        let assembled = context.nan_buffer(channels * cols * rows)?;
        for (placement, chunk) in placements.iter().zip(chunks) {
            let (buffer, _) = chunk.wgpu();
            context.copy_window(buffer, &assembled, &window_copy(chunk, placement))?;
        }
        return Ok(TensorData::Wgpu {
            buffer: assembled,
            context: context.clone(),
        });
    }
    #[cfg(feature = "cuda")]
    if let Some(TensorData::Cuda { device, .. }) = chunks.first().map(|c| &c.data) {
        let mut assembled = device.filled_buffer(channels * cols * rows, f32::NAN)?;
        for (placement, chunk) in placements.iter().zip(chunks) {
            let (values, _) = chunk.cuda();
            device.copy_window(values, &mut assembled, &window_copy(chunk, placement))?;
        }
        return Ok(TensorData::Cuda {
            values: Arc::new(assembled),
            device: device.clone(),
        });
    }
    let mut data = vec![f32::NAN; channels * cols * rows];
    for (placement, chunk) in placements.iter().zip(chunks) {
        let (w, h) = (chunk.width(), chunk.height());
        let values = chunk.system();
        let length = placement.columns.length;
        if length == 0 {
            continue;
        }
        for c in 0..channels {
            for r in 0..placement.rows.length {
                let from = c * w * h
                    + (placement.rows.source_start + r) * w
                    + placement.columns.source_start;
                let to = c * cols * rows
                    + (placement.rows.destination_start + r) * cols
                    + placement.columns.destination_start;
                data[to..to + length].copy_from_slice(&values[from..from + length]);
            }
        }
    }
    Ok(TensorData::System(data))
}

struct Placement {
    columns: Span,
    rows: Span,
}

struct Span {
    source_start: usize,
    destination_start: usize,
    length: usize,
}

impl Placement {
    fn new(chunk_bbox: &Bbox, chunk: &TensorChunk, window: &Bbox, res: f64) -> Placement {
        let window_cols = (window.width() / res).round() as usize;
        let window_rows = (window.height() / res).round() as usize;
        let col_offset = ((chunk_bbox.min_x - window.min_x) / res).round() as isize;
        let row_offset = ((window.max_y - chunk_bbox.max_y) / res).round() as isize;
        Placement {
            columns: Span::new(col_offset, chunk.width(), window_cols),
            rows: Span::new(row_offset, chunk.height(), window_rows),
        }
    }
}

impl Span {
    fn new(chunk_start_in_window: isize, chunk_length: usize, window_length: usize) -> Span {
        let source_start = (-chunk_start_in_window).max(0);
        let source_end = (chunk_length as isize)
            .min(window_length as isize - chunk_start_in_window)
            .max(source_start);
        Span {
            source_start: source_start as usize,
            destination_start: (source_start + chunk_start_in_window) as usize,
            length: (source_end - source_start) as usize,
        }
    }
}

/// batch driver: pull every chunk of `node` covering `extent` at each ladder
/// level up to `max_level`, the full-extent materialization loop. `time`
/// is the pull time for every chunk, `None` for the sources' own
pub async fn materialize(
    engine: &Engine,
    node: NodeId,
    extent: Bbox,
    max_level: i8,
    time: Option<TimeInterval>,
    mut per_chunk: impl FnMut(ChunkKey, &Chunk),
) -> Result<usize> {
    let grid = *engine.grid(node);
    let mut count = 0;
    for level in 0..=max_level {
        let res = grid.resolution_at(level);
        for mut key in grid.cover(&extent, level) {
            key.time = time;
            let chunk = engine
                .pull(
                    node,
                    WindowReq {
                        bbox: grid.chunk_bbox(key),
                        resolution: res,
                        time,
                    },
                )
                .await?;
            per_chunk(key, &chunk);
            count += 1;
        }
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Crs;
    use terrano_core::Raster;

    fn constant_chunk(value: f64) -> Arc<Chunk> {
        let raster = Raster::from_vec(2, 2, vec![value; 4], 1.0, f64::NAN).unwrap();
        Arc::new(Chunk::Raster(RasterChunk {
            bands: RasterBands::from_rasters(vec![raster]).unwrap(),
            bbox: Bbox::new(0.0, 0.0, 2.0, 2.0),
            resolution: 1.0,
            crs: Crs::wgs84(),
        }))
    }

    fn first_value(path: &std::path::Path) -> f64 {
        spill::read_chunk(path)
            .unwrap()
            .into_raster()
            .unwrap()
            .bands
            .band(0)
            .unwrap()
            .to_raster()
            .unwrap()
            .data()[0]
    }

    #[test]
    fn a_spill_write_finishing_after_its_chunk_was_replaced_leaves_the_new_file() {
        let dir = tempfile::tempdir().unwrap();
        let (store, _) = SpillStore::open(dir.path().to_path_buf()).unwrap();
        let key = ChunkKey {
            level: 0,
            ix: 0,
            iy: 0,
            time: None,
        };
        let path = store.path(0, key);
        let cache = ChunkCache {
            state: Mutex::new(CacheState::default()),
            budget_bytes: 1 << 20,
            gpu_budget_bytes: None,
            spill: Some(SpillState {
                store,
                budget_bytes: 1 << 20,
            }),
        };
        let invalidated = constant_chunk(1.0);
        let recomputed = constant_chunk(2.0);
        let invalidated_write = spill::write_temporary_chunk(&path, &invalidated).unwrap();
        cache.state.lock().unwrap().entries.insert(
            (0, key),
            Entry::Ready {
                chunk: recomputed.clone(),
                bytes: recomputed.byte_size(),
                last_used: 0,
                spilled: false,
                domain: Domain::System,
            },
        );
        let recomputed_write = spill::write_temporary_chunk(&path, &recomputed).unwrap();

        cache.install_spill_file(0, key, &recomputed, &recomputed_write);
        cache.install_spill_file(0, key, &invalidated, &invalidated_write);

        assert_eq!(first_value(&path), 2.0);
        assert!(!invalidated_write.exists());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
        let state = cache.state.lock().unwrap();
        assert!(matches!(
            state.entries.get(&(0, key)),
            Some(Entry::Ready { spilled: true, .. })
        ));
    }
}
