use std::sync::Arc;

use super::{DisjointSets, PixelSums, PixelWindow, SegmentationParameters, TileEdge, Tiles};
use crate::chunk::RasterChunk;
use crate::elements::MeanShift;
use crate::elements::mean_shift::{BandValues, Neighbours, Reach};
use crate::engine::{Engine, offload};
use crate::error::Result;
use crate::graph::NodeId;
use crate::window::{Bbox, TimeInterval, WindowReq};

const NARROW_MARGIN_RADII: u32 = 8;

#[derive(Default)]
pub(super) struct Edge {
    numbers: Vec<u32>,
    modes: Vec<f32>,
}

pub(super) struct TileParts {
    pub(super) numbers: Vec<u32>,
    pub(super) sums: PixelSums,
    pub(super) top: Edge,
    pub(super) bottom: Edge,
    pub(super) left: Edge,
    pub(super) right: Edge,
}

#[derive(Clone, Copy)]
pub(super) struct Similarity {
    range: f64,
    radius: f64,
    bands: usize,
}

impl Similarity {
    pub(super) fn new(parameters: &SegmentationParameters, bands: usize) -> Similarity {
        // otb's LargeScaleMeanShift compares at half of its search radius and range
        Similarity {
            range: parameters.range / 2.0,
            radius: f64::from(parameters.radius) / 2.0,
            bands,
        }
    }

    fn mode_length(&self) -> usize {
        self.bands + 2
    }

    fn same_segment(&self, first: &[f32], second: &[f32]) -> bool {
        let distance = |first: &[f32], second: &[f32]| {
            first
                .iter()
                .zip(second)
                .map(|(first, second)| (f64::from(*first) - f64::from(*second)).powi(2))
                .sum::<f64>()
                .sqrt()
        };
        let (first_values, first_move) = first.split_at(self.bands);
        let (second_values, second_move) = second.split_at(self.bands);
        distance(first_values, second_values) < self.range
            && distance(first_move, second_move) < self.radius
    }

    pub(super) fn join_edges(&self, sets: &mut DisjointSets, before: &TileEdge, after: &TileEdge) {
        let numbers = before.edge.numbers.iter().zip(&after.edge.numbers);
        let modes = before
            .edge
            .modes
            .chunks_exact(self.mode_length())
            .zip(after.edge.modes.chunks_exact(self.mode_length()));
        for ((first, second), (first_mode, second_mode)) in numbers.zip(modes) {
            if *first != 0 && *second != 0 && self.same_segment(first_mode, second_mode) {
                sets.join(first + before.parts_before, second + after.parts_before);
            }
        }
    }
}

// where the search from each pixel ended, filled over reads with wider and wider margins
pub(super) struct TileModes {
    modes: Vec<f32>,
    // pixels whose search went past the cells read so far
    unfinished: Vec<usize>,
}

impl TileModes {
    fn new(window: PixelWindow, bands: usize) -> TileModes {
        let pixels = window.width * window.height;
        TileModes {
            modes: vec![f32::NAN; pixels * (bands + 2)],
            unfinished: (0..pixels).collect(),
        }
    }
}

fn connected_parts(
    chunk: &RasterChunk,
    tiles: &Tiles,
    window: PixelWindow,
    modes: &[f32],
    similarity: &Similarity,
) -> Result<TileParts> {
    let (width, height) = (window.width, window.height);
    let length = similarity.mode_length();
    let mode = |pixel: usize| &modes[pixel * length..(pixel + 1) * length];
    let mut sets = DisjointSets::new(width * height);
    for pixel in 0..width * height {
        if pixel % width > 0 && similarity.same_segment(mode(pixel - 1), mode(pixel)) {
            sets.join(pixel as u32 - 1, pixel as u32);
        }
        if pixel >= width && similarity.same_segment(mode(pixel - width), mode(pixel)) {
            sets.join((pixel - width) as u32, pixel as u32);
        }
    }
    let values = chunk.crop_to(&tiles.bbox(window, 0));
    let bands: Vec<_> = values
        .bands
        .bands()
        .iter()
        .map(|band| band.to_raster())
        .collect::<core::result::Result<_, _>>()?;
    let mut sums = PixelSums::new(bands.len(), 1);
    let mut numbers = vec![0u32; width * height];
    for pixel in 0..width * height {
        if mode(pixel)[0].is_nan() {
            continue;
        }
        let root = sets.root(pixel as u32) as usize;
        if root == pixel {
            let number = sums.rows();
            numbers[pixel] = number as u32;
            sums.resize(number + 1);
            let (column, row) = (window.column + pixel % width, window.row + pixel / width);
            sums.first_pixels[number] = (row * tiles.image.cols + column) as u64;
        }
        numbers[pixel] = numbers[root];
        let number = numbers[root] as usize;
        sums.pixels[number] += 1;
        for (band, values) in bands.iter().enumerate() {
            let value = values.data()[pixel];
            sums.sums[number * bands.len() + band] += value;
            sums.squares[number * bands.len() + band] += value * value;
        }
    }
    let edge = |pixels: &mut dyn Iterator<Item = usize>| {
        let mut edge = Edge::default();
        for pixel in pixels {
            edge.numbers.push(numbers[pixel]);
            edge.modes.extend_from_slice(mode(pixel));
        }
        edge
    };
    Ok(TileParts {
        top: edge(&mut (0..width)),
        bottom: edge(&mut ((height - 1) * width..height * width)),
        left: edge(&mut (0..height).map(|row| row * width)),
        right: edge(&mut (0..height).map(|row| (row + 1) * width - 1)),
        numbers,
        sums,
    })
}

pub(super) struct TileSearch {
    pub(super) mean_shift: MeanShift,
    pub(super) similarity: Similarity,
    pub(super) tiles: Tiles,
    pub(super) extent: Bbox,
    // 100 radii around a tile of 6 bands are 100 MB at a radius of 5
    pub(super) widest_read: tokio::sync::Mutex<()>,
}

impl TileSearch {
    fn search(
        &self,
        chunk: &RasterChunk,
        window: PixelWindow,
        margin: usize,
        found: &mut TileModes,
    ) -> Result<()> {
        let first_column = window.column.saturating_sub(margin);
        let first_row = window.row.saturating_sub(margin);
        let image = BandValues::new(chunk, Some(self.extent))?;
        let (columns, rows) = (self.tiles.image.cols as i64, self.tiles.image.rows as i64);
        let end_column = (first_column + chunk.width()) as i64;
        let end_row = (first_row + chunk.height()) as i64;
        let is_past_the_margin = |reach: Reach| {
            reach.first_column.max(0) < first_column as i64
                || reach.first_row.max(0) < first_row as i64
                || reach.end_column.min(columns) > end_column
                || reach.end_row.min(rows) > end_row
        };
        let mode_length = self.similarity.mode_length();
        let mut neighbours = Neighbours::default();
        for pixel in std::mem::take(&mut found.unfinished) {
            let column = window.column + pixel % window.width;
            let row = window.row + pixel / window.width;
            neighbours.reach = None;
            let place = (column - first_column, row - first_row);
            let Some(mode) = self.mean_shift.mode(&image, place, &mut neighbours) else {
                continue;
            };
            if neighbours.reach.is_some_and(is_past_the_margin) {
                found.unfinished.push(pixel);
                continue;
            }
            let found = &mut found.modes[pixel * mode_length..(pixel + 1) * mode_length];
            let (values, moved) = found.split_at_mut(image.bands.len());
            for (found, value) in values.iter_mut().zip(&mode.values) {
                *found = *value as f32;
            }
            // otb compares how far the pixels moved, not where they ended
            moved[0] = (mode.position[0] - column as f64) as f32;
            moved[1] = (mode.position[1] - row as f64) as f32;
        }
        Ok(())
    }
}

pub(super) async fn tile_parts(
    engine: &Engine,
    node: NodeId,
    time: Option<TimeInterval>,
    search: &Arc<TileSearch>,
    window: PixelWindow,
) -> Result<TileParts> {
    let farthest = search.mean_shift.farthest_reach();
    let narrow = (NARROW_MARGIN_RADII * search.mean_shift.radius).min(farthest);
    let mut margin = narrow;
    let mut found = TileModes::new(window, search.similarity.bands);
    loop {
        let bbox = search.tiles.bbox(window, margin as usize);
        let request = WindowReq {
            bbox,
            resolution: search.tiles.image.pixel_size,
            time,
        };
        let _alone = match margin == farthest && margin > narrow {
            true => Some(search.widest_read.lock().await),
            false => None,
        };
        let chunk = engine
            .pull(node, request)
            .await?
            .into_raster()?
            .crop_to(&bbox);
        let searching = Arc::clone(search);
        let (searched, parts) = offload(move || -> Result<_> {
            searching.search(&chunk, window, margin as usize, &mut found)?;
            let TileSearch {
                tiles, similarity, ..
            } = &*searching;
            let parts = found
                .unfinished
                .is_empty()
                .then(|| connected_parts(&chunk, tiles, window, &found.modes, similarity));
            Ok((found, parts.transpose()?))
        })
        .await?;
        if let Some(parts) = parts {
            return Ok(parts);
        }
        found = searched;
        assert!(
            margin < farthest,
            "a search reads at most {farthest} pixels away"
        );
        margin = (margin * 4).min(farthest);
    }
}
