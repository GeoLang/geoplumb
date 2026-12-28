use rayon::prelude::*;
use serde::{Deserialize, Serialize};

use crate::random::splitmix64;

// 12 bytes, so a tree of 10000 leaves fits in the cache of one processor
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
struct Node {
    // a value up to this goes to the first child, a larger one to the node after it
    threshold: f32,
    first_child: u32,
    band: u16,
    class: u8,
}

impl Node {
    // no value is above the threshold, so a leaf is the next node of itself
    fn leaf(place: usize, class: usize) -> Node {
        Node {
            threshold: f32::MAX,
            first_child: place as u32,
            band: 0,
            class: class as u8,
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Tree {
    nodes: Vec<Node>,
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct Forest {
    classes: Vec<u8>,
    bands: usize,
    trees: Vec<Tree>,
}

pub(crate) struct ForestSamples<'a> {
    // the bands of a sample are side by side
    pub(crate) values: &'a [f64],
    pub(crate) classes: &'a [u8],
    pub(crate) bands: usize,
}

pub(crate) struct GrownForest {
    pub(crate) forest: Forest,
    // the class most trees give a sample they were not grown on, none when all were
    pub(crate) out_of_bag: Vec<Option<u8>>,
}

fn stored(value: f64) -> f32 {
    value.clamp(f64::from(f32::MIN), f64::from(f32::MAX)) as f32
}

struct Draws {
    seed: u64,
    drawn: u64,
}

impl Draws {
    fn new(seed: u64, tree: usize) -> Draws {
        Draws {
            seed: splitmix64(seed ^ splitmix64(tree as u64)),
            drawn: 0,
        }
    }

    fn below(&mut self, count: usize) -> usize {
        self.drawn += 1;
        let bits = splitmix64(self.seed.wrapping_add(splitmix64(self.drawn)));
        ((u128::from(bits) * count as u128) >> 64) as usize
    }
}

struct Split {
    band: u16,
    threshold: f32,
}

struct Growing<'a> {
    bands: &'a [Vec<f32>],
    // the place of the class of each sample in Forest::classes
    classes: &'a [u8],
    class_count: usize,
    draws: Draws,
    sorted: Vec<(f32, u8)>,
}

fn most_common(counts: &[usize]) -> usize {
    let mut most = 0;
    for (class, count) in counts.iter().enumerate() {
        if *count > counts[most] {
            most = class;
        }
    }
    most
}

fn between(lower: f32, higher: f32) -> f32 {
    let middle = lower / 2.0 + higher / 2.0;
    match (lower..higher).contains(&middle) {
        true => middle,
        false => lower,
    }
}

impl Growing<'_> {
    fn counts(&self, samples: &[u32]) -> Vec<usize> {
        let mut counts = vec![0; self.class_count];
        for sample in samples {
            counts[usize::from(self.classes[*sample as usize])] += 1;
        }
        counts
    }

    // the split with the lowest gini impurity, which has the highest sum of squared class counts over their number
    fn best_split(&mut self, samples: &[u32], counts: &[usize]) -> Option<Split> {
        let bands_tried = self.bands.len().isqrt().max(1);
        let mut order: Vec<u16> = (0..self.bands.len() as u16).collect();
        let (mut best, mut best_score, mut tried) = (None, f64::NEG_INFINITY, 0);
        for place in 0..order.len() {
            if tried == bands_tried {
                break;
            }
            let drawn = place + self.draws.below(order.len() - place);
            order.swap(place, drawn);
            let band = order[place];
            let values = &self.bands[usize::from(band)];
            self.sorted.clear();
            self.sorted.extend(samples.iter().map(|sample| {
                let sample = *sample as usize;
                (values[sample], self.classes[sample])
            }));
            self.sorted
                .sort_unstable_by(|one, other| one.0.total_cmp(&other.0));
            if self.sorted[0].0 == self.sorted[self.sorted.len() - 1].0 {
                continue;
            }
            tried += 1;
            let mut below = vec![0; counts.len()];
            let mut above = counts.to_vec();
            let mut squares_below = 0.0;
            let mut squares_above: f64 = above.iter().map(|count| (*count as f64).powi(2)).sum();
            for (index, pair) in self.sorted.windows(2).enumerate() {
                let ((value, class), (next, _)) = (pair[0], pair[1]);
                let class = usize::from(class);
                squares_below += 2.0 * below[class] as f64 + 1.0;
                squares_above -= 2.0 * above[class] as f64 - 1.0;
                below[class] += 1;
                above[class] -= 1;
                if value == next {
                    continue;
                }
                let samples_below = (index + 1) as f64;
                let samples_above = self.sorted.len() as f64 - samples_below;
                let score = squares_below / samples_below + squares_above / samples_above;
                if score > best_score {
                    best_score = score;
                    best = Some(Split {
                        band,
                        threshold: between(value, next),
                    });
                }
            }
        }
        best
    }

    fn tree(mut self, mut samples: Vec<u32>) -> Tree {
        let mut nodes = vec![Node::leaf(0, 0)];
        let mut open = vec![(0, 0..samples.len())];
        while let Some((node, range)) = open.pop() {
            let of_node = &mut samples[range.clone()];
            let counts = self.counts(of_node);
            let most = most_common(&counts);
            nodes[node] = Node::leaf(node, most);
            if counts[most] == of_node.len() {
                continue;
            }
            let Some(Split { band, threshold }) = self.best_split(of_node, &counts) else {
                continue;
            };
            let values = &self.bands[usize::from(band)];
            let mut below = 0;
            for index in 0..of_node.len() {
                if values[of_node[index] as usize] <= threshold {
                    of_node.swap(below, index);
                    below += 1;
                }
            }
            let first_child = nodes.len();
            nodes.extend([first_child, first_child + 1].map(|place| Node::leaf(place, 0)));
            nodes[node] = Node {
                threshold,
                first_child: first_child as u32,
                band,
                ..nodes[node]
            };
            let middle = range.start + below;
            open.push((first_child, range.start..middle));
            open.push((first_child + 1, middle..range.end));
        }
        nodes.shrink_to_fit();
        Tree { nodes }
    }
}

// steps through the tree that wait for memory at the same time
const ROWS_ABREAST: usize = 16;

impl Tree {
    fn classes_of(
        &self,
        values: impl Fn(usize, usize) -> f32,
        rows: usize,
        mut found: impl FnMut(usize, usize),
    ) {
        for first in (0..rows).step_by(ROWS_ABREAST) {
            let abreast = ROWS_ABREAST.min(rows - first);
            let mut places = [0u32; ROWS_ABREAST];
            loop {
                let mut moved = false;
                for (row, place) in places[..abreast].iter_mut().enumerate() {
                    let node = &self.nodes[*place as usize];
                    let is_above = values(first + row, usize::from(node.band)) > node.threshold;
                    let next = node.first_child + u32::from(is_above);
                    moved |= next != *place;
                    *place = next;
                }
                if !moved {
                    break;
                }
            }
            for (row, place) in places[..abreast].iter().enumerate() {
                found(first + row, usize::from(self.nodes[*place as usize].class));
            }
        }
    }
}

const ROWS_AT_ONCE: usize = 4096;

impl Forest {
    pub(crate) fn grow(samples: &ForestSamples<'_>, trees: usize, seed: u64) -> GrownForest {
        let count = samples.classes.len();
        let mut classes = samples.classes.to_vec();
        classes.sort_unstable();
        classes.dedup();
        let place = |class: &u8| classes.binary_search(class).expect("it is in the list") as u8;
        let places: Vec<u8> = samples.classes.iter().map(place).collect();
        let bands: Vec<Vec<f32>> = (0..samples.bands)
            .map(|band| {
                let of_band = samples.values.iter().skip(band).step_by(samples.bands);
                of_band.copied().map(stored).collect()
            })
            .collect();
        let mut samples_of_class = vec![Vec::new(); classes.len()];
        for (sample, class) in places.iter().enumerate() {
            samples_of_class[usize::from(*class)].push(sample as u32);
        }
        const IN_THE_BAG: u8 = u8::MAX;
        let grown: Vec<(Tree, Vec<u8>)> = (0..trees)
            .into_par_iter()
            .map(|tree| {
                let mut growing = Growing {
                    bands: &bands,
                    classes: &places,
                    class_count: classes.len(),
                    draws: Draws::new(seed, tree),
                    sorted: Vec::with_capacity(count),
                };
                let mut drawn = Vec::with_capacity(count);
                // a draw for each class, so none is missing from a tree
                for of_class in &samples_of_class {
                    let draws = 0..of_class.len();
                    drawn.extend(draws.map(|_| of_class[growing.draws.below(of_class.len())]));
                }
                let mut out_of_bag = vec![0; count];
                for sample in &drawn {
                    out_of_bag[*sample as usize] = IN_THE_BAG;
                }
                let tree = growing.tree(drawn);
                tree.classes_of(
                    |sample, band| bands[band][sample],
                    count,
                    |sample, class| {
                        if out_of_bag[sample] != IN_THE_BAG {
                            out_of_bag[sample] = class as u8;
                        }
                    },
                );
                (tree, out_of_bag)
            })
            .collect();
        let mut votes = vec![0; classes.len()];
        let out_of_bag = (0..count)
            .map(|sample| {
                votes.fill(0);
                let given = grown.iter().map(|(_, classes)| classes[sample]);
                for class in given.filter(|class| *class != IN_THE_BAG) {
                    votes[usize::from(class)] += 1;
                }
                let most = most_common(&votes);
                (votes[most] > 0).then_some(classes[most])
            })
            .collect();
        GrownForest {
            forest: Forest {
                bands: samples.bands,
                trees: grown.into_iter().map(|(tree, _)| tree).collect(),
                classes,
            },
            out_of_bag,
        }
    }

    pub(crate) fn classes_of(&self, values: &[f64]) -> Vec<u8> {
        let mut found = Vec::with_capacity(values.len() / self.bands);
        for rows in values.chunks(ROWS_AT_ONCE * self.bands) {
            let rows: Vec<f32> = rows.iter().copied().map(stored).collect();
            let mut votes = vec![0; rows.len() / self.bands * self.classes.len()];
            // one tree after the other, so its nodes stay in the cache
            for tree in &self.trees {
                tree.classes_of(
                    |row, band| rows[row * self.bands + band],
                    rows.len() / self.bands,
                    |row, class| votes[row * self.classes.len() + class] += 1,
                );
            }
            let votes = votes.chunks_exact(self.classes.len());
            found.extend(votes.map(|votes| self.classes[most_common(votes)]));
        }
        found
    }
}
