use super::part_file::PartFile;
use super::{DisjointSets, Numbering, PixelSums};
use crate::error::Result;

pub(super) struct NeighbourLists {
    starts: Vec<usize>,
    neighbours: Vec<u32>,
}

impl NeighbourLists {
    fn of(&self, segment: u32) -> &[u32] {
        let segment = segment as usize;
        &self.neighbours[self.starts[segment]..self.starts[segment + 1]]
    }
}

pub(super) fn small_segment_neighbours(
    part_file: &PartFile,
    numbering: &Numbering,
    is_small: impl Fn(u32) -> bool,
) -> Result<NeighbourLists> {
    let tiles = &part_file.tiles;
    let mut pairs: Vec<(u32, u32)> = Vec::new();
    let add_touching = |pairs: &mut Vec<(u32, u32)>, first: u32, second: u32| {
        if first == second || first == 0 || second == 0 {
            return;
        }
        if is_small(first) {
            pairs.push((first, second));
        }
        if is_small(second) {
            pairs.push((second, first));
        }
    };
    let mut above: Vec<Vec<u32>> = vec![Vec::new(); tiles.columns()];
    let mut left: Vec<u32> = Vec::new();
    for tile in 0..tiles.count() {
        let width = tiles.window(tile).width;
        let segments: Vec<u32> = part_file
            .read(tile)?
            .into_iter()
            .map(|part| numbering.numbers[part as usize])
            .collect();
        let mut tile_pairs = Vec::new();
        for (pixel, &segment) in segments.iter().enumerate() {
            if pixel % width > 0 {
                add_touching(&mut tile_pairs, segments[pixel - 1], segment);
            }
            if pixel >= width {
                add_touching(&mut tile_pairs, segments[pixel - width], segment);
            }
        }
        let tile_column = tile % tiles.columns();
        if tile_column > 0 {
            for (left, row) in left.iter().zip(segments.chunks_exact(width)) {
                add_touching(&mut tile_pairs, *left, row[0]);
            }
        }
        for (above, segment) in above[tile_column].iter().zip(&segments) {
            add_touching(&mut tile_pairs, *above, *segment);
        }
        left = segments
            .chunks_exact(width)
            .map(|row| row[width - 1])
            .collect();
        above[tile_column] = segments[segments.len() - width..].to_vec();
        tile_pairs.sort_unstable();
        tile_pairs.dedup();
        pairs.append(&mut tile_pairs);
    }
    pairs.sort_unstable();
    pairs.dedup();
    let mut starts = vec![0; numbering.segments + 2];
    for (segment, _) in &pairs {
        starts[*segment as usize + 1] += 1;
    }
    for segment in 0..=numbering.segments {
        starts[segment + 1] += starts[segment];
    }
    Ok(NeighbourLists {
        starts,
        neighbours: pairs.into_iter().map(|(_, neighbour)| neighbour).collect(),
    })
}

pub(super) fn merge_small_segments(
    sums: &mut PixelSums,
    neighbours: &NeighbourLists,
    min_size: u32,
) -> DisjointSets {
    let mut sets = DisjointSets::new(sums.rows());
    let mut members: Vec<Vec<u32>> = vec![Vec::new(); sums.rows()];
    let mut by_size: Vec<Vec<u32>> = vec![Vec::new(); min_size as usize];
    for (segment, pixels) in sums.pixels.iter().enumerate().skip(1) {
        if let Some(same_size) = by_size.get_mut(*pixels as usize) {
            same_size.push(segment as u32);
        }
    }
    for size in 1..min_size as usize {
        let mut merges: Vec<(u32, u32)> = Vec::new();
        for segment in std::mem::take(&mut by_size[size]) {
            if sums.pixels[segment as usize] != size as u64 {
                continue;
            }
            let closest = std::iter::once(&segment)
                .chain(&members[segment as usize])
                .flat_map(|member| neighbours.of(*member))
                .map(|neighbour| sets.root(*neighbour))
                .filter(|neighbour| *neighbour != segment)
                .map(|neighbour| {
                    let distance = sums.squared_distance(segment as usize, neighbour as usize);
                    (distance, neighbour)
                })
                // otb takes the lowest number of equally close neighbours
                .min_by(|first, second| first.0.total_cmp(&second.0).then(first.1.cmp(&second.1)));
            if let Some((_, neighbour)) = closest {
                merges.push((segment, neighbour));
            }
        }
        for (segment, neighbour) in &merges {
            sets.join(*segment, *neighbour);
        }
        let mut grown = Vec::new();
        for segment in merges
            .into_iter()
            .flat_map(|(segment, neighbour)| [segment, neighbour])
        {
            let root = sets.root(segment);
            if root == segment || sums.pixels[segment as usize] == 0 {
                continue;
            }
            sums.absorb(root as usize, segment as usize);
            let mut absorbed = std::mem::take(&mut members[segment as usize]);
            absorbed.push(segment);
            members[root as usize].append(&mut absorbed);
            grown.push(root);
        }
        grown.sort_unstable();
        grown.dedup();
        for root in grown {
            if let Some(same_size) = by_size.get_mut(sums.pixels[root as usize] as usize) {
                same_size.push(root);
            }
        }
    }
    sets
}
