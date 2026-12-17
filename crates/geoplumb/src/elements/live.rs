use std::sync::{Arc, RwLock};

use futures::future::BoxFuture;

use crate::caps::{CapsSet, Constraint};
use crate::chunk::Chunk;
use crate::element::{Source, StoredCells};
use crate::engine::offload;
use crate::error::{Error, Result};
use crate::window::{Bbox, GridSpec, WindowReq};

pub struct OpenedSource {
    pub source: Box<dyn Source>,
    pub extent: Bbox,
}

type Opener = dyn Fn() -> Result<OpenedSource> + Send + Sync;
type Versioner = dyn Fn() -> Result<String> + Send + Sync;

struct Loaded {
    source: Arc<dyn Source>,
    extent: Bbox,
    version: String,
}

struct Watched {
    loaded: RwLock<Loaded>,
    open: Box<Opener>,
    version: Box<Versioner>,
}

pub struct LiveSource {
    watched: Arc<Watched>,
}

fn produced_caps(source: &dyn Source) -> CapsSet {
    match source.constraint() {
        Constraint::Produces(caps) => caps,
        _ => unreachable!("a source constraint is Constraint::Produces"),
    }
}

impl LiveSource {
    pub fn open(
        version: impl Fn() -> Result<String> + Send + Sync + 'static,
        open: impl Fn() -> Result<OpenedSource> + Send + Sync + 'static,
    ) -> Result<LiveSource> {
        let first_version = version()?;
        let opened = open()?;
        Ok(LiveSource {
            watched: Arc::new(Watched {
                loaded: RwLock::new(Loaded {
                    source: Arc::from(opened.source),
                    extent: opened.extent,
                    version: first_version,
                }),
                open: Box::new(open),
                version: Box::new(version),
            }),
        })
    }

    fn current(&self) -> Arc<dyn Source> {
        self.watched.loaded.read().unwrap().source.clone()
    }
}

impl Watched {
    fn reload_if_changed(&self) -> Result<Option<Bbox>> {
        let version = (self.version)()?;
        if version == self.loaded.read().unwrap().version {
            return Ok(None);
        }
        let opened = (self.open)()?;
        let mut loaded = self.loaded.write().unwrap();
        let same_shape = produced_caps(opened.source.as_ref())
            == produced_caps(loaded.source.as_ref())
            && opened.source.grid() == loaded.source.grid()
            && opened.extent == loaded.extent;
        if !same_shape {
            return Err(Error::Source(format!(
                "the reloaded source has other caps, another grid or another extent, {} over \
                 {:?} in place of {:?}, which a running engine cannot take",
                opened.source.identity(),
                opened.extent,
                loaded.extent
            )));
        }
        *loaded = Loaded {
            source: Arc::from(opened.source),
            extent: opened.extent,
            version,
        };
        Ok(Some(opened.extent))
    }
}

impl Source for LiveSource {
    fn constraint(&self) -> Constraint {
        self.current().constraint()
    }

    fn identity(&self) -> String {
        self.current().identity()
    }

    fn identity_names_data_version(&self) -> bool {
        self.current().identity_names_data_version()
    }

    fn grid(&self) -> GridSpec {
        self.current().grid()
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.watched.loaded.read().unwrap().extent)
    }

    fn data_bounds(&self) -> Option<Bbox> {
        self.current().data_bounds()
    }

    fn time_varying(&self) -> bool {
        self.current().time_varying()
    }

    fn stored_cells(&self) -> Option<StoredCells> {
        self.current().stored_cells()
    }

    fn palette(&self) -> Option<Vec<[u16; 3]>> {
        self.current().palette()
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let source = self.current();
        Box::pin(async move { source.read(req).await })
    }

    fn refresh(&self) -> BoxFuture<'_, Result<Option<Bbox>>> {
        let watched = self.watched.clone();
        // the version check and the reopen read a file or send a request, which blocks
        Box::pin(offload(move || watched.reload_if_changed()))
    }
}
