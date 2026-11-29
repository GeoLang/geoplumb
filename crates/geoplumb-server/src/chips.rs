use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::{Dtype, RasterCaps, ValueKind};
use geoplumb::export::{ExportGrid, write_cog};
use geoplumb::random::{cell_hash, splitmix64};
use geoplumb::resample::resample_to_grid;
use geoplumb::{Caps, Engine, NodeId, TimeInterval, WindowReq};
use serde_json::json;
use tempfile::NamedTempFile;
use terrano_core::Raster;

use crate::DEFAULT_CACHE_BYTES;
use crate::cli::read_layer_file;
use crate::export::{ExportQuery, Plan, engine_onto_grid};
use crate::{DEFAULT_GPU_CACHE_BYTES, build_layer_graph, open_cuda_graphs};

#[derive(Debug, Clone, Copy)]
pub enum Sampling {
    Grid,
    Random { count: usize },
    Balanced { count: usize },
}

pub struct ChipsQuery {
    pub image: String,
    pub label: String,
    pub window: ExportQuery,
    pub size: usize,
    pub sampling: Sampling,
    pub seed: u64,
    pub validation: f64,
    pub block: usize,
}

pub struct ChipsWritten {
    pub train: usize,
    pub validation: usize,
}

struct LayerEngine {
    engine: Arc<Engine>,
    node: NodeId,
    caps: RasterCaps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Split {
    Train,
    Validation,
}

impl Split {
    fn directory(self) -> &'static str {
        match self {
            Split::Train => "train",
            Split::Validation => "validation",
        }
    }
}

#[derive(Default, Clone, Copy)]
struct RunningMoments {
    count: u64,
    mean: f64,
    squared_deviations: f64,
}

impl RunningMoments {
    // welford's update avoids the cancellation a sum of squares suffers
    fn add(&mut self, value: f64) {
        self.count += 1;
        let delta = value - self.mean;
        self.mean += delta / self.count as f64;
        self.squared_deviations += delta * (value - self.mean);
    }

    fn standard_deviation(&self) -> f64 {
        (self.squared_deviations / self.count as f64).sqrt()
    }
}

fn unit_interval(seed: u64, a: u64, b: u64) -> f64 {
    let bits = cell_hash(seed, a, b);
    (bits >> 11) as f64 / (1u64 << 53) as f64
}

fn shuffled(mut cells: Vec<(usize, usize)>, seed: u64) -> Vec<(usize, usize)> {
    let mut state = seed;
    for i in (1..cells.len()).rev() {
        state = splitmix64(state);
        let j = (state % (i as u64 + 1)) as usize;
        cells.swap(i, j);
    }
    cells
}

fn cell_grid(plan: &Plan, size: usize, (col, row): (usize, usize)) -> ExportGrid {
    ExportGrid {
        origin_x: plan.grid.origin_x + (col * size) as f64 * plan.grid.pixel_size,
        origin_y: plan.grid.origin_y - (row * size) as f64 * plan.grid.pixel_size,
        pixel_size: plan.grid.pixel_size,
        cols: size,
        rows: size,
    }
}

fn class_pixels_of(codes: &[f64]) -> BTreeMap<i64, u64> {
    let mut classes = BTreeMap::new();
    for code in codes.iter().filter(|code| !code.is_nan()) {
        *classes.entry(*code as i64).or_default() += 1;
    }
    classes
}

struct LabelledCell {
    cell: (usize, usize),
    class_pixels: BTreeMap<i64, u64>,
}

enum CellOrder {
    Fixed(std::vec::IntoIter<(usize, usize)>),
    RarestClassFirst(Vec<LabelledCell>),
}

impl CellOrder {
    fn next(&mut self, written_class_pixels: &BTreeMap<i64, u64>) -> Option<(usize, usize)> {
        match self {
            CellOrder::Fixed(cells) => cells.next(),
            CellOrder::RarestClassFirst(candidates) => {
                let written = |code: &i64| written_class_pixels.get(code).copied().unwrap_or(0);
                let rarest = candidates
                    .iter()
                    .flat_map(|candidate| candidate.class_pixels.keys())
                    .min_by_key(|code| (written(code), **code))?;
                let pixels_of_rarest =
                    |candidate: &LabelledCell| candidate.class_pixels.get(rarest).copied();
                let richest = candidates
                    .iter()
                    .enumerate()
                    .max_by_key(|(index, candidate)| {
                        (pixels_of_rarest(candidate), std::cmp::Reverse(*index))
                    })
                    .map(|(index, _)| index)?;
                Some(candidates.remove(richest).cell)
            }
        }
    }
}

async fn labelled_cells(
    label: &LayerEngine,
    plan: &Plan,
    size: usize,
    cells: Vec<(usize, usize)>,
) -> Result<Vec<LabelledCell>, String> {
    let mut labelled = Vec::new();
    for cell in cells {
        let labels = exact_bands(label, &cell_grid(plan, size, cell), plan.time).await?;
        let class_pixels = class_pixels_of(labels[0].data());
        if !class_pixels.is_empty() {
            labelled.push(LabelledCell { cell, class_pixels });
        }
    }
    Ok(labelled)
}

fn layer_engine(
    layers: &Path,
    name: &str,
    window: &ExportQuery,
) -> Result<(LayerEngine, Plan), String> {
    let (layer_config, layer_file) = read_layer_file(layers, name)?;
    let cuda_graphs = open_cuda_graphs(&layer_file, DEFAULT_GPU_CACHE_BYTES)?;
    let layer_graph = build_layer_graph(&layer_config, &layer_file, None, cuda_graphs.as_ref())
        .map_err(|e| format!("layer {name}: {e}"))?;
    let plan = Plan::from_query(window, layer_graph.chain_crs)?;
    let (engine, node) = engine_onto_grid(layer_graph, &plan, DEFAULT_CACHE_BYTES)?;
    let Caps::Raster(caps) = engine.caps(node).clone() else {
        return Err(format!("layer {name} does not end in a raster"));
    };
    Ok((
        LayerEngine {
            engine: Arc::new(engine),
            node,
            caps,
        },
        plan,
    ))
}

fn check_label_caps(name: &str, caps: &RasterCaps) -> Result<(), String> {
    let integer = !matches!(caps.dtypes.band(0), Dtype::F32 | Dtype::F64);
    let categorical = caps.value_kinds.band(0) == ValueKind::Categorical;
    if caps.bands != 1 || !integer || !categorical {
        return Err(format!(
            "label layer {name} needs one categorical band of an integer dtype, it ends in {} \
             bands of {:?}, {:?}",
            caps.bands, caps.dtypes, caps.value_kinds
        ));
    }
    Ok(())
}

async fn exact_bands(
    layer: &LayerEngine,
    grid: &ExportGrid,
    time: Option<TimeInterval>,
) -> Result<Vec<Raster>, String> {
    let bbox = grid.bbox();
    let request = WindowReq {
        bbox,
        resolution: grid.pixel_size,
        time,
    };
    let pulled = layer
        .engine
        .pull(layer.node, request)
        .await
        .map_err(|e| e.to_string())?;
    let raster = pulled.raster().map_err(|e| e.to_string())?;
    let exact = resample_to_grid(raster, &bbox, grid.cols, grid.rows, &layer.caps.value_kinds);
    Ok(exact.bands.into_rasters())
}

async fn write_chip(
    layer: &LayerEngine,
    grid: ExportGrid,
    time: Option<TimeInterval>,
    path: &Path,
) -> Result<(), String> {
    let directory = path.parent().expect("chip paths sit in a split directory");
    let file = NamedTempFile::new_in(directory)
        .map_err(|e| format!("no temp file in {}: {e}", directory.display()))?;
    let file = write_cog(Arc::clone(&layer.engine), layer.node, grid, time, file)
        .await
        .map_err(|e| e.to_string())?;
    file.persist(path)
        .map_err(|e| format!("{}: {}", path.display(), e.error))?;
    Ok(())
}

fn create_directories(output: &Path) -> Result<(), String> {
    let is_empty_or_missing = match std::fs::read_dir(output) {
        Ok(mut entries) => entries.next().is_none(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => true,
        Err(e) => return Err(format!("{}: {e}", output.display())),
    };
    if !is_empty_or_missing {
        return Err(format!(
            "{} is not empty, chips go into a new directory",
            output.display()
        ));
    }
    for split in [Split::Train, Split::Validation] {
        for kind in ["images", "labels"] {
            let directory = output.join(split.directory()).join(kind);
            std::fs::create_dir_all(&directory)
                .map_err(|e| format!("{}: {e}", directory.display()))?;
        }
    }
    Ok(())
}

pub async fn write_chips(
    layers: &Path,
    query: ChipsQuery,
    output: &Path,
) -> Result<ChipsWritten, String> {
    if query.size == 0 || query.block == 0 {
        return Err("--size and --block must be at least 1".into());
    }
    if !(0.0..=1.0).contains(&query.validation) {
        return Err(format!(
            "--validation {} is not a fraction from 0 to 1",
            query.validation
        ));
    }
    let layers_path = layers.to_path_buf();
    let (image_name, label_name) = (query.image.clone(), query.label.clone());
    let window = query.window.clone();
    // opening sources blocks: a stac layer searches its anchor bbox and a cog layer reads a file header
    let (image, label, plan) = tokio::task::spawn_blocking(move || {
        let (image, plan) = layer_engine(&layers_path, &image_name, &window)?;
        let (label, _) = layer_engine(&layers_path, &label_name, &window)?;
        check_label_caps(&label_name, &label.caps)?;
        Ok::<_, String>((image, label, plan))
    })
    .await
    .map_err(|e| e.to_string())??;
    create_directories(output)?;

    let size = query.size;
    let cells_across = plan.grid.cols / size;
    let cells_down = plan.grid.rows / size;
    if cells_across == 0 || cells_down == 0 {
        return Err(format!(
            "the window is {} by {} px, smaller than one {size} px chip",
            plan.grid.cols, plan.grid.rows
        ));
    }
    let all_cells: Vec<(usize, usize)> = (0..cells_down)
        .flat_map(|row| (0..cells_across).map(move |col| (col, row)))
        .collect();
    let (mut cells, wanted) = match query.sampling {
        Sampling::Grid => (CellOrder::Fixed(all_cells.into_iter()), usize::MAX),
        Sampling::Random { count } => (
            CellOrder::Fixed(shuffled(all_cells, query.seed).into_iter()),
            count,
        ),
        Sampling::Balanced { count } => {
            let candidates = shuffled(all_cells, query.seed);
            let labelled = labelled_cells(&label, &plan, size, candidates).await?;
            (CellOrder::RarestClassFirst(labelled), count)
        }
    };

    let mut moments = vec![RunningMoments::default(); usize::from(image.caps.bands)];
    let mut class_pixels: BTreeMap<i64, u64> = BTreeMap::new();
    let mut written_class_pixels: BTreeMap<i64, u64> = BTreeMap::new();
    let mut index_lines = String::new();
    let mut written = ChipsWritten {
        train: 0,
        validation: 0,
    };
    while written.train + written.validation < wanted {
        let Some((col, row)) = cells.next(&written_class_pixels) else {
            break;
        };
        let grid = cell_grid(&plan, size, (col, row));
        let labels = exact_bands(&label, &grid, plan.time).await?;
        let chip_classes = class_pixels_of(labels[0].data());
        if chip_classes.is_empty() {
            continue;
        }
        let bands = exact_bands(&image, &grid, plan.time).await?;
        if bands
            .iter()
            .any(|band| band.data().iter().any(|v| v.is_nan()))
        {
            continue;
        }
        let block_col = (col / query.block) as u64;
        let block_row = (row / query.block) as u64;
        let split = if unit_interval(query.seed, block_col, block_row) < query.validation {
            Split::Validation
        } else {
            Split::Train
        };

        for (code, count) in &chip_classes {
            *written_class_pixels.entry(*code).or_default() += count;
        }
        if split == Split::Train {
            for (band, band_moments) in bands.iter().zip(moments.iter_mut()) {
                for value in band.data() {
                    band_moments.add(*value);
                }
            }
            for (code, count) in &chip_classes {
                *class_pixels.entry(*code).or_default() += count;
            }
        }

        let id = format!("{col}_{row}");
        let split_directory = output.join(split.directory());
        write_chip(
            &image,
            grid,
            plan.time,
            &split_directory.join("images").join(format!("{id}.tif")),
        )
        .await?;
        write_chip(
            &label,
            grid,
            plan.time,
            &split_directory.join("labels").join(format!("{id}.tif")),
        )
        .await?;
        let bbox = grid.bbox();
        let line = json!({
            "id": id,
            "split": split.directory(),
            "bbox": [bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y],
            "crs": plan.crs.to_string(),
            "class_pixels": class_counts(&chip_classes),
        });
        index_lines.push_str(&line.to_string());
        index_lines.push('\n');
        match split {
            Split::Train => written.train += 1,
            Split::Validation => written.validation += 1,
        }
    }

    let stats = json!({
        "crs": plan.crs.to_string(),
        "resolution": plan.grid.pixel_size,
        "size": size,
        "chips": { "train": written.train, "validation": written.validation },
        "mean": moments.iter().map(|m| m.mean).collect::<Vec<_>>(),
        "std": moments.iter().map(RunningMoments::standard_deviation).collect::<Vec<_>>(),
        "class_pixels": class_counts(&class_pixels),
    });
    write_text(&output.join("chips.jsonl"), &index_lines)?;
    write_text(
        &output.join("stats.json"),
        &serde_json::to_string_pretty(&stats).expect("stats serialize"),
    )?;
    Ok(written)
}

fn class_counts(classes: &BTreeMap<i64, u64>) -> serde_json::Map<String, serde_json::Value> {
    classes
        .iter()
        .map(|(code, count)| (code.to_string(), json!(count)))
        .collect()
}

fn write_text(path: &Path, text: &str) -> Result<(), String> {
    std::fs::write(path, text).map_err(|e| format!("{}: {e}", path.display()))
}
