use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::{RasterCaps, ValueKind};
use geoplumb::export::{ExportGrid, TiffOptions, write_geotiff};
use geoplumb::random::{cell_hash, splitmix64};
use geoplumb::resample::resample_to_grid;
use geoplumb::{Caps, Crs, Engine, NodeId, TimeInterval, WindowReq};
use serde_json::json;
use tempfile::NamedTempFile;
use terrano_core::Raster;

use crate::DEFAULT_CACHE_BYTES;
use crate::cli::read_layer_file;
use crate::export::{ExportQuery, Plan, engine_onto_grid, refuse_vertical_part};
use crate::output::replace_aux_xml;
use crate::{DEFAULT_GPU_CACHE_BYTES, build_layer_graph, open_cuda_graphs};

#[derive(Debug, Clone, Copy)]
pub enum Sampling {
    Grid,
    Random { count: usize },
    Balanced { count: usize },
}

#[derive(Clone)]
pub struct ChipLayersQuery {
    pub image: String,
    pub label: String,
    pub window: ExportQuery,
    pub size: usize,
}

#[derive(Clone)]
pub struct ChipsQuery {
    pub layers: ChipLayersQuery,
    pub sampling: Sampling,
    pub seed: u64,
    pub validation: f64,
    pub block: usize,
}

#[derive(Debug, Clone, Copy)]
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
pub enum Split {
    Train,
    Validation,
}

impl Split {
    pub fn directory(self) -> &'static str {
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
    layers: &ChipLayers,
    cells: Vec<(usize, usize)>,
) -> Result<Vec<LabelledCell>, String> {
    let mut labelled = Vec::new();
    for cell in cells {
        let class_pixels = class_pixels_of(layers.read_label(cell).await?.data());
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
    refuse_vertical_part(&window.crs)?;
    let plan = Plan::from_query(window, &layer_graph.chain_crs)?;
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

pub(crate) fn check_class_band(name: &str, caps: &RasterCaps) -> Result<(), String> {
    let integer = !caps.dtypes.band(0).format().is_float();
    let categorical = caps.value_kinds.band(0) == ValueKind::Categorical;
    if caps.bands != 1 || !integer || !categorical {
        return Err(format!(
            "layer {name} needs one categorical band of an integer dtype, it ends in {} \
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
    let exact = resample_to_grid(
        &raster.cropped_to_extent(layer.engine.data_bounds(layer.node)),
        &bbox,
        grid.cols,
        grid.rows,
        &layer.caps.value_kinds,
    );
    exact
        .and_then(|exact| exact.bands.into_rasters())
        .map_err(|e| e.to_string())
}

pub struct ChipLayers {
    image: LayerEngine,
    label: LayerEngine,
    plan: Plan,
    size: usize,
}

impl ChipLayers {
    pub fn open(layers: &Path, query: &ChipLayersQuery) -> Result<ChipLayers, String> {
        if query.size == 0 {
            return Err("--size must be at least 1".into());
        }
        let (image, plan) = layer_engine(layers, &query.image, &query.window)?;
        let (label, _) = layer_engine(layers, &query.label, &query.window)?;
        check_class_band(&query.label, &label.caps)?;
        let size = query.size;
        if plan.grid.cols / size == 0 || plan.grid.rows / size == 0 {
            return Err(format!(
                "the window is {} by {} px, smaller than one {size} px chip",
                plan.grid.cols, plan.grid.rows
            ));
        }
        Ok(ChipLayers {
            image,
            label,
            plan,
            size,
        })
    }

    pub fn crs(&self) -> &Crs {
        &self.plan.crs
    }

    pub fn grid(&self, cell: (usize, usize)) -> ExportGrid {
        cell_grid(&self.plan, self.size, cell)
    }

    fn cells(&self) -> Vec<(usize, usize)> {
        let cells_across = self.plan.grid.cols / self.size;
        (0..self.plan.grid.rows / self.size)
            .flat_map(|row| (0..cells_across).map(move |col| (col, row)))
            .collect()
    }

    pub async fn read_label(&self, cell: (usize, usize)) -> Result<Raster, String> {
        let mut bands = exact_bands(&self.label, &self.grid(cell), self.plan.time).await?;
        Ok(bands.remove(0))
    }

    pub async fn read_image(&self, cell: (usize, usize)) -> Result<Vec<Raster>, String> {
        exact_bands(&self.image, &self.grid(cell), self.plan.time).await
    }
}

pub struct Chip {
    pub cell: (usize, usize),
    pub split: Split,
    pub class_pixels: BTreeMap<i64, u64>,
}

impl Chip {
    pub fn id(&self) -> String {
        let (col, row) = self.cell;
        format!("{col}_{row}")
    }
}

pub struct ChipStats {
    pub chips: ChipsWritten,
    pub mean: Vec<f64>,
    pub standard_deviation: Vec<f64>,
    pub class_pixels: BTreeMap<i64, u64>,
}

pub struct ChipSampler<'a> {
    layers: &'a ChipLayers,
    seed: u64,
    validation: f64,
    block: usize,
    cells: CellOrder,
    wanted: usize,
    taken: ChipsWritten,
    taken_class_pixels: BTreeMap<i64, u64>,
    train_moments: Vec<RunningMoments>,
    train_class_pixels: BTreeMap<i64, u64>,
}

impl<'a> ChipSampler<'a> {
    pub async fn new(
        layers: &'a ChipLayers,
        query: &ChipsQuery,
    ) -> Result<ChipSampler<'a>, String> {
        if query.block == 0 {
            return Err("--block must be at least 1".into());
        }
        if !(0.0..=1.0).contains(&query.validation) {
            return Err(format!(
                "--validation {} is not a fraction from 0 to 1",
                query.validation
            ));
        }
        let all_cells = layers.cells();
        let (cells, wanted) = match query.sampling {
            Sampling::Grid => (CellOrder::Fixed(all_cells.into_iter()), usize::MAX),
            Sampling::Random { count } => (
                CellOrder::Fixed(shuffled(all_cells, query.seed).into_iter()),
                count,
            ),
            Sampling::Balanced { count } => {
                let candidates = shuffled(all_cells, query.seed);
                let labelled = labelled_cells(layers, candidates).await?;
                (CellOrder::RarestClassFirst(labelled), count)
            }
        };
        Ok(ChipSampler {
            layers,
            seed: query.seed,
            validation: query.validation,
            block: query.block,
            cells,
            wanted,
            taken: ChipsWritten {
                train: 0,
                validation: 0,
            },
            taken_class_pixels: BTreeMap::new(),
            train_moments: vec![RunningMoments::default(); usize::from(layers.image.caps.bands)],
            train_class_pixels: BTreeMap::new(),
        })
    }

    pub async fn next_chip(&mut self) -> Result<Option<Chip>, String> {
        while self.taken.train + self.taken.validation < self.wanted {
            let Some(cell) = self.cells.next(&self.taken_class_pixels) else {
                return Ok(None);
            };
            let class_pixels = class_pixels_of(self.layers.read_label(cell).await?.data());
            if class_pixels.is_empty() {
                continue;
            }
            let bands = self.layers.read_image(cell).await?;
            if bands
                .iter()
                .any(|band| band.data().iter().any(|v| v.is_nan()))
            {
                continue;
            }
            let (col, row) = cell;
            let block_col = (col / self.block) as u64;
            let block_row = (row / self.block) as u64;
            let split = if unit_interval(self.seed, block_col, block_row) < self.validation {
                Split::Validation
            } else {
                Split::Train
            };
            for (code, count) in &class_pixels {
                *self.taken_class_pixels.entry(*code).or_default() += count;
            }
            match split {
                Split::Train => {
                    self.taken.train += 1;
                    for (band, band_moments) in bands.iter().zip(self.train_moments.iter_mut()) {
                        for value in band.data() {
                            band_moments.add(*value);
                        }
                    }
                    for (code, count) in &class_pixels {
                        *self.train_class_pixels.entry(*code).or_default() += count;
                    }
                }
                Split::Validation => self.taken.validation += 1,
            }
            return Ok(Some(Chip {
                cell,
                split,
                class_pixels,
            }));
        }
        Ok(None)
    }

    pub fn stats(&self) -> ChipStats {
        ChipStats {
            chips: self.taken,
            mean: self.train_moments.iter().map(|m| m.mean).collect(),
            standard_deviation: self
                .train_moments
                .iter()
                .map(RunningMoments::standard_deviation)
                .collect(),
            class_pixels: self.train_class_pixels.clone(),
        }
    }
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
    let written = write_geotiff(
        Arc::clone(&layer.engine),
        layer.node,
        grid,
        time,
        TiffOptions::DEFLATE_COG,
        file,
    )
    .await
    .map_err(|e| e.to_string())?;
    written
        .tiff
        .persist(path)
        .map_err(|e| format!("{}: {}", path.display(), e.error))?;
    replace_aux_xml(path, written.aux_xml)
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
    let layers_path = layers.to_path_buf();
    let opening_query = query.layers.clone();
    // opening sources blocks: a stac layer searches its anchor bbox and a cog layer reads a file header
    let chip_layers =
        tokio::task::spawn_blocking(move || ChipLayers::open(&layers_path, &opening_query))
            .await
            .map_err(|e| e.to_string())??;
    let mut sampler = ChipSampler::new(&chip_layers, &query).await?;
    create_directories(output)?;
    let mut index_lines = String::new();
    while let Some(chip) = sampler.next_chip().await? {
        let grid = chip_layers.grid(chip.cell);
        let id = chip.id();
        let split_directory = output.join(chip.split.directory());
        write_chip(
            &chip_layers.image,
            grid,
            chip_layers.plan.time,
            &split_directory.join("images").join(format!("{id}.tif")),
        )
        .await?;
        write_chip(
            &chip_layers.label,
            grid,
            chip_layers.plan.time,
            &split_directory.join("labels").join(format!("{id}.tif")),
        )
        .await?;
        let bbox = grid.bbox();
        let line = json!({
            "id": id,
            "split": chip.split.directory(),
            "bbox": [bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y],
            "crs": chip_layers.crs().to_string(),
            "class_pixels": class_counts(&chip.class_pixels),
        });
        index_lines.push_str(&line.to_string());
        index_lines.push('\n');
    }

    let stats = sampler.stats();
    let stats_json = json!({
        "crs": chip_layers.crs().to_string(),
        "resolution": chip_layers.plan.grid.pixel_size,
        "size": chip_layers.size,
        "chips": { "train": stats.chips.train, "validation": stats.chips.validation },
        "mean": stats.mean,
        "std": stats.standard_deviation,
        "class_pixels": class_counts(&stats.class_pixels),
    });
    write_text(&output.join("chips.jsonl"), &index_lines)?;
    write_text(
        &output.join("stats.json"),
        &serde_json::to_string_pretty(&stats_json).expect("stats serialize"),
    )?;
    Ok(stats.chips)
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
