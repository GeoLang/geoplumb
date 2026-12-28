mod classes;
mod part_file;
mod parts;
mod raster;
mod small_segments;

use std::fs::File;
use std::num::NonZeroUsize;
use std::sync::Arc;

use futures::StreamExt;

use crate::caps::Crs;
use crate::elements::MeanShift;
use crate::engine::{Engine, align_outward};
use crate::error::{Error, Result};
use crate::export::ExportGrid;
use crate::graph::NodeId;
use crate::window::{Bbox, TimeInterval};

pub use classes::{
    AreaLabels, LabelOfSegment, LabelledSegments, SegmentClasses, SegmentOfTwoClasses,
    classified_segments, classify_segments, labelled_segments, samples_of_segments,
};
use part_file::PartFile;
use parts::{Edge, Similarity, TileSearch, tile_parts};
pub use raster::{segment_class_source, segment_number_source};
use small_segments::{merge_small_segments, small_segment_neighbours};

fn segmentation_error(message: impl std::fmt::Display) -> Error {
    Error::Segmentation(message.to_string())
}

#[derive(Debug, Clone, Copy)]
pub struct SegmentationParameters {
    pub radius: u32,
    pub range: f64,
    pub min_size: u32,
    pub tile_pixels: usize,
    // before small segments are merged, which memory grows with
    pub most_segments: u32,
}

#[derive(Debug, Clone, Copy)]
struct PixelWindow {
    column: usize,
    row: usize,
    width: usize,
    height: usize,
}

#[derive(Debug, Clone, Copy)]
struct Tiles {
    image: ExportGrid,
    tile_pixels: usize,
}

impl Tiles {
    fn columns(&self) -> usize {
        self.image.cols.div_ceil(self.tile_pixels)
    }

    fn count(&self) -> usize {
        self.columns() * self.image.rows.div_ceil(self.tile_pixels)
    }

    fn window(&self, tile: usize) -> PixelWindow {
        let column = tile % self.columns() * self.tile_pixels;
        let row = tile / self.columns() * self.tile_pixels;
        PixelWindow {
            column,
            row,
            width: (self.image.cols - column).min(self.tile_pixels),
            height: (self.image.rows - row).min(self.tile_pixels),
        }
    }

    fn bbox(&self, window: PixelWindow, margin: usize) -> Bbox {
        let first_column = window.column.saturating_sub(margin);
        let first_row = window.row.saturating_sub(margin);
        let end_column = (window.column + window.width + margin).min(self.image.cols);
        let end_row = (window.row + window.height + margin).min(self.image.rows);
        let x = |column: usize| self.image.origin_x + column as f64 * self.image.pixel_size;
        let y = |row: usize| self.image.origin_y - row as f64 * self.image.pixel_size;
        Bbox::new(x(first_column), y(end_row), x(end_column), y(first_row))
    }
}

struct DisjointSets {
    parents: Vec<u32>,
}

impl DisjointSets {
    fn new(count: usize) -> DisjointSets {
        DisjointSets {
            parents: (0..count as u32).collect(),
        }
    }

    fn root(&mut self, mut member: u32) -> u32 {
        while self.parents[member as usize] != member {
            let grandparent = self.parents[self.parents[member as usize] as usize];
            self.parents[member as usize] = grandparent;
            member = grandparent;
        }
        member
    }

    fn join(&mut self, first: u32, second: u32) {
        let (first, second) = (self.root(first), self.root(second));
        self.parents[first.max(second) as usize] = first.min(second);
    }
}

struct PixelSums {
    bands: usize,
    first_pixels: Vec<u64>,
    pixels: Vec<u64>,
    sums: Vec<f64>,
    squares: Vec<f64>,
}

impl PixelSums {
    fn new(bands: usize, rows: usize) -> PixelSums {
        let mut sums = PixelSums {
            bands,
            first_pixels: Vec::new(),
            pixels: Vec::new(),
            sums: Vec::new(),
            squares: Vec::new(),
        };
        sums.resize(rows);
        sums
    }

    fn rows(&self) -> usize {
        self.pixels.len()
    }

    fn resize(&mut self, rows: usize) {
        self.first_pixels.resize(rows, u64::MAX);
        self.pixels.resize(rows, 0);
        self.sums.resize(rows * self.bands, 0.0);
        self.squares.resize(rows * self.bands, 0.0);
    }

    fn band_sums(&self, row: usize) -> &[f64] {
        &self.sums[row * self.bands..(row + 1) * self.bands]
    }

    fn band_squares(&self, row: usize) -> &[f64] {
        &self.squares[row * self.bands..(row + 1) * self.bands]
    }

    fn add(&mut self, row: usize, other: &PixelSums, other_row: usize) {
        self.first_pixels[row] = self.first_pixels[row].min(other.first_pixels[other_row]);
        self.pixels[row] += other.pixels[other_row];
        for band in 0..self.bands {
            let (to, from) = (row * self.bands + band, other_row * self.bands + band);
            self.sums[to] += other.sums[from];
            self.squares[to] += other.squares[from];
        }
    }

    fn absorb(&mut self, into: usize, absorbed: usize) {
        self.pixels[into] += self.pixels[absorbed];
        self.pixels[absorbed] = 0;
        for band in 0..self.bands {
            let (to, from) = (into * self.bands + band, absorbed * self.bands + band);
            self.sums[to] += std::mem::take(&mut self.sums[from]);
            self.squares[to] += std::mem::take(&mut self.squares[from]);
        }
    }

    fn squared_distance(&self, first: usize, second: usize) -> f64 {
        let (first_pixels, second_pixels) = (self.pixels[first] as f64, self.pixels[second] as f64);
        self.band_sums(first)
            .iter()
            .zip(self.band_sums(second))
            .map(|(first, second)| (first / first_pixels - second / second_pixels).powi(2))
            .sum()
    }

    fn renumbered(&self, numbering: &Numbering) -> PixelSums {
        let mut sums = PixelSums::new(self.bands, numbering.segments + 1);
        for (row, number) in numbering.numbers.iter().enumerate().skip(1) {
            sums.add(*number as usize, self, row);
        }
        sums
    }
}

struct Numbering {
    numbers: Vec<u32>,
    segments: usize,
}

impl Numbering {
    fn by_first_pixel(sets: &mut DisjointSets, first_pixels: &[u64]) -> Numbering {
        let mut first_of_root = vec![u64::MAX; first_pixels.len()];
        for (row, first_pixel) in first_pixels.iter().enumerate().skip(1) {
            let root = sets.root(row as u32) as usize;
            first_of_root[root] = first_of_root[root].min(*first_pixel);
        }
        let mut roots: Vec<usize> = (1..first_pixels.len())
            .filter(|row| first_of_root[*row] != u64::MAX)
            .collect();
        // otb numbers the segments of one tile by their first pixel in row order
        roots.sort_unstable_by_key(|root| first_of_root[*root]);
        let mut numbers = vec![0; first_pixels.len()];
        for (index, root) in roots.iter().enumerate() {
            numbers[*root] = index as u32 + 1;
        }
        for row in 1..first_pixels.len() {
            numbers[row] = numbers[sets.root(row as u32) as usize];
        }
        Numbering {
            numbers,
            segments: roots.len(),
        }
    }
}

pub struct Segments {
    part_file: PartFile,
    segment_of_part: Vec<u32>,
    sums: PixelSums,
    crs: Crs,
}

impl Segments {
    pub fn count(&self) -> usize {
        self.sums.rows() - 1
    }

    pub fn image(&self) -> ExportGrid {
        self.part_file.tiles.image
    }

    pub fn crs(&self) -> &Crs {
        &self.crs
    }

    pub fn bands(&self) -> usize {
        self.sums.bands
    }

    pub fn pixels(&self, segment: usize) -> u64 {
        self.sums.pixels[segment]
    }

    fn first_pixel_centre(&self, segment: usize) -> (f64, f64) {
        let image = &self.part_file.tiles.image;
        let first_pixel = self.sums.first_pixels[segment] as usize;
        let (column, row) = (first_pixel % image.cols, first_pixel / image.cols);
        (
            image.origin_x + (column as f64 + 0.5) * image.pixel_size,
            image.origin_y - (row as f64 + 0.5) * image.pixel_size,
        )
    }

    pub fn means(&self, segment: usize) -> Vec<f64> {
        let pixels = self.pixels(segment) as f64;
        let sums = self.sums.band_sums(segment).iter();
        sums.map(|sum| sum / pixels).collect()
    }

    pub fn variances(&self, segment: usize) -> Vec<f64> {
        if self.pixels(segment) == 1 {
            return vec![0.0; self.bands()];
        }
        let pixels = self.pixels(segment) as f64;
        let sums = self.sums.band_sums(segment).iter();
        sums.zip(self.sums.band_squares(segment))
            .map(|(sum, squares)| (squares - sum * sum / pixels) / (pixels - 1.0))
            .collect()
    }
}

#[derive(Default)]
struct TileEdge {
    edge: Edge,
    parts_before: u32,
}

pub async fn segments(
    engine: &Engine,
    node: NodeId,
    time: Option<TimeInterval>,
    parameters: SegmentationParameters,
    part_file: File,
) -> Result<Segments> {
    let extent = engine
        .extent(node)
        .ok_or_else(|| segmentation_error("the layer has no extent"))?;
    let grid = engine.grid(node);
    let pixel_size = grid.base_resolution;
    let image = align_outward(&extent, grid.origin_x, grid.origin_y, pixel_size);
    let tiles = Tiles {
        image: ExportGrid {
            origin_x: image.min_x,
            origin_y: image.max_y,
            pixel_size,
            cols: (image.width() / pixel_size).round() as usize,
            rows: (image.height() / pixel_size).round() as usize,
        },
        tile_pixels: parameters.tile_pixels,
    };
    let caps = engine.caps(node).raster();
    let bands = usize::from(caps.bands);
    let similarity = Similarity::new(&parameters, bands);
    let search = Arc::new(TileSearch {
        mean_shift: MeanShift::new(parameters.radius, parameters.range)?,
        similarity,
        tiles,
        extent,
        widest_read: tokio::sync::Mutex::new(()),
    });
    let part_file = PartFile::new(part_file, tiles);
    let in_flight = std::thread::available_parallelism().map_or(1, NonZeroUsize::get);
    let mut segmented = futures::stream::iter(0..tiles.count())
        .map(|tile| tile_parts(engine, node, time, &search, tiles.window(tile)))
        .buffered(in_flight)
        .enumerate()
        .boxed();
    let mut part_sums = PixelSums::new(bands, 1);
    let mut sets = DisjointSets::new(1);
    let mut above: Vec<TileEdge> = Vec::new();
    above.resize_with(tiles.columns(), TileEdge::default);
    let mut left = TileEdge::default();
    while let Some((tile, parts)) = segmented.next().await {
        let parts = parts?;
        let parts_before = part_sums.rows() - 1;
        let parts_after = parts_before + parts.sums.rows() - 1;
        if parts_after >= parameters.most_segments as usize {
            return Err(Error::TooManySegments {
                most: parameters.most_segments,
            });
        }
        part_sums.resize(parts_after + 1);
        for part in 1..parts.sums.rows() {
            part_sums.add(parts_before + part, &parts.sums, part);
        }
        sets.parents
            .extend(sets.parents.len() as u32..=parts_after as u32);
        let parts_before = parts_before as u32;
        let tile_edge = |edge: Edge| TileEdge { edge, parts_before };
        let tile_column = tile % tiles.columns();
        if tile_column > 0 {
            similarity.join_edges(&mut sets, &left, &tile_edge(parts.left));
        }
        similarity.join_edges(&mut sets, &above[tile_column], &tile_edge(parts.top));
        above[tile_column] = tile_edge(parts.bottom);
        left = tile_edge(parts.right);
        part_file.write(tile, &parts.numbers, parts_before)?;
    }
    drop(segmented);
    let before_merging = Numbering::by_first_pixel(&mut sets, &part_sums.first_pixels);
    let mut sums = part_sums.renumbered(&before_merging);
    drop(part_sums);
    let neighbours = small_segment_neighbours(&part_file, &before_merging, |segment| {
        sums.pixels[segment as usize] < u64::from(parameters.min_size)
    })?;
    let mut merged = merge_small_segments(&mut sums, &neighbours, parameters.min_size);
    let after_merging = Numbering::by_first_pixel(&mut merged, &sums.first_pixels);
    Ok(Segments {
        segment_of_part: before_merging
            .numbers
            .iter()
            .map(|number| after_merging.numbers[*number as usize])
            .collect(),
        sums: sums.renumbered(&after_merging),
        part_file,
        crs: caps.crs.clone(),
    })
}
