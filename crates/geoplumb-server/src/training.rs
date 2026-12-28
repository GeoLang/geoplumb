use std::path::{Path, PathBuf};

use geoplumb::elements::Reproject;
use geoplumb::training::training_key;
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use crate::{ChainFiles, DEFAULT_CACHE_BYTES};

pub(crate) struct TrainingGrid {
    pub crs: Crs,
    pub origin_x: f64,
    pub origin_y: f64,
    pub resolution: f64,
}

impl TrainingGrid {
    pub(crate) fn of_region(crs: &Crs, region: Bbox, resolution: f64) -> TrainingGrid {
        TrainingGrid {
            crs: crs.clone(),
            origin_x: region.min_x,
            origin_y: region.max_y,
            resolution,
        }
    }
}

#[derive(Serialize, Deserialize)]
pub(crate) struct Trained<Element> {
    pub element: Element,
    pub report: String,
}

pub(crate) struct TrainingChain {
    pub layer_name: String,
    engine: Engine,
    node: NodeId,
    trained_dir: Option<PathBuf>,
}

impl TrainingChain {
    pub(crate) fn new(
        mut graph: Graph,
        image: NodeId,
        layer_name: &str,
        grid: TrainingGrid,
        files: ChainFiles<'_>,
    ) -> Result<TrainingChain, String> {
        let onto_grid = Reproject::onto_grid(
            grid.crs,
            grid.origin_x,
            grid.origin_y,
            grid.resolution,
            None,
        );
        let node = graph.add_transform(image, Box::new(onto_grid));
        TrainingChain::on_grid(graph, node, layer_name, files, DEFAULT_CACHE_BYTES)
    }

    pub(crate) fn on_grid(
        graph: Graph,
        node: NodeId,
        layer_name: &str,
        files: ChainFiles<'_>,
        cache_bytes: usize,
    ) -> Result<TrainingChain, String> {
        let engine = Engine::new(graph, cache_bytes).map_err(|e| e.to_string())?;
        Ok(TrainingChain {
            layer_name: layer_name.to_string(),
            trained_dir: files
                .trained_dir
                .filter(|_| engine.survives_restart(node))
                .map(Path::to_path_buf),
            engine,
            node,
        })
    }

    pub(crate) fn read_or_train<Element: Serialize + DeserializeOwned + Send>(
        &self,
        kind: &str,
        settings: std::fmt::Arguments<'_>,
        train: impl AsyncFnOnce(&Engine, NodeId) -> geoplumb::Result<Trained<Element>> + Send,
    ) -> Result<Trained<Element>, String> {
        let path = match &self.trained_dir {
            None => None,
            Some(dir) => {
                let key = training_key(self.engine.graph_identity(), settings)
                    .map_err(|e| e.to_string())?;
                Some(dir.join(format!("{kind}-{key:016x}.json")))
            }
        };
        if let Some(path) = &path
            && let Some(saved) = read_saved(path)?
        {
            return Ok(saved);
        }
        // engine region ops spawn tokio tasks, which a blocked single-threaded runtime never runs
        let trained = std::thread::scope(|scope| {
            scope
                .spawn(|| {
                    let runtime = tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|e| e.to_string())?;
                    runtime
                        .block_on(train(&self.engine, self.node))
                        .map_err(|e| e.to_string())
                })
                .join()
                .expect("training thread panicked")
        })?;
        if let Some(path) = &path {
            save(path, &trained)?;
        }
        Ok(trained)
    }
}

fn read_saved<Element: DeserializeOwned>(path: &Path) -> Result<Option<Trained<Element>>, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    let saved: Trained<Element> =
        serde_json::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(Some(Trained {
        report: format!("{}, read from {}", saved.report, path.display()),
        ..saved
    }))
}

fn save<Element: Serialize>(path: &Path, trained: &Trained<Element>) -> Result<(), String> {
    let named = |e: &dyn std::fmt::Display| format!("{}: {e}", path.display());
    let directory = path
        .parent()
        .expect("trained files sit in the disk cache directory");
    std::fs::create_dir_all(directory).map_err(|e| named(&e))?;
    let mut file = tempfile::NamedTempFile::new_in(directory).map_err(|e| named(&e))?;
    serde_json::to_writer(&mut file, trained).map_err(|e| named(&e))?;
    file.persist(path).map_err(|e| named(&e.error))?;
    Ok(())
}
