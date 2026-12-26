//! Growing decision trees, one or a forest of them, level by level or node by node. Which way a node is split depends only on
//! whole numbers: how many rows each bin has, and sums of whole numbers. So the trees are the same whatever the order of the
//! rows, the number of threads, and which rows are in memory.

use std::ops::Range;

use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::interrupt;
use pintaildb_core::execution::kept_rows::{KeptRows, KeptRowsReader, RowsBlock, on_threads};
use pintaildb_core::execution::temporary::{Held, current};
use pintaildb_core::function::ExactSum;

use crate::bins::{Bins, MAX_BINS};
use crate::rows::working_memory;
use crate::sample::{self, GOLDEN, Random, mix};

/// How trees are grown.
#[derive(Clone, Copy)]
pub struct Settings {
    pub trees: usize,
    pub max_depth: u32,
    /// the least rows of a leaf
    pub min_rows: u64,
    pub seed: u64,
    /// whether each tree gets rows drawn at random, as many as there are, and some more than once
    pub draw: bool,
    /// how many inputs are tried for each split
    pub tried: usize,
}

/// What the trees predict.
#[derive(Clone, Copy)]
pub enum Target {
    /// One of so many classes; a row has the number of its class.
    Classes(usize),
    /// A number. For the splits it is taken as a whole number, its distance from `middle` times `scale`.
    Number { middle: f64, scale: f64 },
}

impl Target {
    /// For numbers from `low` to `high`, of `rows` rows.
    pub fn number(low: f64, high: f64, rows: u64) -> Self {
        let middle = low / 2.0 + high / 2.0;
        let half = (high - middle).max(middle - low);
        // so many bits that the sum of all rows, each drawn 15 times, is below 2^62
        let bits = 58 - (64 - rows.leading_zeros() as i32);
        let scale = 2f64.powi(bits.min(52)) / half;
        Self::Number {
            middle,
            // (without a difference, or with one that is all but 0)
            scale: if scale.is_finite() { scale } else { 0.0 },
        }
    }

    /// How many numbers are kept of the rows of a bin: the rows of each class, or the rows and their sum.
    fn width(self) -> usize {
        match self {
            Self::Classes(classes) => classes,
            Self::Number { .. } => 2,
        }
    }

    /// How many numbers a node predicts.
    pub fn values(self) -> usize {
        match self {
            Self::Classes(classes) => classes,
            Self::Number { .. } => 1,
        }
    }

    fn whole(self, value: f64) -> i64 {
        match self {
            Self::Classes(_) => value as i64,
            Self::Number { middle, scale } => ((value - middle) * scale).round() as i64,
        }
    }

    /// Adds a row, `times` times, to the numbers of its bin.
    #[inline(always)]
    fn add(self, cell: &mut [i64], whole: i64, times: i64) {
        match self {
            Self::Classes(_) => cell[whole as usize] += times,
            Self::Number { .. } => {
                cell[0] += times;
                cell[1] += times * whole;
            }
        }
    }

    fn rows(self, cell: &[i64]) -> i64 {
        match self {
            Self::Classes(_) => cell.iter().sum(),
            Self::Number { .. } => cell[0],
        }
    }

    /// By how much a split makes the squared errors of a node with `all` less, with the rows of `left` on one side.
    fn gain(self, left: &[i64], all: &[i64], rows_left: i64, rows: i64) -> f64 {
        let rows_right = rows - rows_left;
        match self {
            Self::Classes(_) => {
                let (mut a, mut b, mut c) = (0.0, 0.0, 0.0);
                for (left, all) in left.iter().zip(all) {
                    let (left, right, all) = (*left as f64, (all - left) as f64, *all as f64);
                    a += left * left;
                    b += right * right;
                    c += all * all;
                }
                a / rows_left as f64 + b / rows_right as f64 - c / rows as f64
            }
            Self::Number { .. } => {
                let by = (i128::from(left[1]) * i128::from(rows) - i128::from(all[1]) * i128::from(rows_left)) as f64;
                by / rows as f64 * (by / rows_left as f64 / rows_right as f64)
            }
        }
    }
}

/// The rows as the trees read them: the bins of the inputs, six in a DOUBLE, then what to predict and, for drawing rows, a hash.
struct Binned {
    reader: KeptRowsReader,
    inputs: usize,
}

const IN_ONE: usize = 6;

impl Binned {
    /// Of rows whose first columns are the inputs, and the next what to predict, which `target` turns into what the trees do.
    fn new(rows: KeptRowsReader, bins: &[Bins], target: impl Fn(f64) -> f64 + Sync, draw: bool) -> Result<Self> {
        let inputs = bins.len();
        let columns = inputs.div_ceil(IN_ONE) + 1 + usize::from(draw);
        let start = || (KeptRows::default(), Vec::new(), Vec::new());
        let parts = rows.read(start, |(kept, values, hashes), block| {
            values.clear();
            values.resize(columns * block.rows, 0.0);
            for (input, bins) in bins.iter().enumerate() {
                let by = (1u64 << (8 * (input % IN_ONE))) as f64;
                let to = &mut values[input / IN_ONE * block.rows..][..block.rows];
                for (to, value) in to.iter_mut().zip(block.column(input)) {
                    *to += by * bins.bin(*value) as f64;
                }
            }
            let at = inputs.div_ceil(IN_ONE) * block.rows;
            for (to, value) in values[at..].iter_mut().zip(block.column(inputs)) {
                *to = target(*value);
            }
            if draw {
                sample::hash(block, inputs + 1, 0, hashes);
                for (to, hash) in values[at + block.rows..].iter_mut().zip(&*hashes) {
                    *to = (hash >> 12) as f64;
                }
            }
            kept.add(columns, values)
        })?;
        drop(rows);
        let mut all = KeptRows::default();
        for (mut part, ..) in parts {
            all.append(&mut part)?;
        }
        Ok(Self {
            reader: all.into_reader()?,
            inputs,
        })
    }

    /// The bins of a block, input by input.
    fn unpack(&self, block: RowsBlock<'_>, bins: &mut Vec<u8>) {
        bins.clear();
        for input in 0..self.inputs {
            let shift = 8 * (input % IN_ONE);
            let packed = block.column(input / IN_ONE).iter();
            bins.extend(packed.map(|value| (*value as u64 >> shift) as u8));
        }
    }

    fn target<'a>(&self, block: &RowsBlock<'a>) -> &'a [f64] {
        block.column(self.inputs.div_ceil(IN_ONE))
    }

    /// How often `tree` has each row of a block.
    fn times(&self, block: &RowsBlock<'_>, tree: usize, settings: &Settings, times: &mut Vec<u8>) {
        times.clear();
        if !settings.draw {
            times.resize(block.rows, 1);
            return;
        }
        let of_tree = mix(settings.seed.wrapping_add(GOLDEN.wrapping_mul(tree as u64 + 1)));
        let hashes = block.column(self.inputs.div_ceil(IN_ONE) + 1);
        times.extend(hashes.iter().map(|hash| draws(mix(*hash as u64 ^ of_tree))));
    }
}

/// How often a row is drawn when as many are drawn as there are (the Poisson distribution with the mean 1), by a random number.
fn draws(random: u64) -> u8 {
    let mut left = (random >> 11) as f64 / (1u64 << 53) as f64;
    let mut likely = 1.0 / std::f64::consts::E;
    let mut times = 0;
    while left >= likely && times < MOST_DRAWS {
        left -= likely;
        times += 1;
        likely /= f64::from(times);
    }
    times
}

const MOST_DRAWS: u8 = 15;

struct Split {
    input: u32,
    /// the last bin that goes to the left, and the next one that a row of the node is in
    last: u8,
    next: u8,
    gain: f64,
}

#[derive(Clone, Copy)]
struct Branch {
    input: u32,
    last: u8,
    threshold: f64,
    gain: f64,
    /// the node of the rows up to the threshold; that of the others is the next one
    children: usize,
}

/// A tree while it grows. The first node is the root.
#[derive(Default)]
struct Growing {
    /// `None` for a leaf, or a node not looked at yet
    nodes: Vec<Option<Branch>>,
    /// what each node predicts
    values: Vec<f64>,
}

impl Growing {
    fn add_node(&mut self, values: usize) -> usize {
        self.nodes.push(None);
        self.values.resize(self.nodes.len() * values, 0.0);
        self.nodes.len() - 1
    }

    fn bytes(&self) -> usize {
        self.nodes.capacity() * size_of::<Option<Branch>>() + self.values.capacity() * size_of::<f64>()
    }
}

/// A tree in the form of a model: each node, then all those of its left side, then those of its right side.
#[derive(Default)]
pub struct Tree {
    /// from 1 on; 0 for a leaf
    pub input: Vec<i32>,
    pub threshold: Vec<f64>,
    /// the node of the rows above the threshold, from 1 on; 0 for a leaf
    pub above: Vec<i32>,
    pub value: Vec<f64>,
}

/// A node still to be split, or to become a leaf.
#[derive(Clone, Copy)]
struct Open {
    tree: usize,
    node: usize,
    depth: u32,
    /// which way it is from the root: 1, and for each step a bit
    path: u64,
    /// about how many rows it has
    rows: u64,
    /// how many inputs were tried without finding a split
    tried: usize,
}

/// What is known of all rows of a node.
#[derive(Clone)]
struct Whole {
    cell: Vec<i64>,
    low: i64,
    high: i64,
    sum: ExactSum,
}

impl Whole {
    fn new(target: Target) -> Self {
        Self {
            cell: vec![0; target.width()],
            low: i64::MAX,
            high: i64::MIN,
            sum: ExactSum::default(),
        }
    }

    fn add(&mut self, target: Target, value: f64, whole: i64, times: u8) {
        target.add(&mut self.cell, whole, i64::from(times));
        self.low = self.low.min(whole);
        self.high = self.high.max(whole);
        if matches!(target, Target::Number { .. }) {
            (0..times).for_each(|_| self.sum.add(value));
        }
    }

    fn combine(&mut self, other: &Self) {
        for (sum, other) in self.cell.iter_mut().zip(&other.cell) {
            *sum += other;
        }
        self.low = self.low.min(other.low);
        self.high = self.high.max(other.high);
        self.sum.combine(&other.sum);
    }

    fn write(&self, target: Target, values: &mut [f64]) {
        let rows = target.rows(&self.cell).max(1) as f64;
        match target {
            Target::Classes(_) => {
                for (value, count) in values.iter_mut().zip(&self.cell) {
                    *value = *count as f64 / rows;
                }
            }
            Target::Number { .. } => values[0] = self.sum.value() / rows,
        }
    }
}

pub struct Forest {
    pub trees: Vec<Tree>,
    /// for each input, its share of how much all splits help
    pub importance: Vec<f64>,
}

/// What growing needs to know.
struct Grower<'a> {
    rows: &'a Binned,
    bins: &'a [Bins],
    /// the inputs that have more than one bin
    varying: Vec<u32>,
    target: Target,
    settings: Settings,
}

/// Grows trees on rows whose first columns are the inputs; the next has what to predict, which `to_target` turns into the
/// number of the class for [`Target::Classes`].
pub fn grow(
    rows: KeptRowsReader,
    target: Target,
    to_target: impl Fn(f64) -> f64 + Sync,
    settings: Settings,
) -> Result<Forest> {
    let inputs = rows.columns() - 1;
    let bins = Bins::choose(&rows, inputs)?;
    let binned = Binned::new(rows, &bins, to_target, settings.draw)?;
    let threads = current().threads().max(1);
    let limit = current().limit();
    let all = binned.reader.rows();
    // A node with few rows is finished by one thread that has them in memory; the rows of larger ones are read by all
    // threads. With enough trees, each thread takes whole ones.
    let few = match threads {
        1 => all,
        _ => (all.saturating_mul(settings.trees as u64) / (4 * threads as u64)).max(1 << 14),
    };
    grow_with(&binned, &bins, target, settings, few, limit)
}

fn grow_with(
    rows: &Binned,
    bins: &[Bins],
    target: Target,
    settings: Settings,
    few: u64,
    limit: usize,
) -> Result<Forest> {
    let grower = Grower {
        rows,
        bins,
        varying: (0..bins.len() as u32)
            .filter(|input| bins[*input as usize].count() > 1)
            .collect(),
        target,
        settings,
    };
    let mut held = working_memory(0)?;
    let mut trees = Vec::with_capacity(settings.trees);
    let mut open = Vec::with_capacity(settings.trees);
    for tree in 0..settings.trees {
        let mut growing = Growing::default();
        let node = growing.add_node(target.values());
        trees.push(growing);
        open.push(Open {
            tree,
            node,
            depth: 0,
            path: 1,
            rows: rows.reader.rows(),
            tried: 0,
        });
    }
    let room = limit / 4;
    let few = few.min((room / grower.bytes_of_row(1)) as u64).min((1 << 28) - 1);
    let mut small: Vec<Open> = Vec::new();
    loop {
        let (less, large): (Vec<Open>, Vec<Open>) = open.into_iter().partition(|open| open.rows <= few);
        small.extend(less);
        if large.is_empty() {
            break;
        }
        open = grower.pass(&mut trees, large, limit / 8)?;
        count(&mut held, &trees)?;
    }
    // the largest first, for the threads to end together
    small.sort_by(|a, b| b.rows.cmp(&a.rows).then(a.tree.cmp(&b.tree)).then(a.path.cmp(&b.path)));
    let mut left = small.as_slice();
    while !left.is_empty() {
        let (batch, rest) = left.split_at(grower.batch_in_memory(left, room));
        left = rest;
        grower.finish(&mut trees, batch)?;
        count(&mut held, &trees)?;
    }

    let mut importance = vec![0.0; bins.len()];
    let trees: Vec<Tree> = trees
        .into_iter()
        .map(|tree| finished(&tree, target.values(), &mut importance))
        .collect();
    let sum: f64 = importance.iter().sum();
    if sum > 0.0 {
        importance.iter_mut().for_each(|share| *share /= sum);
    }
    Ok(Forest { trees, importance })
}

/// Counts what the trees take towards `memory_limit`.
fn count(held: &mut Held, trees: &[Growing]) -> Result<()> {
    let bytes = trees.iter().map(Growing::bytes).sum();
    held.set(bytes, || {
        format!("could not allocate {bytes} bytes for the nodes of trees")
    })
}

/// The tree with its nodes in the order of a model. Adds the shares of its inputs to `importance`.
fn finished(growing: &Growing, values: usize, importance: &mut [f64]) -> Tree {
    let mut tree = Tree::default();
    let mut gains = vec![0.0; importance.len()];
    // the nodes to come, and of which node each is the right side
    let mut next = vec![(0, None)];
    while let Some((node, parent)) = next.pop() {
        let at = tree.input.len();
        if let Some(parent) = parent {
            tree.above[parent] = at as i32 + 1;
        }
        tree.value.extend_from_slice(&growing.values[node * values..][..values]);
        tree.above.push(0);
        match growing.nodes[node] {
            None => {
                tree.input.push(0);
                tree.threshold.push(0.0);
            }
            Some(branch) => {
                tree.input.push(branch.input as i32 + 1);
                tree.threshold.push(branch.threshold);
                gains[branch.input as usize] += branch.gain.max(0.0);
                next.push((branch.children + 1, Some(at)));
                next.push((branch.children, None));
            }
        }
    }
    let sum: f64 = gains.iter().sum();
    if sum > 0.0 {
        for (share, gain) in importance.iter_mut().zip(gains) {
            *share += gain / sum;
        }
    }
    tree
}

/// Of a node in a pass: where its numbers are, and the inputs tried.
struct Looked {
    open: Open,
    inputs: Vec<u32>,
    from: usize,
}

const NONE: u32 = u32::MAX;

impl Grower<'_> {
    /// The inputs to try next for a node, in order.
    fn inputs_of(&self, open: &Open) -> Vec<u32> {
        let tried = self.settings.tried;
        if tried >= self.varying.len() {
            return match open.tried {
                0 => self.varying.clone(),
                _ => Vec::new(),
            };
        }
        let of_node = mix(self.settings.seed ^ mix(GOLDEN.wrapping_mul(open.tree as u64 + 1)) ^ mix(open.path));
        let mut random = Random::new(of_node);
        let mut inputs = self.varying.clone();
        let end = (open.tried + tried).min(inputs.len());
        for at in 0..end {
            let other = at + random.below(inputs.len() - at);
            inputs.swap(at, other);
        }
        let mut inputs = inputs[open.tried.min(end)..end].to_vec();
        inputs.sort_unstable();
        inputs
    }

    /// Whether a node stays a leaf.
    fn is_leaf(&self, whole: &Whole, depth: u32) -> bool {
        whole.low >= whole.high
            || depth >= self.settings.max_depth
            || (self.target.rows(&whole.cell) as u64) < 2 * self.settings.min_rows.max(1)
    }

    /// Looks for a better split than `best` between the bins of an input that have rows, which `present` gives in order.
    fn look(
        &self,
        input: u32,
        cells: &[i64],
        present: impl Iterator<Item = usize>,
        whole: &Whole,
        left: &mut Vec<i64>,
        best: &mut Option<Split>,
    ) {
        let width = self.target.width();
        let least = self.settings.min_rows.max(1) as i64;
        let rows = self.target.rows(&whole.cell);
        left.clear();
        left.resize(width, 0);
        let mut rows_left = 0;
        let mut last = None;
        for bin in present {
            let cell = &cells[bin * width..][..width];
            let rows_here = self.target.rows(cell);
            if rows_here == 0 {
                continue;
            }
            if let Some(last) = last
                && rows_left >= least
                && rows - rows_left >= least
            {
                let gain = self.target.gain(left, &whole.cell, rows_left, rows);
                if best.as_ref().is_none_or(|best| gain > best.gain) {
                    *best = Some(Split {
                        input,
                        last,
                        next: bin as u8,
                        gain,
                    });
                }
            }
            for (sum, value) in left.iter_mut().zip(cell) {
                *sum += value;
            }
            rows_left += rows_here;
            last = Some(bin as u8);
        }
    }

    fn branch(&self, split: &Split, children: usize) -> Branch {
        let bins = &self.bins[split.input as usize];
        Branch {
            input: split.input,
            last: split.last,
            threshold: bins.threshold(split.last.into(), split.next.into()),
            gain: split.gain,
            children,
        }
    }

    /// Reads all rows once to split some of the nodes `open`, as many as have room in `room` bytes. Gives those that are left,
    /// and the new ones.
    fn pass(&self, trees: &mut [Growing], open: Vec<Open>, room: usize) -> Result<Vec<Open>> {
        let width = self.target.width();
        let threads = current().threads().max(1).min(self.rows.reader.rows() as usize);
        let mut size = 0;
        let mut looked: Vec<Looked> = Vec::new();
        let mut later = Vec::new();
        for open in open {
            let inputs = self.inputs_of(&open);
            let more: usize = inputs
                .iter()
                .map(|input| self.bins[*input as usize].count() * width)
                .sum();
            if !looked.is_empty() && (size + more) * size_of::<i64>() * (threads + 1) > room {
                later.push(open);
                continue;
            }
            looked.push(Looked {
                open,
                inputs,
                from: size,
            });
            size += more;
        }
        let each = size * size_of::<i64>() + looked.len() * (size_of::<Whole>() + width * size_of::<i64>());
        let _held = working_memory(each * (threads + 1))?;

        // where each node of a tree is among those looked at
        let mut places: Vec<Vec<u32>> = vec![Vec::new(); trees.len()];
        for (at, looked) in looked.iter().enumerate() {
            let places = &mut places[looked.open.tree];
            places.resize(trees[looked.open.tree].nodes.len(), NONE);
            places[looked.open.node] = at as u32;
        }
        struct Own {
            cells: Vec<i64>,
            wholes: Vec<Whole>,
            bins: Vec<u8>,
            times: Vec<u8>,
        }
        let start = || Own {
            cells: vec![0; size],
            wholes: vec![Whole::new(self.target); looked.len()],
            bins: Vec::new(),
            times: Vec::new(),
        };
        let growing: &[Growing] = trees;
        let parts = self.rows.reader.read(start, |own, block| {
            self.rows.unpack(block, &mut own.bins);
            let values = self.rows.target(&block);
            for (tree, places) in places.iter().enumerate().filter(|(_, places)| !places.is_empty()) {
                self.rows.times(&block, tree, &self.settings, &mut own.times);
                for (row, &times) in own.times.iter().enumerate().filter(|(_, times)| **times > 0) {
                    let place = places[find(&growing[tree], &own.bins, block.rows, row)];
                    if place == NONE {
                        continue;
                    }
                    let whole = self.target.whole(values[row]);
                    own.wholes[place as usize].add(self.target, values[row], whole, times);
                    let looked = &looked[place as usize];
                    let mut from = looked.from;
                    for &input in &looked.inputs {
                        let bin = usize::from(own.bins[input as usize * block.rows + row]);
                        let cell = &mut own.cells[from + bin * width..][..width];
                        self.target.add(cell, whole, i64::from(times));
                        from += self.bins[input as usize].count() * width;
                    }
                }
            }
            Ok(())
        })?;
        let mut parts = parts.into_iter();
        let mut all = parts.next().unwrap_or_else(start);
        for part in parts {
            for (sum, other) in all.cells.iter_mut().zip(&part.cells) {
                *sum += other;
            }
            for (whole, other) in all.wholes.iter_mut().zip(&part.wholes) {
                whole.combine(other);
            }
        }

        let values = self.target.values();
        let mut left = Vec::new();
        for (looked, whole) in looked.iter().zip(&all.wholes) {
            let open = looked.open;
            let tree = &mut trees[open.tree];
            whole.write(self.target, &mut tree.values[open.node * values..][..values]);
            if self.is_leaf(whole, open.depth) || looked.inputs.is_empty() {
                continue;
            }
            let mut best = None;
            let mut from = looked.from;
            for &input in &looked.inputs {
                let bins = self.bins[input as usize].count();
                let cells = &all.cells[from..][..bins * width];
                self.look(input, cells, 0..bins, whole, &mut left, &mut best);
                from += bins * width;
            }
            let Some(split) = best else {
                later.push(Open {
                    tried: open.tried + looked.inputs.len(),
                    ..open
                });
                continue;
            };
            let children = tree.add_node(values);
            tree.add_node(values);
            tree.nodes[open.node] = Some(self.branch(&split, children));
            let rows = self.target.rows(&whole.cell) as u64;
            let rows_left = self.rows_left(&all.cells, looked, &split);
            for (side, rows) in [(0, rows_left), (1, rows - rows_left)] {
                later.push(Open {
                    tree: open.tree,
                    node: children + side,
                    depth: open.depth + 1,
                    path: 2 * open.path + side as u64,
                    rows,
                    tried: 0,
                });
            }
        }
        Ok(later)
    }

    /// How many rows of a node go to the left.
    fn rows_left(&self, cells: &[i64], looked: &Looked, split: &Split) -> u64 {
        let width = self.target.width();
        let before = looked.inputs.iter().take_while(|input| **input != split.input);
        let from = looked.from
            + before
                .map(|input| self.bins[*input as usize].count() * width)
                .sum::<usize>();
        let cells = &cells[from..][..(usize::from(split.last) + 1) * width];
        cells
            .chunks_exact(width)
            .map(|cell| self.target.rows(cell) as u64)
            .sum()
    }

    /// The bytes that a row takes in memory in `nodes` nodes at once. Twice, as the threads' parts are put together.
    fn bytes_of_row(&self, nodes: usize) -> usize {
        2 * (self.rows.inputs + 2 * size_of::<f64>() + nodes * size_of::<u32>())
    }

    /// How many of the nodes `open` can be in memory together, at least one.
    fn batch_in_memory(&self, open: &[Open], room: usize) -> usize {
        let mut rows = 0u64;
        let all = self.rows.reader.rows();
        let fits = open.iter().take_while(|open| {
            rows += open.rows;
            let bytes = rows.min(all) as f64 * self.bytes_of_row(0) as f64 + rows as f64 * 8.0;
            bytes <= room as f64 && rows.min(all) < 1 << 28
        });
        fits.count().max(1)
    }

    /// Brings the rows of the nodes `open` to memory, and grows each to its end, on several threads.
    fn finish(&self, trees: &mut [Growing], open: &[Open]) -> Result<()> {
        let all = self.rows.reader.rows();
        let rows: u64 = open.iter().map(|open| open.rows).sum();
        let bytes = rows.min(all) as usize * self.bytes_of_row(0) + rows as usize * 2 * size_of::<u32>();
        let _held = working_memory(bytes)?;
        let mut places: Vec<Vec<u32>> = vec![Vec::new(); trees.len()];
        for (at, open) in open.iter().enumerate() {
            let places = &mut places[open.tree];
            places.resize(trees[open.tree].nodes.len(), NONE);
            places[open.node] = at as u32;
        }
        let growing: &[Growing] = trees;
        struct Own {
            memory: InMemory,
            rows: Vec<Vec<u32>>,
            bins: Vec<u8>,
            times: Vec<u8>,
            /// where a row of the block is in memory
            at: Vec<u32>,
        }
        let start = || Own {
            memory: InMemory::new(self.rows.inputs),
            rows: vec![Vec::new(); open.len()],
            bins: Vec::new(),
            times: Vec::new(),
            at: Vec::new(),
        };
        let parts = self.rows.reader.read(start, |own, block| {
            self.rows.unpack(block, &mut own.bins);
            own.at.clear();
            own.at.resize(block.rows, NONE);
            let mut next = own.memory.values.len() as u32;
            for (tree, places) in places.iter().enumerate().filter(|(_, places)| !places.is_empty()) {
                self.rows.times(&block, tree, &self.settings, &mut own.times);
                for (row, &times) in own.times.iter().enumerate().filter(|(_, times)| **times > 0) {
                    let place = places[find(&growing[tree], &own.bins, block.rows, row)];
                    if place == NONE {
                        continue;
                    }
                    if own.at[row] == NONE {
                        own.at[row] = next;
                        next += 1;
                    }
                    own.rows[place as usize].push(own.at[row] | u32::from(times) << ROW_BITS);
                }
            }
            // (in the order in which they were found)
            let mut found: Vec<(u32, u32)> = (0..block.rows as u32)
                .map(|row| (own.at[row as usize], row))
                .filter(|(at, _)| *at != NONE)
                .collect();
            found.sort_unstable();
            own.memory.add(self, &own.bins, self.rows.target(&block), &found);
            Ok(())
        })?;
        let mut memory = InMemory::new(self.rows.inputs);
        let mut rows: Vec<Vec<u32>> = vec![Vec::new(); open.len()];
        for part in parts {
            let from = memory.values.len() as u32;
            memory.append(part.memory);
            for (rows, part) in rows.iter_mut().zip(part.rows) {
                rows.extend(part.into_iter().map(|row| row + from));
            }
        }
        let rows: Vec<std::sync::Mutex<Vec<u32>>> = rows.into_iter().map(std::sync::Mutex::new).collect();
        let grown = on_threads(open.len(), |at| {
            let mut rows = match rows[at].lock() {
                Ok(mut rows) => std::mem::take(&mut *rows),
                Err(_) => return Err(Error::new(ErrorKind::Internal, "the rows of a node are lost")),
            };
            let mut branch = Growing::default();
            let root = branch.add_node(self.target.values());
            let mut buffers = Buffers::default();
            self.grow_in_memory(
                &memory,
                &mut rows,
                Open { node: root, ..open[at] },
                &mut branch,
                &mut buffers,
            )?;
            Ok(branch)
        })?;
        let values = self.target.values();
        for (open, grown) in open.iter().zip(grown) {
            // its first node takes the place of the open one, the others come after those there are
            let tree = &mut trees[open.tree];
            let from = tree.nodes.len() - 1;
            let moved = |branch: Option<Branch>| {
                branch.map(|branch| Branch {
                    children: branch.children + from,
                    ..branch
                })
            };
            tree.nodes[open.node] = moved(grown.nodes[0]);
            tree.nodes.extend(grown.nodes[1..].iter().map(|branch| moved(*branch)));
            tree.values[open.node * values..][..values].copy_from_slice(&grown.values[..values]);
            tree.values.extend_from_slice(&grown.values[values..]);
        }
        Ok(())
    }

    /// Grows the node `open` of `tree`, which has `rows`, and all below it.
    fn grow_in_memory(
        &self,
        memory: &InMemory,
        rows: &mut [u32],
        open: Open,
        tree: &mut Growing,
        buffers: &mut Buffers,
    ) -> Result<()> {
        interrupt::check()?;
        let mut whole = Whole::new(self.target);
        for &row in rows.iter() {
            let (row, times) = parts_of(row);
            whole.add(self.target, memory.values[row], memory.wholes[row], times);
        }
        let values = self.target.values();
        whole.write(self.target, &mut tree.values[open.node * values..][..values]);
        if self.is_leaf(&whole, open.depth) {
            return Ok(());
        }
        let mut best = None;
        let mut tried = open.tried;
        while best.is_none() {
            let inputs = self.inputs_of(&Open { tried, ..open });
            if inputs.is_empty() {
                return Ok(());
            }
            tried += inputs.len();
            for input in inputs {
                self.look_in_memory(memory, rows, input, &whole, buffers, &mut best);
            }
        }
        let Some(split) = best else { return Ok(()) };
        let bins = &memory.bins[split.input as usize];
        let is_left = |row: u32| bins[parts_of(row).0] <= split.last;
        let mut middle = 0;
        for at in 0..rows.len() {
            if is_left(rows[at]) {
                rows.swap(at, middle);
                middle += 1;
            }
        }
        let children = tree.add_node(values);
        tree.add_node(values);
        tree.nodes[open.node] = Some(self.branch(&split, children));
        let (left, right) = rows.split_at_mut(middle);
        for (side, rows) in [left, right].into_iter().enumerate() {
            let child = Open {
                node: children + side,
                depth: open.depth + 1,
                path: 2 * open.path + side as u64,
                tried: 0,
                ..open
            };
            self.grow_in_memory(memory, rows, child, tree, buffers)?;
        }
        Ok(())
    }

    fn look_in_memory(
        &self,
        memory: &InMemory,
        rows: &[u32],
        input: u32,
        whole: &Whole,
        buffers: &mut Buffers,
        best: &mut Option<Split>,
    ) {
        let width = self.target.width();
        let bins = &memory.bins[input as usize];
        let Buffers { cells, left } = buffers;
        cells.resize(MAX_BINS * width, 0);
        // which bins have rows: only those are looked at and cleared, as most nodes have few rows
        let mut present = [0u64; 4];
        for &row in rows {
            let (row, times) = parts_of(row);
            let bin = usize::from(bins[row]);
            present[bin / 64] |= 1 << (bin % 64);
            let cell = &mut cells[bin * width..][..width];
            self.target.add(cell, memory.wholes[row], i64::from(times));
        }
        self.look(input, cells, ones(present), whole, left, best);
        for bin in ones(present) {
            cells[bin * width..][..width].fill(0);
        }
    }
}

/// The places of the bits that are 1, in order.
fn ones(words: [u64; 4]) -> impl Iterator<Item = usize> {
    words.into_iter().enumerate().flat_map(|(at, mut word)| {
        std::iter::from_fn(move || {
            let bit = word.trailing_zeros() as usize;
            (word != 0).then(|| {
                word &= word - 1;
                at * 64 + bit
            })
        })
    })
}

/// The node of `tree` that a row of a block comes to, whose bins are input by input.
#[inline]
fn find(tree: &Growing, bins: &[u8], rows: usize, row: usize) -> usize {
    let mut node = 0;
    while let Some(branch) = &tree.nodes[node] {
        let bin = bins[branch.input as usize * rows + row];
        node = branch.children + usize::from(bin > branch.last);
    }
    node
}

/// A row in memory and how often a tree has it are one number: the row in the low bits.
const ROW_BITS: u32 = 28;

#[inline(always)]
fn parts_of(row: u32) -> (usize, u8) {
    ((row & ((1 << ROW_BITS) - 1)) as usize, (row >> ROW_BITS) as u8)
}

#[derive(Default)]
struct Buffers {
    /// of each bin; all 0 between uses
    cells: Vec<i64>,
    left: Vec<i64>,
}

/// Rows in memory.
struct InMemory {
    /// for each input
    bins: Vec<Vec<u8>>,
    /// what to predict, as it is and as a whole number
    values: Vec<f64>,
    wholes: Vec<i64>,
}

impl InMemory {
    fn new(inputs: usize) -> Self {
        Self {
            bins: vec![Vec::new(); inputs],
            values: Vec::new(),
            wholes: Vec::new(),
        }
    }

    /// Adds rows of a block, by the second numbers of `found`.
    fn add(&mut self, grower: &Grower<'_>, bins: &[u8], values: &[f64], found: &[(u32, u32)]) {
        let of = |input: usize| -> Range<usize> { input * values.len()..(input + 1) * values.len() };
        for (input, to) in self.bins.iter_mut().enumerate() {
            let column = &bins[of(input)];
            to.extend(found.iter().map(|(_, row)| column[*row as usize]));
        }
        self.values.extend(found.iter().map(|(_, row)| values[*row as usize]));
        self.wholes
            .extend(found.iter().map(|(_, row)| grower.target.whole(values[*row as usize])));
    }

    fn append(&mut self, other: Self) {
        for (to, other) in self.bins.iter_mut().zip(other.bins) {
            to.extend_from_slice(&other);
        }
        self.values.extend_from_slice(&other.values);
        self.wholes.extend_from_slice(&other.wholes);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 5000 rows with three inputs, a class of 3 and a number.
    fn rows(number: bool, draw: bool) -> (Binned, Vec<Bins>, Target) {
        let count = 5000;
        let mut values = Vec::new();
        for input in 0..3 {
            values.extend((0..count).map(|i| f64::from(i * [37, 101, 7][input] % [997, 13, 4001][input])));
        }
        let class = |i: i32| f64::from((i * 37 % 997 / 300 + i * 101 % 13 / 5 + i % 2) % 3);
        values.extend((0..count).map(|i| {
            if number {
                class(i) * 1.7 + f64::from(i % 11)
            } else {
                class(i)
            }
        }));
        let mut kept = KeptRows::default();
        kept.add(4, &values).unwrap();
        let reader = kept.into_reader().unwrap();
        let bins = Bins::choose(&reader, 3).unwrap();
        let target = match number {
            true => Target::number(0.0, 13.4, count as u64),
            false => Target::Classes(3),
        };
        (Binned::new(reader, &bins, |value| value, draw).unwrap(), bins, target)
    }

    #[test]
    fn trees_do_not_depend_on_the_way_they_grow() {
        for (number, draw) in [(false, false), (true, false), (false, true), (true, true)] {
            let (rows, bins, target) = rows(number, draw);
            let settings = Settings {
                trees: if draw { 5 } else { 1 },
                max_depth: 9,
                min_rows: 2,
                seed: 3,
                draw,
                tried: if draw { 1 } else { 3 },
            };
            let grow = |few, limit| grow_with(&rows, &bins, target, settings, few, limit).unwrap();
            // all in memory; all by passes; both; and in many batches
            let first = grow(5000, 1 << 30);
            assert!(first.trees[0].input.len() > 100);
            for (few, limit) in [(0, 1 << 30), (400, 1 << 30), (400, 1 << 18), (5000, 1 << 18)] {
                let other = grow(few, limit);
                assert_eq!(first.importance, other.importance, "{number} {draw} {few} {limit}");
                for (a, b) in first.trees.iter().zip(&other.trees) {
                    assert_eq!(a.input, b.input);
                    assert_eq!(a.threshold, b.threshold);
                    assert_eq!(a.above, b.above);
                    assert_eq!(a.value, b.value);
                }
            }
        }
    }

    #[test]
    fn rows_are_drawn_once_on_average() {
        let mut counts = [0u32; 16];
        for i in 0..100_000 {
            counts[usize::from(draws(mix(i)))] += 1;
        }
        let drawn: u32 = counts.iter().zip(0..).map(|(count, times)| count * times).sum();
        assert!((99_000..101_000).contains(&drawn), "{drawn}");
        assert!((36_300..37_300).contains(&counts[0]), "{}", counts[0]);
    }

    #[test]
    fn bits_in_order() {
        assert_eq!(ones([5, 0, 1 << 63, 2]).collect::<Vec<_>>(), [0, 2, 191, 193]);
    }
}
