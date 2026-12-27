//! pull dag: transforms have one upstream, fanin nodes several, fan-out is
//! several nodes sharing one parent. nodes are added parents-first, but
//! auto-plugged reprojects are appended after their consumers, so walk in
//! `topo_order`, not index order

use std::sync::Arc;

use crate::caps::Caps;
#[cfg(feature = "cuda")]
use crate::cuda::CudaDevice;
use crate::element::{Adapter, Fanin, Source, StoredCells, Transform};
use crate::error::{Error, Result};
#[cfg(feature = "wgpu")]
use crate::gpu::GpuContext;
use crate::solver;
use terrano_core::SunPosition;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct NodeId(pub(crate) usize);

pub(crate) enum Node {
    Source(Arc<dyn Source>),
    Transform {
        parent: NodeId,
        element: Box<dyn Transform>,
    },
    Fanin {
        parents: Vec<NodeId>,
        element: Box<dyn Fanin>,
    },
}

pub struct Graph {
    pub(crate) nodes: Vec<Node>,
    pub(crate) adapters: Vec<Adapter>,
    pub(crate) gpu_budget_bytes: Option<usize>,
    #[cfg(feature = "cuda")]
    cuda_device: Option<Arc<CudaDevice>>,
}

impl Default for Graph {
    fn default() -> Self {
        Graph::new()
    }
}

impl Graph {
    pub fn new() -> Self {
        Graph {
            nodes: Vec::new(),
            adapters: crate::elements::default_adapters(),
            gpu_budget_bytes: None,
            #[cfg(feature = "cuda")]
            cuda_device: None,
        }
    }

    #[cfg(feature = "wgpu")]
    pub fn with_gpu(context: Arc<GpuContext>, gpu_budget_bytes: usize) -> Graph {
        let mut graph = Graph::new();
        graph.register_adapter(crate::elements::Upload::adapter(context));
        graph.register_adapter(crate::elements::Download::adapter());
        graph.gpu_budget_bytes = Some(gpu_budget_bytes);
        graph
    }

    #[cfg(feature = "cuda")]
    pub fn with_cuda(device: Arc<CudaDevice>, gpu_budget_bytes: usize) -> Graph {
        let mut graph = Graph::new();
        graph.register_adapter(crate::elements::CudaUpload::adapter(device.clone()));
        graph.register_adapter(crate::elements::CudaDownload::adapter());
        graph.gpu_budget_bytes = Some(gpu_budget_bytes);
        graph.cuda_device = Some(device);
        graph
    }

    #[cfg(feature = "cuda")]
    pub fn cuda_device(&self) -> Option<&Arc<CudaDevice>> {
        self.cuda_device.as_ref()
    }

    pub fn gpu_budget_bytes(&self) -> Option<usize> {
        self.gpu_budget_bytes
    }

    /// offer another transform to the solver for auto-plugging
    pub fn register_adapter(&mut self, adapter: Adapter) {
        self.adapters.push(adapter);
    }

    pub fn add_source(&mut self, source: Box<dyn Source>) -> NodeId {
        self.add_shared_source(Arc::from(source))
    }

    pub fn add_shared_source(&mut self, source: Arc<dyn Source>) -> NodeId {
        self.nodes.push(Node::Source(source));
        NodeId(self.nodes.len() - 1)
    }

    /// panics if `parent` is not a node of this graph
    pub fn add_transform(&mut self, parent: NodeId, element: Box<dyn Transform>) -> NodeId {
        assert!(parent.0 < self.nodes.len(), "unknown parent node");
        self.nodes.push(Node::Transform { parent, element });
        NodeId(self.nodes.len() - 1)
    }

    /// panics on fewer than two parents or a parent not of this graph
    pub fn add_fanin(&mut self, parents: &[NodeId], element: Box<dyn Fanin>) -> NodeId {
        assert!(parents.len() >= 2, "fanin needs at least two inputs");
        assert!(
            parents.iter().all(|p| p.0 < self.nodes.len()),
            "unknown parent node"
        );
        self.nodes.push(Node::Fanin {
            parents: parents.to_vec(),
            element,
        });
        NodeId(self.nodes.len() - 1)
    }

    pub fn raster_bands(&mut self, node: NodeId) -> Result<u16> {
        match &solver::solve(self)?[node.0] {
            Caps::Raster(caps) => Ok(caps.bands),
            _ => Err(Error::Kind("raster")),
        }
    }

    pub fn sun_positions(&self, node: NodeId) -> Vec<SunPosition> {
        let mut positions: Vec<SunPosition> = match &self.nodes[node.0] {
            Node::Source(source) => source.sun_position().into_iter().collect(),
            Node::Transform { .. } | Node::Fanin { .. } => self
                .parents(node)
                .into_iter()
                .flat_map(|parent| self.sun_positions(parent))
                .collect(),
        };
        positions.dedup();
        positions
    }

    pub fn stored_cells(&self, node: NodeId) -> Option<StoredCells> {
        match &self.nodes[node.0] {
            Node::Source(source) => source.stored_cells(),
            Node::Transform { .. } | Node::Fanin { .. } => None,
        }
    }

    pub(crate) fn parents(&self, id: NodeId) -> Vec<NodeId> {
        match &self.nodes[id.0] {
            Node::Source(_) => Vec::new(),
            Node::Transform { parent, .. } => vec![*parent],
            Node::Fanin { parents, .. } => parents.clone(),
        }
    }

    pub(crate) fn children(&self, id: NodeId) -> Vec<NodeId> {
        self.nodes
            .iter()
            .enumerate()
            .filter_map(|(i, n)| match n {
                Node::Transform { parent, .. } if *parent == id => Some(NodeId(i)),
                Node::Fanin { parents, .. } if parents.contains(&id) => Some(NodeId(i)),
                _ => None,
            })
            .collect()
    }

    pub(crate) fn len(&self) -> usize {
        self.nodes.len()
    }

    /// parents-first order. the graph is acyclic by construction: an added
    /// node only points at existing nodes, and a splice points the new node
    /// at the old parent
    pub(crate) fn topo_order(&self) -> Vec<usize> {
        let n = self.nodes.len();
        let mut order = Vec::with_capacity(n);
        let mut placed = vec![false; n];
        while order.len() < n {
            let before = order.len();
            for i in 0..n {
                if !placed[i] && self.parents(NodeId(i)).iter().all(|p| placed[p.0]) {
                    placed[i] = true;
                    order.push(i);
                }
            }
            assert!(order.len() > before, "graph has a cycle");
        }
        order
    }
}
