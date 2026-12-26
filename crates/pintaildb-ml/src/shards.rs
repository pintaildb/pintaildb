//! The trees of gradient boosting on rows that are all in memory, much faster than by passes over kept rows, and with the
//! same result to the last bit.
//!
//! The rows are cut into shards, of which each thread takes one after another. A shard has its rows node by node, so that a
//! node reads no others. Of the two sides of a split only the smaller one is counted; the other is the node less that, which
//! is exact, as these are whole numbers.

use std::sync::{Mutex, PoisonError};

use pintaildb_common::Result;
use pintaildb_core::execution::interrupt;
use pintaildb_core::execution::kept_rows::{KeptRowsReader, on_threads};
use pintaildb_core::execution::temporary::{Held, current};
use pintaildb_core::function::ExactSum;

use crate::bins::{Bins, MAX_BINS};
use crate::logistic::exp_of_negative;
use crate::rows::working_memory;
use crate::tree::{Branch, Growing, Split, Target, best_split};

/// The rows of a shard: with these its numbers are in a core's own cache for the most part, and the work on them takes much
/// longer than handing it out.
const SHARD_ROWS: std::ops::RangeInclusive<usize> = 1 << 13..=1 << 16;
/// The most rows of a block of kept rows.
const BLOCK_ROWS: usize = 2048;
/// Rows whose numbers are computed together.
const TOGETHER: usize = 256;
/// Deeper trees have too many nodes to keep the bins of a whole level.
const MAX_DEPTH: u32 = 10;

/// How many rows a bin has, and the sum of what is to be predicted.
type Cell = [i64; 2];
/// The bins of an input.
type Cells = [Cell; MAX_BINS];

/// How the trees are grown.
#[derive(Clone, Copy)]
pub struct Settings {
    pub learning_rate: f64,
    pub max_depth: u32,
    pub min_rows: u64,
}

pub struct Shards {
    shards: Vec<Mutex<Shard>>,
    /// the inputs with more than one bin
    inputs: Vec<u32>,
    outputs: usize,
    _held: Held,
}

/// Rows from `from` to `to` in one of the two buffers.
#[derive(Clone, Copy)]
struct Segment {
    side: usize,
    from: usize,
    to: usize,
}

#[derive(Default)]
struct Shard {
    /// for each of the inputs of [`Shards::inputs`]
    bins: Vec<Vec<u8>>,
    /// for each output what is left of the rows
    rest: Vec<Vec<f64>>,
    /// for classes: for each output the scores, and the class
    scores: Vec<Vec<f64>>,
    class: Vec<u32>,
    /// that of the tree being grown
    output: usize,
    /// the rows by node, and what is left of each as a whole number; a split moves them to the other buffer
    rows: [Vec<u32>; 2],
    wholes: [Vec<i64>; 2],
    /// the nodes still open, and the leaves of the tree by their place in it
    open: Vec<Segment>,
    leaves: Vec<(usize, Segment)>,
}

/// What becomes of an open node.
enum Step {
    Leaf(usize),
    Split {
        /// the place among the inputs of the shards, and the last bin that goes to the left
        input: usize,
        last: u8,
        /// the two sides: the place in the tree, and whether it may be split
        sides: [(usize, bool); 2],
        /// the side to count
        count: Option<usize>,
    },
}

/// What a shard knows of a node.
#[derive(Clone, Default)]
struct Sums {
    sum: ExactSum,
    slope: ExactSum,
}

impl Sums {
    fn combine(&mut self, other: &Self) {
        self.sum.combine(&other.sum);
        self.slope.combine(&other.slope);
    }
}

/// What came of a step in a shard.
#[derive(Default)]
struct Done {
    /// of the nodes that were counted
    cells: Vec<Vec<Cells>>,
    /// of each node that may be split: one of its whole numbers, and whether there are others
    varies: Vec<(Option<i64>, bool)>,
    leaves: Vec<(usize, Sums)>,
}

/// An open node.
struct Open {
    node: usize,
    cells: Vec<Cells>,
    all: Cell,
    varies: bool,
}

impl Shards {
    /// The rows of `rows`, or none if they and what growing needs don't fit in a part of the memory. `last` is what their last
    /// column means: a number to predict, or a class, with the scores that all start with.
    pub fn new(
        rows: &KeptRowsReader,
        bins: &[Bins],
        max_depth: u32,
        start: &[f64],
        class: Option<&(impl Fn(f64) -> usize + Sync)>,
    ) -> Result<Option<Self>> {
        let inputs: Vec<u32> = (0..bins.len() as u32)
            .filter(|input| bins[*input as usize].count() > 1)
            .collect();
        let (count, outputs, memory) = (rows.rows() as usize, start.len(), current());
        let threads = memory.threads().max(1);
        let most = (count / threads).clamp(*SHARD_ROWS.start(), *SHARD_ROWS.end());
        if max_depth > MAX_DEPTH {
            return Ok(None);
        }
        let of_row = inputs.len() + 8 * outputs + 2 * (4 + 8) + if class.is_some() { 8 * outputs + 4 } else { 0 };
        // each thread may have a shard that isn't full
        let capacity = count.min(most + BLOCK_ROWS);
        let of_rows = (count + threads * capacity).min(2 * count) as f64 * of_row as f64;
        let nodes = (1usize << (max_depth - 1)).min(count);
        let of_cells = (inputs.len() * size_of::<Cells>()) as f64 * nodes as f64 * (count / most + threads + 2) as f64;
        if of_rows + of_cells > memory.limit() as f64 / 4.0 {
            return Ok(None);
        }
        let Ok(held) = working_memory((of_rows + of_cells) as usize) else {
            return Ok(None);
        };

        let last = rows.columns() - 1;
        let new = || Shard {
            bins: vec![Vec::with_capacity(capacity); inputs.len()],
            rest: vec![Vec::with_capacity(capacity); outputs],
            ..Shard::default()
        };
        let parts = rows.read(Vec::new, |shards: &mut Vec<Shard>, block| {
            if shards.last().is_none_or(|shard| shard.rest[0].len() >= most) {
                shards.push(new());
            }
            let Some(shard) = shards.last_mut() else { return Ok(()) };
            for (to, input) in shard.bins.iter_mut().zip(&inputs) {
                let bins = &bins[*input as usize];
                to.extend(block.column(*input as usize).iter().map(|value| bins.bin(*value) as u8));
            }
            match class {
                None => shard.rest[0].extend(block.column(last).iter().map(|value| value - start[0])),
                Some(class) => {
                    shard
                        .class
                        .extend(block.column(last).iter().map(|value| class(*value) as u32));
                    let rows = shard.class.len();
                    shard.rest.iter_mut().for_each(|rest| rest.resize(rows, 0.0));
                }
            }
            Ok(())
        })?;
        let mut shards: Vec<Shard> = parts.into_iter().flatten().collect();
        for shard in &mut shards {
            let rows = shard.rest[0].len();
            shard.rows = [vec![0; rows], vec![0; rows]];
            shard.wholes = [vec![0; rows], vec![0; rows]];
            if class.is_some() {
                shard.scores = start.iter().map(|start| vec![*start; rows]).collect();
                shard.renew();
            }
        }
        Ok(Some(Self {
            shards: shards.into_iter().map(Mutex::new).collect(),
            inputs,
            outputs,
            _held: held,
        }))
    }

    /// Runs `task` on each shard, on all threads.
    fn each<T: Send>(&self, task: impl Fn(&mut Shard) -> T + Sync) -> Result<Vec<T>> {
        interrupt::check()?;
        on_threads(self.shards.len(), |at| {
            // (a panic in one ends the query)
            Ok(task(
                &mut self.shards[at].lock().unwrap_or_else(PoisonError::into_inner),
            ))
        })
    }

    /// Grows a tree for each output, whose values have the learning rate in them, and takes what they predict into account.
    /// Gives the trees, and for a number the lowest and highest that is left.
    pub fn round(&self, bins: &[Bins], target: Target, settings: Settings) -> Result<(Vec<Growing>, (f64, f64))> {
        let mut trees = Vec::with_capacity(self.outputs);
        let mut ends = (0.0f64, 0.0f64);
        for output in 0..self.outputs {
            let mut tree = self.grow(bins, target, settings, output)?;
            tree.values
                .iter_mut()
                .for_each(|value| *value *= settings.learning_rate);
            let last = output + 1 == self.outputs;
            for (low, high) in self.each(|shard| shard.take(&tree.values, output, last))? {
                ends = (ends.0.min(low), ends.1.max(high));
            }
            trees.push(tree);
        }
        Ok((trees, ends))
    }

    fn grow(&self, bins: &[Bins], target: Target, settings: Settings, output: usize) -> Result<Growing> {
        let least = settings.min_rows.max(1);
        let rows: usize = self
            .shards
            .iter()
            .map(|shard| shard.lock().unwrap_or_else(PoisonError::into_inner).count_rows())
            .sum();
        let may_split = |rows: u64, depth: u32| depth < settings.max_depth && rows >= 2 * least;
        let mut tree = Growing::default();
        let root = tree.add_node(1);
        let mut sums: Vec<Sums> = vec![Sums::default()];

        let counted = !self.inputs.is_empty() && may_split(rows as u64, 0);
        let mut done = self.each(|shard| shard.start(target, output, counted))?;
        let mut open: Vec<Open> = Vec::new();
        if counted {
            let mut cells = added(&mut done, 0);
            let all = cells.first().map_or([0; 2], |cells| sum_of(cells));
            open.push(Open {
                node: root,
                cells: std::mem::take(&mut cells),
                all,
                varies: varies(&done, 0),
            });
        } else {
            open.push(Open {
                node: root,
                cells: Vec::new(),
                all: [rows as i64, 0],
                varies: false,
            });
        }
        let mut depth = 0;
        let mut left = Vec::new();
        while !open.is_empty() {
            depth += 1;
            let mut steps = Vec::with_capacity(open.len());
            // of each node to come: its place in the tree and what is known of its bins
            let mut next: Vec<(usize, Cell)> = Vec::new();
            for node in &open {
                let mut best: Option<Split> = None;
                if node.varies {
                    for (at, cells) in node.cells.iter().enumerate() {
                        let count = bins[self.inputs[at] as usize].count();
                        let cells = &cells.as_flattened()[..2 * count];
                        best_split(
                            target,
                            least,
                            at as u32,
                            cells,
                            0..count,
                            &node.all,
                            &mut left,
                            &mut best,
                        );
                    }
                }
                let Some(split) = best else {
                    steps.push(Step::Leaf(node.node));
                    continue;
                };
                let children = tree.add_node(1);
                tree.add_node(1);
                sums.resize(tree.values.len(), Sums::default());
                let at = split.input as usize;
                let input = self.inputs[at];
                tree.nodes[node.node] = Some(Branch::new(&split, input, &bins[input as usize], children));
                let below = sum_of(&node.cells[at][..=usize::from(split.last)]);
                let above = [node.all[0] - below[0], node.all[1] - below[1]];
                let sides = [below, above].map(|all| may_split(all[0] as u64, depth));
                for (side, all) in [below, above].into_iter().enumerate() {
                    if sides[side] {
                        next.push((children + side, all));
                    }
                }
                steps.push(Step::Split {
                    input: at,
                    last: split.last,
                    sides: [(children, sides[0]), (children + 1, sides[1])],
                    count: (sides[0] || sides[1]).then_some(usize::from(above[0] < below[0])),
                });
            }

            let mut done = self.each(|shard| shard.step(&steps))?;
            for (node, own) in done.iter().flat_map(|done| &done.leaves) {
                sums[*node].combine(own);
            }
            let mut after = Vec::with_capacity(next.len());
            let mut next = next.into_iter();
            let mut counted = 0;
            for (step, node) in steps.iter().zip(open) {
                let Step::Split {
                    sides,
                    count: Some(side),
                    ..
                } = step
                else {
                    continue;
                };
                let smaller = added(&mut done, counted);
                counted += 1;
                let mut other = node.cells;
                for (cells, smaller) in other.as_flattened_mut().iter_mut().zip(smaller.as_flattened()) {
                    cells[0] -= smaller[0];
                    cells[1] -= smaller[1];
                }
                let mut both = [Some(smaller), Some(other)];
                if *side == 1 {
                    both.swap(0, 1);
                }
                for (cells, (_, may_split)) in both.into_iter().zip(sides) {
                    if let (true, Some(cells)) = (*may_split, cells)
                        && let Some((node, all)) = next.next()
                    {
                        let varies = varies(&done, after.len());
                        after.push(Open {
                            node,
                            cells,
                            all,
                            varies,
                        });
                    }
                }
            }
            open = after;
        }

        // the nodes of a split come after it
        for node in (0..sums.len()).rev() {
            if let Some(branch) = &tree.nodes[node] {
                let mut both = sums[branch.children].clone();
                both.combine(&sums[branch.children + 1]);
                sums[node] = both;
            }
        }
        // (how many rows a node has is known for all but the leaves, but is only needed for a mean)
        let counts = self.counts(&tree, target)?;
        for (at, (value, sums)) in tree.values.iter_mut().zip(&sums).enumerate() {
            *value = target.value(counts[at], &sums.sum, &sums.slope);
        }
        Ok(tree)
    }

    /// The rows of each node.
    fn counts(&self, tree: &Growing, target: Target) -> Result<Vec<u64>> {
        let mut counts = vec![0u64; tree.nodes.len()];
        if matches!(target, Target::Rest { .. }) {
            return Ok(counts);
        }
        for shard in &self.shards {
            for (node, segment) in &shard.lock().unwrap_or_else(PoisonError::into_inner).leaves {
                counts[*node] += (segment.to - segment.from) as u64;
            }
        }
        for node in (0..counts.len()).rev() {
            if let Some(branch) = &tree.nodes[node] {
                counts[node] = counts[branch.children] + counts[branch.children + 1];
            }
        }
        Ok(counts)
    }
}

/// The cells that all shards counted for the node `at`, together.
fn added(done: &mut [Done], at: usize) -> Vec<Cells> {
    let mut all = Vec::new();
    for done in done {
        let own = std::mem::take(&mut done.cells[at]);
        if all.is_empty() {
            all = own;
            continue;
        }
        for (sum, own) in all.as_flattened_mut().iter_mut().zip(own.as_flattened()) {
            sum[0] += own[0];
            sum[1] += own[1];
        }
    }
    all
}

fn sum_of(cells: &[Cell]) -> Cell {
    cells
        .iter()
        .fold([0; 2], |sum, cell| [sum[0] + cell[0], sum[1] + cell[1]])
}

/// Whether the rows of the node `at` have more than one whole number.
fn varies(done: &[Done], at: usize) -> bool {
    let mut first = None;
    done.iter().any(|done| {
        let (own, others) = done.varies[at];
        others || own.is_some_and(|own| *first.get_or_insert(own) != own)
    })
}

/// The first of some numbers, and whether there are others.
fn varies_here(wholes: &[i64]) -> (Option<i64>, bool) {
    let first = wholes.first().copied();
    (first, wholes.iter().any(|whole| Some(*whole) != first))
}

impl Shard {
    fn count_rows(&self) -> usize {
        self.rest[0].len()
    }

    /// Starts the tree of an output with all rows in one node, and counts it if `counted`.
    fn start(&mut self, target: Target, output: usize, counted: bool) -> Done {
        self.output = output;
        self.leaves.clear();
        self.open.clear();
        let rows = self.rest[output].len();
        for (row, to) in self.rows[0].iter_mut().enumerate() {
            *to = row as u32;
        }
        for (to, value) in self.wholes[0].iter_mut().zip(&self.rest[output]) {
            *to = target.whole(*value);
        }
        self.open.push(Segment {
            side: 0,
            from: 0,
            to: rows,
        });
        let mut done = Done::default();
        if counted {
            let mut all = vec![[[0; 2]; MAX_BINS]; self.bins.len()];
            for (cells, bins) in all.iter_mut().zip(&self.bins) {
                for (bin, whole) in bins.iter().zip(&self.wholes[0]) {
                    let cell = &mut cells[usize::from(*bin)];
                    cell[0] += 1;
                    cell[1] += whole;
                }
            }
            done.cells.push(all);
            done.varies.push(varies_here(&self.wholes[0]));
        }
        done
    }

    /// Splits the open nodes or makes them leaves.
    fn step(&mut self, steps: &[Step]) -> Done {
        let mut done = Done::default();
        let open = std::mem::take(&mut self.open);
        for (segment, step) in open.into_iter().zip(steps) {
            let (input, last, sides, count) = match step {
                Step::Leaf(node) => {
                    self.leaf(*node, segment, &mut done);
                    continue;
                }
                Step::Split {
                    input,
                    last,
                    sides,
                    count,
                } => (*input, *last, sides, *count),
            };
            let both = self.split(segment, input, last);
            if let Some(side) = count {
                done.cells.push(self.count(both[side]));
            }
            for (segment, (node, may_split)) in both.into_iter().zip(sides) {
                if *may_split {
                    done.varies
                        .push(varies_here(&self.wholes[segment.side][segment.from..segment.to]));
                    self.open.push(segment);
                } else {
                    self.leaf(*node, segment, &mut done);
                }
            }
        }
        done
    }

    /// Moves the rows of a node to the other buffer, those that go to the left first. Those that go to the right are the other
    /// way round after that, so the rows of a node always go up or always go down.
    fn split(&mut self, segment: Segment, input: usize, last: u8) -> [Segment; 2] {
        let Segment { side, from, to } = segment;
        let bins = &self.bins[input][..];
        let [rows_a, rows_b] = &mut self.rows;
        let [wholes_a, wholes_b] = &mut self.wholes;
        let (rows, to_rows, wholes, to_wholes) = match side {
            0 => (rows_a, rows_b, wholes_a, wholes_b),
            _ => (rows_b, rows_a, wholes_b, wholes_a),
        };
        let (to_rows, to_wholes) = (&mut to_rows[from..to], &mut to_wholes[from..to]);
        let (mut start, mut end) = (0, to - from);
        for (&row, &whole) in rows[from..to].iter().zip(&wholes[from..to]) {
            // (written to both places, as a branch would often be guessed wrong)
            to_rows[start] = row;
            to_wholes[start] = whole;
            to_rows[end - 1] = row;
            to_wholes[end - 1] = whole;
            let left = usize::from(bins[row as usize] <= last);
            start += left;
            end -= 1 - left;
        }
        let side = 1 - side;
        let middle = from + start;
        [Segment { side, from, to: middle }, Segment { side, from: middle, to }]
    }

    /// The bins of a node.
    fn count(&self, segment: Segment) -> Vec<Cells> {
        let rows = &self.rows[segment.side][segment.from..segment.to];
        let wholes = &self.wholes[segment.side][segment.from..segment.to];
        let mut all = vec![[[0; 2]; MAX_BINS]; self.bins.len()];
        for (cells, bins) in all.iter_mut().zip(&self.bins) {
            for (row, whole) in rows.iter().zip(wholes) {
                let cell = &mut cells[usize::from(bins[*row as usize])];
                cell[0] += 1;
                cell[1] += whole;
            }
        }
        all
    }

    fn leaf(&mut self, node: usize, segment: Segment, done: &mut Done) {
        let mut sums = Sums::default();
        let rest = &self.rest[self.output][..];
        let mut values = [0.0; 1024];
        for rows in self.rows[segment.side][segment.from..segment.to].chunks(values.len()) {
            let values = &mut values[..rows.len()];
            for (value, row) in values.iter_mut().zip(rows) {
                *value = rest[*row as usize];
            }
            sums.sum.add_all(values);
            if !self.scores.is_empty() {
                // the probability times what is left to 1
                values
                    .iter_mut()
                    .for_each(|value| *value = value.abs() * (1.0 - value.abs()));
                sums.slope.add_all(values);
            }
        }
        self.leaves.push((node, segment));
        done.leaves.push((node, sums));
    }

    /// Adds the values of the leaves to the predictions. After the `last` output of a round, finds what is left of the rows
    /// after them; gives the ends of that for a number.
    fn take(&mut self, values: &[f64], output: usize, last: bool) -> (f64, f64) {
        let classes = !self.scores.is_empty();
        let to = if classes {
            &mut self.scores[output]
        } else {
            &mut self.rest[0]
        };
        for (node, segment) in &self.leaves {
            let value = if classes { values[*node] } else { -values[*node] };
            for row in &self.rows[segment.side][segment.from..segment.to] {
                to[*row as usize] += value;
            }
        }
        if !classes {
            return to
                .iter()
                .fold((0.0f64, 0.0f64), |(low, high), left| (low.min(*left), high.max(*left)));
        }
        if last {
            self.renew();
        }
        (0.0, 0.0)
    }

    /// What is left of the classes after their probabilities: as [`crate::boosting`] does it row by row.
    fn renew(&mut self) {
        let rows = self.class.len();
        if let ([rest], [scores]) = (&mut self.rest[..], &self.scores[..]) {
            for ((rest, scores), class) in rest
                .chunks_mut(TOGETHER)
                .zip(scores.chunks(TOGETHER))
                .zip(self.class.chunks(TOGETHER))
            {
                let mut odds = [0.0; TOGETHER];
                for (odds, score) in odds.iter_mut().zip(scores) {
                    *odds = exp_of_negative(-score.abs());
                }
                for (((rest, odds), score), class) in rest.iter_mut().zip(odds).zip(scores).zip(class) {
                    let (less, more) = (odds / (1.0 + odds), 1.0 / (1.0 + odds));
                    *rest = match (*class == 1, *score > 0.0) {
                        (true, true) => less,
                        (true, false) => more,
                        (false, true) => -more,
                        (false, false) => -less,
                    };
                }
            }
            return;
        }
        for from in (0..rows).step_by(TOGETHER) {
            let to = rows.min(from + TOGETHER);
            let mut highest = [f64::NEG_INFINITY; TOGETHER];
            for scores in &self.scores {
                for (highest, score) in highest.iter_mut().zip(&scores[from..to]) {
                    *highest = highest.max(*score);
                }
            }
            let mut sums = [0.0; TOGETHER];
            for (rest, scores) in self.rest.iter_mut().zip(&self.scores) {
                let scores = scores[from..to].iter().zip(&highest);
                for ((rest, (score, highest)), sum) in rest[from..to].iter_mut().zip(scores).zip(&mut sums) {
                    *rest = exp_of_negative(score - highest);
                    *sum += *rest;
                }
            }
            for (output, rest) in self.rest.iter_mut().enumerate() {
                for ((rest, sum), class) in rest[from..to].iter_mut().zip(&sums).zip(&self.class[from..to]) {
                    *rest = f64::from(u8::from(*class as usize == output)) - *rest / sum;
                }
            }
        }
    }
}
