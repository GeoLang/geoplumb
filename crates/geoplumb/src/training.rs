use std::cmp::Ordering;
use std::collections::BinaryHeap;
use std::io::Write;

use crate::chunk::RasterChunk;
use crate::error::Result;
use crate::random::cell_hash;
use crate::spill::{Fnv1a, running_build};
use crate::window::GridSpec;

struct Candidate {
    priority: u64,
    values: Vec<f64>,
}

impl PartialEq for Candidate {
    fn eq(&self, other: &Candidate) -> bool {
        self.priority == other.priority
    }
}

impl Eq for Candidate {}

impl PartialOrd for Candidate {
    fn partial_cmp(&self, other: &Candidate) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Candidate {
    fn cmp(&self, other: &Candidate) -> Ordering {
        self.priority.cmp(&other.priority)
    }
}

pub(crate) struct PixelSample {
    max_samples: usize,
    seed: u64,
    kept: BinaryHeap<Candidate>,
}

impl PixelSample {
    pub(crate) fn new(max_samples: usize, seed: u64) -> PixelSample {
        PixelSample {
            max_samples,
            seed,
            kept: BinaryHeap::new(),
        }
    }

    pub(crate) fn offer(
        &mut self,
        grid: &GridSpec,
        tile: &RasterChunk,
        pixel: usize,
        values: &[f64],
    ) {
        let first_column = ((tile.bbox.min_x - grid.origin_x) / tile.resolution).round() as i64;
        let first_row = ((grid.origin_y - tile.bbox.max_y) / tile.resolution).round() as i64;
        let column = first_column + (pixel % tile.width()) as i64;
        let row = first_row + (pixel / tile.width()) as i64;
        // a priority hashed from the cell keeps the sample independent of tile order
        let priority = cell_hash(self.seed, column as u64, row as u64);
        if self.kept.len() == self.max_samples {
            let highest = self.kept.peek().expect("a full heap has a top");
            if priority >= highest.priority {
                return;
            }
            self.kept.pop();
        }
        self.kept.push(Candidate {
            priority,
            values: values.to_vec(),
        });
    }

    pub(crate) fn len(&self) -> usize {
        self.kept.len()
    }

    pub(crate) fn into_values(self) -> Vec<f64> {
        self.kept
            .into_sorted_vec()
            .into_iter()
            .flat_map(|candidate| candidate.values)
            .collect()
    }
}

pub fn training_key(chain_identity: u64, settings: std::fmt::Arguments<'_>) -> Result<u64> {
    let build = running_build()?;
    let mut key = Fnv1a::new();
    write!(key, "{build:016x} {chain_identity:016x} {settings}").expect("hashing never fails");
    Ok(key.finish())
}
