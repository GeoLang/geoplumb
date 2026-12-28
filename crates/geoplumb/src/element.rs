//! element traits. sources answer window reads, transforms declare a caps
//! constraint, rewrite the upstream request (halo, inverse projection) and
//! compute chunks. compute is synchronous by contract, the engine offloads
//! it to a blocking pool when a tokio runtime is present

use std::sync::Arc;

use crate::caps::{Caps, CapsPattern, Constraint};
use crate::chunk::Chunk;
use crate::error::Result;
use crate::window::{Bbox, DirtyArea, GridSpec, WindowReq};
use futures::future::BoxFuture;
use futures::stream::BoxStream;
use terrano_core::SunPosition;

/// auto-plug candidate: a transform the solver may splice onto a link that
/// fails negotiation. the template constraint leaves retargeted fields
/// free, so the solver can check `output_set(offer) ∩ demand` without
/// knowing which fields the element bridges. `build` gets the first
/// pattern of that intersection and constructs the concrete element, or
/// declines when the pattern leaves its retargeted field open or has the
/// wrong kind
pub struct Adapter {
    pub template: Constraint,
    pub build: Box<AdapterBuilder>,
}

pub type AdapterBuilder = dyn Fn(&CapsPattern) -> Option<Box<dyn Transform>> + Send + Sync;

#[derive(Clone)]
pub struct StoredCells {
    pub source: Arc<dyn Source>,
    pub geotransform: [f64; 6],
}

#[derive(Debug, Clone, Copy)]
pub struct CellsHeldByRead {
    pub window: f64,
    pub decoded_block: f64,
}

pub trait Source: Send + Sync {
    /// must be `Constraint::Produces`
    fn constraint(&self) -> Constraint;

    /// what this element reads or computes, stable across processes, so two
    /// engines over the same graph share one disk cache and a changed
    /// parameter or input never serves the other's files. every field that
    /// changes the output goes in, nothing that does not (handles, pools,
    /// counters)
    fn identity(&self) -> String;

    fn identity_names_data_version(&self) -> bool {
        true
    }

    /// native pixel grid anchoring this source's resolution ladder
    fn grid(&self) -> GridSpec;

    fn extent(&self) -> Option<Bbox> {
        None
    }

    fn data_bounds(&self) -> Option<Bbox> {
        self.extent()
    }

    /// does `read` resolve different data per `req.time`? the engine ors
    /// this up the graph and keys the cache by time only where it holds,
    /// so a source ignoring time costs no extra entries
    fn time_varying(&self) -> bool {
        false
    }

    fn palette(&self) -> Option<Vec<[u16; 3]>> {
        None
    }

    fn stored_cells(&self) -> Option<StoredCells> {
        None
    }

    fn cells_held_by_read(&self, _resolution: f64, side_px: f64) -> CellsHeldByRead {
        CellsHeldByRead {
            window: side_px * side_px,
            decoded_block: 0.0,
        }
    }

    fn sun_position(&self) -> Option<SunPosition> {
        None
    }

    fn cells_decoded_by_read(&self, _resolution: f64, columns_px: f64, rows_px: f64) -> f64 {
        columns_px * rows_px
    }

    /// req is chunk-aligned to `grid()` by the engine, the response must
    /// cover exactly that grid window
    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>>;

    fn refresh(&self) -> BoxFuture<'_, Result<Option<Bbox>>> {
        Box::pin(async { Ok(None) })
    }

    fn batch_reader(&self) -> Option<&dyn BatchSource> {
        None
    }
}

pub trait BatchSource: Send + Sync {
    fn read_batch(&self, reqs: Vec<WindowReq>) -> BoxStream<'static, (usize, Result<Chunk>)>;
}

#[derive(Clone, Copy, Debug)]
pub struct InputArea {
    pub grid: GridSpec,
    pub extent: Option<Bbox>,
    pub data_bounds: Option<Bbox>,
}

pub trait Transform: Send + Sync {
    fn constraint(&self) -> Constraint;

    /// like `Source::identity`, the element's parameters
    fn identity(&self) -> String;

    /// called once after the solve with the fixated link caps
    fn configure(&mut self, input: &Caps, area: InputArea, output: &Caps) -> Result<()> {
        let _ = (input, area, output);
        Ok(())
    }

    /// this node's grid and extent given the upstream ones, identity
    /// unless the transform changes crs or resolution
    fn output_grid(
        &self,
        input: &GridSpec,
        input_extent: Option<Bbox>,
    ) -> Result<(GridSpec, Option<Bbox>)> {
        Ok((*input, input_extent))
    }

    /// like `Source::time_varying`, for a transform whose own output
    /// depends on the pull time. it ors with the parent's
    fn time_varying(&self) -> bool {
        false
    }

    /// the upstream window needed to compute `out`: widen by kernel halo,
    /// inverse-project across a crs change. build it with
    /// `out.with_window(..)` so the pull time carries upstream, the
    /// engine reasserts it either way
    fn plan(&self, out: &WindowReq) -> Result<WindowReq>;

    fn plan_windows(&self, out: &WindowReq) -> Result<Vec<WindowReq>> {
        Ok(vec![self.plan(out)?])
    }

    fn region(&self) -> Option<Bbox> {
        None
    }

    /// forward image of a dirty region at a given chunk resolution, for
    /// invalidation walks. widen by the halo, project across a crs change
    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        let _ = resolution;
        DirtyArea::Bbox(*dirty)
    }

    fn check_tile_run(&self, out: &WindowReq, input: &Chunk) -> Result<()> {
        let _ = (out, input);
        Ok(())
    }

    /// produce exactly the `out` grid from an input chunk covering at
    /// least `plan(out)`
    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk>;

    fn compute_windows(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk> {
        self.compute(out, &inputs[0])
    }
}

pub struct FaninInput {
    pub caps: Caps,
    pub area: InputArea,
}

pub trait Fanin: Send + Sync {
    /// applies to every input link, and the input links agree with each
    /// other on the fields it couples: every field under `Identity`, the
    /// passthrough fields under `Derived`, whose output pattern pins the
    /// rest the way a transform's does. `Identity` is the usual choice
    fn constraint(&self) -> Constraint;

    /// like `Source::identity`, the element's parameters
    fn identity(&self) -> String;

    /// called once after the solve with the fixated caps, grid and extent of
    /// every input link, wiring order, and the output link
    fn configure(&mut self, inputs: &[FaninInput], output: &Caps) -> Result<()> {
        let _ = (inputs, output);
        Ok(())
    }

    /// output grid given the input grids, the finest input by default
    fn output_grid(&self, inputs: &[GridSpec]) -> GridSpec {
        *inputs
            .iter()
            .min_by(|a, b| a.base_resolution.total_cmp(&b.base_resolution))
            .expect("fanin has inputs")
    }

    fn output_extent(&self, inputs: &[FaninInput]) -> Option<Bbox> {
        inputs
            .iter()
            .map(|input| input.area.extent)
            .reduce(|a, b| a.zip(b).map(|(a, b)| a.union(&b)))
            .flatten()
    }

    /// like `Source::time_varying`, ored with every input's
    fn time_varying(&self) -> bool {
        false
    }

    fn plans_own_time(&self) -> bool {
        false
    }

    /// the window needed from input `k` to compute `out`
    fn plan(&self, out: &WindowReq, k: usize) -> WindowReq {
        let _ = k;
        *out
    }

    /// forward image of a dirty region arriving from any input
    fn spread(&self, dirty: &Bbox, resolution: f64) -> Bbox {
        let _ = resolution;
        *dirty
    }

    /// produce exactly the `out` grid from one chunk per input, wiring
    /// order, each covering at least `plan(out, k)` on its own alignment
    fn compute(&self, out: &WindowReq, inputs: &[Chunk]) -> Result<Chunk>;
}
