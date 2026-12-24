// Ported from cpp-baseline/src/function/window/window_segment_tree.cpp (`WindowSegmentTreePart`) @ rust-port-baseline;
// the other structures answer what the merge sort trees of C++ (window_merge_sort_tree.cpp, window_index_tree.cpp,
// window_distinct_aggregator.cpp) do
//
//! What answers questions about the frames of a window without going through the rows of each: which of its rows
//! count ([`Usable`]), their sums ([`PrefixSums`]), a fold of them ([`SegmentTree`]), the one at a place of their
//! order ([`RankIndex`]), and what the distinct values among them add up to ([`distinct_sums`]).
//!
//! Positions are those of a part of the window operator, partitions and all: a frame lies in one partition, so what
//! is built over several of them serves each.

use crate::execution::{interrupt, workers};
use pintaildb_common::Result;
use std::ops::Range;

/// The rows or nodes that a thread takes at least, of those an index is built over.
const MORSEL: usize = 1 << 14;

/// `count` things in ranges for `threads` threads to take one after another, each from a multiple of `step` on; all in
/// one for one thread, or where they are few.
pub(super) fn morsels(count: usize, threads: usize, step: usize) -> Vec<Range<usize>> {
    let ranges = if threads < 2 {
        1
    } else {
        (count / MORSEL).clamp(1, threads * 4)
    };
    let cut = |at: usize| {
        if at == ranges {
            count
        } else {
            count * at / ranges / step * step
        }
    };
    (0..ranges).map(|at| cut(at)..cut(at + 1)).collect()
}

/// `count` values, which `task` writes a range at a time, given the range and the places of its values.
pub(super) fn written<T: Copy + Default + Send>(
    count: usize,
    threads: usize,
    task: impl Fn(Range<usize>, &mut [T]) -> Result<()> + Sync,
) -> Result<Vec<T>> {
    let mut values = vec![T::default(); count];
    let mut rest = values.as_mut_slice();
    let mut tasks = Vec::new();
    for range in morsels(count, threads, 1) {
        let places;
        (places, rest) = rest.split_at_mut(range.len());
        let task = &task;
        tasks.push(move || task(range, places));
    }
    if tasks.len() == 1 {
        tasks.remove(0)()?;
    } else {
        workers::each(tasks)?;
    }
    Ok(values)
}

/// `WindowSegmentTree::TREE_FANOUT`
pub const FANOUT: usize = 16;

/// The positions that count: those FILTER lets in, and where NULLs are left out, those with a value.
pub struct Usable {
    count: usize,
    /// before each position, and at last of all, how many count; empty where all do
    before: Vec<u32>,
    /// the positions that count, ascending; `None` where all do
    positions: Option<Vec<u32>>,
}

impl Usable {
    /// All of `count` positions.
    pub fn all(count: usize) -> Self {
        Self {
            count,
            before: Vec::new(),
            positions: None,
        }
    }

    pub fn new(count: usize, usable: impl Fn(usize) -> bool) -> Self {
        if (0..count).all(&usable) {
            return Self::all(count);
        }
        let mut before = Vec::with_capacity(count + 1);
        let mut positions = Vec::with_capacity(count);
        for position in 0..count {
            before.push(positions.len() as u32);
            if usable(position) {
                positions.push(position as u32);
            }
        }
        before.push(positions.len() as u32);
        Self {
            count: positions.len(),
            before,
            positions: Some(positions),
        }
    }

    /// How many there are.
    pub fn len(&self) -> usize {
        self.count
    }

    /// The places in the list of them that the positions `begin..end` have.
    #[inline]
    pub fn places(&self, (begin, end): (usize, usize)) -> (usize, usize) {
        if self.before.is_empty() {
            return (begin, end);
        }
        (self.before[begin] as usize, self.before[end] as usize)
    }

    /// The position at a place in the list.
    #[inline]
    pub fn position(&self, place: usize) -> usize {
        self.positions
            .as_ref()
            .map_or(place, |positions| positions[place] as usize)
    }

    /// The `nth` one of the positions in `frames`, which follow each other.
    pub fn nth(&self, frames: &[(usize, usize)], mut nth: usize) -> Option<usize> {
        for &frame in frames {
            let (from, to) = self.places(frame);
            if nth < to - from {
                return Some(self.position(from + nth));
            }
            nth -= to - from;
        }
        None
    }

    /// How many of the positions in `frames` count.
    pub fn count(&self, frames: &[(usize, usize)]) -> usize {
        frames
            .iter()
            .map(|&frame| {
                let (from, to) = self.places(frame);
                to - from
            })
            .sum()
    }
}

/// The sums of integers of at most 64 bits before each place: those of a frame are the difference of two. None can
/// overflow, as there are fewer than 2^64 of them.
pub struct PrefixSums(Vec<i128>);

impl PrefixSums {
    /// Of `count` values, on up to `threads` threads: those add up ranges of them, and then go through these again
    /// from the sum of the ones before.
    pub fn new(count: usize, threads: usize, value: impl Fn(usize) -> i128 + Sync) -> Result<Self> {
        let ranges = morsels(count + 1, threads, 1);
        let all_but_last = ranges.len() - 1;
        let parts = workers::parts(threads, all_but_last, |range| {
            Ok(ranges[range].clone().map(&value).sum::<i128>())
        })?;
        let mut before = vec![0i128];
        for part in parts {
            before.push(before[before.len() - 1] + part);
        }
        written(count + 1, threads, |range, sums: &mut [i128]| {
            let at = ranges.partition_point(|other| other.end <= range.start);
            let mut sum = before[at];
            for (place, to) in range.zip(sums) {
                *to = sum;
                if place < count {
                    sum += value(place);
                }
            }
            Ok(())
        })
        .map(Self)
    }

    #[inline]
    pub fn sum(&self, (from, to): (usize, usize)) -> i128 {
        self.0[to] - self.0[from]
    }
}

/// What a [`SegmentTree`] folds rows into.
pub trait Fold: Sync {
    /// Whether a state for each row is little to keep.
    const SMALL: bool = true;
    /// Whether the last digits of a state depend on how the rows are put together.
    const ROUNDS: bool = false;
    type State: Copy + Send + Sync;
    fn empty(&self) -> Self::State;
    /// Adds the row at `position`, if it counts.
    fn add(&self, state: &mut Self::State, position: usize);
    fn combine(&self, state: &mut Self::State, other: &Self::State);
    /// [`Self::add`] of each of the `positions`.
    #[inline]
    fn add_range(&self, state: &mut Self::State, positions: Range<usize>) {
        positions.for_each(|position| self.add(state, position));
    }
}

/// `WindowSegmentTree`: the folds of each 16 rows, of each 16 of those, and so on. Its nodes, and the order in which
/// a frame puts them together (from its first rows to its last, as C++ does for what it calls order dependent, sums of
/// floating point numbers among them), are those of C++, so that rounding is too.
pub struct SegmentTree<F: Fold> {
    fold: F,
    /// the folds of 16 rows, then of 16 nodes of the level before, up to the level of one node
    levels: Vec<Vec<F::State>>,
}

impl<F: Fold> SegmentTree<F> {
    /// Of the rows `0..count`, on up to `threads` threads.
    pub fn new(fold: F, count: usize, threads: usize) -> Result<Self> {
        let mut levels: Vec<Vec<F::State>> = Vec::new();
        let mut size = count;
        while size > 1 {
            let below = levels.last();
            let ranges = morsels(size, threads, FANOUT);
            let mut nodes = workers::parts(threads, ranges.len(), |range| {
                let range = ranges[range].clone();
                let mut level = Vec::with_capacity(range.len().div_ceil(FANOUT));
                for begin in range.clone().step_by(FANOUT) {
                    if begin.is_multiple_of(FANOUT * 256) {
                        interrupt::check()?;
                    }
                    let mut state = fold.empty();
                    let group = begin..(begin + FANOUT).min(range.end);
                    match below {
                        None => fold.add_range(&mut state, group),
                        Some(below) => below[group].iter().for_each(|node| fold.combine(&mut state, node)),
                    }
                    level.push(state);
                }
                Ok(level)
            })?;
            let level = if nodes.len() == 1 {
                nodes.remove(0)
            } else {
                nodes.concat()
            };
            size = level.len();
            levels.push(level);
        }
        Ok(Self { fold, levels })
    }

    fn rows(&self, state: &mut F::State, begin: usize, end: usize) {
        self.fold.add_range(state, begin..end);
    }

    /// Nodes `begin..end` of `level`, which is at least 1: level 0 are the rows.
    fn nodes(&self, state: &mut F::State, level: usize, begin: usize, end: usize) {
        for node in &self.levels[level - 1][begin..end] {
            self.fold.combine(state, node);
        }
    }

    /// `WindowSegmentTreePart::EvaluateUpperLevels`
    fn upper_levels(&self, state: &mut F::State, mut begin: usize, mut end: usize) {
        // the nodes right of those above them: in order, they come after them
        let mut right = [(0, 0); usize::BITS as usize / 4 + 1];
        let mut level = 0;
        loop {
            let (mut parent_begin, parent_end) = (begin / FANOUT, end / FANOUT);
            if parent_begin == parent_end {
                if level > 0 {
                    self.nodes(state, level, begin, end);
                }
                break;
            }
            let group_begin = parent_begin * FANOUT;
            if begin != group_begin {
                if level > 0 {
                    self.nodes(state, level, begin, group_begin + FANOUT);
                }
                parent_begin += 1;
            }
            let group_end = parent_end * FANOUT;
            if end != group_end {
                right[level] = (group_end, end);
            }
            (begin, end) = (parent_begin, parent_end);
            level += 1;
        }
        for level in (1..level).rev() {
            let (begin, end) = right[level];
            self.nodes(state, level, begin, end);
        }
    }

    /// The fold of the row `first`, if there is one, and the rows `begin..end` after it, as
    /// `WindowSegmentTreePart::Evaluate` puts it together.
    pub fn evaluate(&self, first: Option<usize>, (begin, end): (usize, usize)) -> F::State {
        let mut state = self.fold.empty();
        if let Some(first) = first {
            self.fold.add(&mut state, first);
        }
        if begin >= end {
            return state;
        }
        if begin / FANOUT == end / FANOUT {
            self.rows(&mut state, begin, end);
            return state;
        }
        self.rows(&mut state, begin, begin.next_multiple_of(FANOUT));
        self.upper_levels(&mut state, begin, end);
        self.rows(&mut state, end / FANOUT * FANOUT, end);
        state
    }

    /// By how many rows a tree may start later, if at a multiple of it, for frames of up to `width` rows to be put together
    /// alike: no larger node fits in them.
    pub fn alignment(width: usize) -> usize {
        match width {
            0 => 1,
            width => FANOUT.pow(width.ilog(FANOUT)),
        }
    }

    pub fn fold(&self) -> &F {
        &self.fold
    }
}

/// The folds of the first rows, one row more each time, as [`SegmentTree::evaluate`] puts them together, without a tree.
pub struct FirstRows<'a, F: Fold> {
    fold: &'a F,
    rows: usize,
    state: F::State,
    /// the fold of the whole nodes, before the rows after them
    whole: F::State,
    /// of the rows after them
    node: F::State,
    /// by level, the last nodes that are in none above
    nodes: Vec<Vec<F::State>>,
}

impl<'a, F: Fold> FirstRows<'a, F> {
    pub fn new(fold: &'a F) -> Self {
        Self {
            fold,
            rows: 0,
            state: fold.empty(),
            whole: fold.empty(),
            node: fold.empty(),
            nodes: Vec::new(),
        }
    }

    /// How many there are.
    pub fn rows(&self) -> usize {
        self.rows
    }

    pub fn state(&self) -> F::State {
        self.state
    }

    #[inline]
    pub fn add(&mut self) {
        self.fold.add(&mut self.state, self.rows);
        self.fold.add(&mut self.node, self.rows);
        self.rows += 1;
        if self.rows.is_multiple_of(FANOUT) {
            self.end_node();
        }
    }

    fn end_node(&mut self) {
        let mut node = std::mem::replace(&mut self.node, self.fold.empty());
        let together = |state: &mut F::State, nodes: &[F::State]| {
            nodes.iter().for_each(|node| self.fold.combine(state, node));
        };
        let mut level = 0;
        loop {
            if self.nodes.len() == level {
                self.nodes.push(Vec::with_capacity(FANOUT));
            }
            let nodes = &mut self.nodes[level];
            nodes.push(node);
            if nodes.len() < FANOUT {
                break;
            }
            node = self.fold.empty();
            together(&mut node, nodes);
            nodes.clear();
            level += 1;
        }
        if level == 0 {
            self.fold.combine(&mut self.whole, &node);
        } else {
            // the nodes of the highest level come first
            self.whole = self.fold.empty();
            for nodes in self.nodes.iter().rev() {
                together(&mut self.whole, nodes);
            }
        }
        self.state = self.whole;
    }
}

/// 64 bits of a level of a [`RankIndex`], and how many zeros come before them.
#[derive(Clone, Copy, Default, PartialEq)]
struct Word {
    bits: u64,
    zeros: u32,
}

/// Puts the `numbers` with a zero at `bit` into `to_zeros` and the others into `to_ones`, and the bits into `words`,
/// where `before` zeros come before them.
fn split(numbers: &[u32], bit: u32, before: u32, to_zeros: &mut [u32], to_ones: &mut [u32], words: &mut [Word]) {
    let (mut zeros, mut ones) = (0, 0);
    for (numbers, word) in numbers.chunks(64).zip(words) {
        word.zeros = before + zeros as u32;
        for (at, &number) in numbers.iter().enumerate() {
            if number >> bit & 1 == 1 {
                word.bits |= 1 << at;
                to_ones[ones] = number;
                ones += 1;
            } else {
                to_zeros[zeros] = number;
                zeros += 1;
            }
        }
    }
}

/// Numbers in a sequence, all different and less than some bound, of which it finds the least but `n` in any ranges
/// of the sequence, and counts those less than a number, in as many steps as the bound has bits: a wavelet matrix.
/// The numbers are the places of rows in an order.
pub struct RankIndex {
    /// from the most significant bit of the numbers on, that bit of each, in the order the levels before leave them
    /// (those with a zero first); and how many zeros there are
    levels: Vec<(Vec<Word>, u32)>,
}

impl RankIndex {
    /// `bound` is more than each of `numbers`. Up to `threads` threads build it.
    pub fn new(mut numbers: Vec<u32>, bound: usize, threads: usize) -> Result<Self> {
        let bits = usize::BITS - bound.saturating_sub(1).leading_zeros();
        let mut levels = Vec::with_capacity(bits as usize);
        let ranges = morsels(numbers.len(), threads, 64);
        let mut next = vec![0u32; numbers.len()];
        for bit in (0..bits).rev() {
            interrupt::check()?;
            let mut words = vec![Word::default(); numbers.len() / 64 + 1];
            let zeros_of = workers::parts(threads, ranges.len(), |range| {
                let numbers = &numbers[ranges[range].clone()];
                Ok(numbers.iter().filter(|&&number| number >> bit & 1 == 0).count())
            })?;
            let zeros: usize = zeros_of.iter().sum();
            // the zeros go to the front as they come, and the ones after them: each range has a place for either
            let (mut to_zeros, mut to_ones) = next.split_at_mut(zeros);
            let (mut to_words, last) = words.split_at_mut(numbers.len().div_ceil(64));
            last.iter_mut().for_each(|word| word.zeros = zeros as u32);
            let mut before = 0;
            let mut tasks = Vec::with_capacity(ranges.len());
            for (range, &zeros) in ranges.iter().zip(&zeros_of) {
                let (zero_places, one_places, range_words);
                (zero_places, to_zeros) = to_zeros.split_at_mut(zeros);
                (one_places, to_ones) = to_ones.split_at_mut(range.len() - zeros);
                (range_words, to_words) = to_words.split_at_mut(range.len().div_ceil(64));
                let numbers = &numbers[range.clone()];
                let first = before;
                before += zeros as u32;
                tasks.push(move || {
                    split(numbers, bit, first, zero_places, one_places, range_words);
                    Ok(())
                });
            }
            if let [_] = tasks.as_slice() {
                tasks.remove(0)()?;
            } else {
                workers::each(tasks)?;
            }
            std::mem::swap(&mut numbers, &mut next);
            levels.push((words, zeros as u32));
        }
        Ok(Self { levels })
    }

    /// How many zeros a level has before `at`.
    #[inline]
    fn zeros_before(words: &[Word], at: usize) -> usize {
        let word = words[at / 64];
        let below = at % 64;
        let ones = (word.bits & ((1u64 << below) - 1)).count_ones() as usize;
        word.zeros as usize + below - ones
    }

    /// The number in `ranges` that `nth` of them are less than, which there has to be.
    pub fn nth(&self, ranges: &[(usize, usize)], mut nth: usize) -> usize {
        let mut storage = [(0, 0); 3];
        let ranges_now = &mut storage[..ranges.len()];
        ranges_now.copy_from_slice(ranges);
        let mut number = 0;
        for (words, zeros) in &self.levels {
            let mut below = [(0, 0); 3];
            let mut count = 0;
            for (range, zero) in ranges_now.iter().zip(&mut below) {
                *zero = (Self::zeros_before(words, range.0), Self::zeros_before(words, range.1));
                count += zero.1 - zero.0;
            }
            number <<= 1;
            if nth < count {
                ranges_now.copy_from_slice(&below[..ranges.len()]);
            } else {
                nth -= count;
                number |= 1;
                for (range, zero) in ranges_now.iter_mut().zip(below) {
                    *range = (*zeros as usize + range.0 - zero.0, *zeros as usize + range.1 - zero.1);
                }
            }
        }
        number
    }

    /// How many numbers in `ranges` are less than `bound`.
    pub fn count_below(&self, ranges: &[(usize, usize)], bound: usize) -> usize {
        ranges
            .iter()
            .map(|&(mut from, mut to)| {
                if bound >> self.levels.len() != 0 {
                    return to - from;
                }
                let mut count = 0;
                for (level, (words, zeros)) in self.levels.iter().enumerate() {
                    let zero = (Self::zeros_before(words, from), Self::zeros_before(words, to));
                    if bound >> (self.levels.len() - 1 - level) & 1 == 1 {
                        count += zero.1 - zero.0;
                        (from, to) = (*zeros as usize + from - zero.0, *zeros as usize + to - zero.1);
                    } else {
                        (from, to) = zero;
                    }
                }
                count
            })
            .sum()
    }
}

/// For each of `frames`, the sum and the number of the distinct values in it. `previous` says where the value at a
/// place was last before it, `None` for the first of its kind or a place that doesn't count (whose value is `None`).
/// The frames are gone through by their ends: of each value, only the last place up to there has it, in a Fenwick
/// tree over the places.
pub fn distinct_sums(
    count: usize,
    frames: &[(usize, usize)],
    previous: impl Fn(usize) -> Option<usize>,
    value: impl Fn(usize) -> Option<i128>,
    mut check: impl FnMut(usize) -> Result<()>,
) -> Result<Vec<(i128, u64)>> {
    fn add(tree: &mut [(i128, i64)], at: usize, sum: i128, count: i64) {
        let mut node = at + 1;
        while node < tree.len() {
            tree[node].0 = tree[node].0.wrapping_add(sum);
            tree[node].1 += count;
            node += node & node.wrapping_neg();
        }
    }
    fn before(tree: &[(i128, i64)], at: usize) -> (i128, i64) {
        let mut node = at;
        let (mut sum, mut count) = (0i128, 0);
        while node > 0 {
            sum = sum.wrapping_add(tree[node].0);
            count += tree[node].1;
            node &= node - 1;
        }
        (sum, count)
    }
    let mut order: Vec<u32> = (0..frames.len() as u32).collect();
    if !frames.is_sorted_by_key(|frame| frame.1) {
        order.sort_unstable_by_key(|&frame| frames[frame as usize].1);
    }
    let mut tree = vec![(0i128, 0i64); count + 1];
    let mut results = vec![(0, 0); frames.len()];
    let mut seen = 0;
    for (step, &frame) in order.iter().enumerate() {
        check(step)?;
        let (begin, end) = frames[frame as usize];
        if begin >= end {
            continue;
        }
        while seen < end {
            if let Some(value) = value(seen) {
                add(&mut tree, seen, value, 1);
                if let Some(previous) = previous(seen) {
                    add(&mut tree, previous, value.wrapping_neg(), -1);
                }
            }
            seen += 1;
        }
        let (all, left) = (before(&tree, end), before(&tree, begin));
        results[frame as usize] = (all.0.wrapping_sub(left.0), (all.1 - left.1) as u64);
    }
    Ok(results)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Numbers that look random, the same in each run.
    fn random(seed: u64) -> impl FnMut(usize) -> usize {
        let mut state = seed;
        move |bound| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % bound
        }
    }

    /// The positions folded, in order: what order they come in shows.
    struct Trace;

    impl Fold for Trace {
        type State = (usize, usize, bool);
        fn empty(&self) -> Self::State {
            (0, 0, true)
        }
        fn add(&self, state: &mut Self::State, position: usize) {
            self.combine(state, &(position, position + 1, true));
        }
        fn combine(&self, state: &mut Self::State, other: &Self::State) {
            if state.0 == state.1 {
                *state = *other;
            } else if other.0 < other.1 {
                state.2 &= other.2 && state.1 == other.0;
                state.1 = other.1;
            }
        }
    }

    struct Sum;

    impl Fold for Sum {
        type State = usize;
        fn empty(&self) -> usize {
            0
        }
        fn add(&self, state: &mut usize, position: usize) {
            *state += position * position;
        }
        fn combine(&self, state: &mut usize, other: &usize) {
            *state += other;
        }
    }

    #[test]
    fn a_segment_tree_folds_each_row_once_in_order() {
        let mut next = random(1);
        for count in [1, 2, 15, 16, 17, 255, 256, 257, 4096, 5000] {
            let trace = SegmentTree::new(Trace, count, 1).unwrap();
            let sums = SegmentTree::new(Sum, count, 1).unwrap();
            for _ in 0..500 {
                let begin = next(count);
                let end = begin + next(count - begin + 1);
                let frame = if begin == end { (0, count) } else { (begin, end) };
                assert_eq!(trace.evaluate(None, frame), (frame.0, frame.1, true));
                let sum: usize = (frame.0..frame.1).map(|p| p * p).sum();
                assert_eq!(sums.evaluate(Some(3), frame), sum + 9);
            }
        }
    }

    /// What it folds together, in order and with how: the states themselves.
    struct Steps;

    impl Fold for Steps {
        type State = u64;
        fn empty(&self) -> u64 {
            0
        }
        fn add(&self, state: &mut u64, position: usize) {
            self.combine(state, &murmur(position as u64 + 1));
        }
        fn combine(&self, state: &mut u64, other: &u64) {
            *state = murmur(state.wrapping_mul(31).wrapping_add(*other));
        }
    }

    fn murmur(value: u64) -> u64 {
        pintaildb_common::hash::murmur64(value)
    }

    /// Of the rows from `from` on.
    struct Later(usize);

    impl Fold for Later {
        type State = u64;
        fn empty(&self) -> u64 {
            0
        }
        fn add(&self, state: &mut u64, position: usize) {
            Steps.add(state, self.0 + position);
        }
        fn combine(&self, state: &mut u64, other: &u64) {
            Steps.combine(state, other);
        }
    }

    #[test]
    fn the_first_rows_fold_as_in_a_tree() {
        let count = 70_000;
        let whole = SegmentTree::new(Steps, count, 1).unwrap();
        let mut first = FirstRows::new(&Steps);
        for rows in 1..=count {
            first.add();
            assert_eq!(first.rows(), rows);
            assert_eq!(first.state(), whole.evaluate(None, (0, rows)), "{rows} rows");
        }
    }

    #[test]
    fn a_tree_that_starts_later_folds_alike() {
        let mut next = random(4);
        let count = 9000;
        let whole = SegmentTree::new(Steps, count, 1).unwrap();
        for width in [1, 15, 16, 17, 255, 256, 257, 300, 4096, 5000] {
            let alignment = SegmentTree::<Steps>::alignment(width);
            assert!(alignment <= width);
            for _ in 0..20 {
                let from = next((count - width) / alignment + 1) * alignment;
                let later = SegmentTree::new(Later(from), count - from, 1).unwrap();
                for _ in 0..50 {
                    let begin = from + next(count - from);
                    let end = (begin + 1 + next(width)).min(count);
                    let frame = (begin - from, end - from);
                    assert_eq!(later.evaluate(None, frame), whole.evaluate(None, (begin, end)));
                }
            }
        }
    }

    #[test]
    fn a_rank_index_finds_and_counts_as_a_sort_does() {
        let mut next = random(2);
        for count in [1usize, 2, 63, 64, 65, 128, 1000] {
            let bound = count + next(50);
            let mut numbers: Vec<u32> = (0..bound as u32).collect();
            for at in (1..bound).rev() {
                numbers.swap(at, next(at + 1));
            }
            numbers.truncate(count);
            let index = RankIndex::new(numbers.clone(), bound, 1).unwrap();
            for _ in 0..200 {
                let mut cuts: Vec<usize> = (0..4).map(|_| next(count + 1)).collect();
                cuts.sort_unstable();
                let ranges = [(cuts[0], cuts[1]), (cuts[2], cuts[3])];
                let mut inside: Vec<u32> = ranges.iter().flat_map(|&(a, b)| &numbers[a..b]).copied().collect();
                inside.sort_unstable();
                for (nth, &number) in inside.iter().enumerate() {
                    assert_eq!(index.nth(&ranges, nth), number as usize);
                }
                let below = next(bound + 2);
                let expected = inside.iter().filter(|&&n| (n as usize) < below).count();
                assert_eq!(index.count_below(&ranges, below), expected);
            }
        }
    }

    #[test]
    fn distinct_sums_are_those_of_sets() {
        let mut next = random(3);
        let count = 300;
        let values: Vec<Option<i128>> = (0..count)
            .map(|_| (next(10) > 0).then(|| next(20) as i128 - 10))
            .collect();
        let mut last = std::collections::HashMap::new();
        let previous: Vec<Option<usize>> = (0..count)
            .map(|at| values[at].and_then(|value| last.insert(value, at)))
            .collect();
        let frames: Vec<(usize, usize)> = (0..1000).map(|_| (next(count + 1), next(count + 1))).collect();
        let results = distinct_sums(count, &frames, |at| previous[at], |at| values[at], |_| Ok(())).unwrap();
        for (&(begin, end), result) in frames.iter().zip(results) {
            let set: std::collections::HashSet<i128> = values
                .get(begin..end)
                .unwrap_or_default()
                .iter()
                .flatten()
                .copied()
                .collect();
            assert_eq!(result, (set.iter().sum(), set.len() as u64), "{begin}..{end}");
        }
    }

    #[test]
    fn usable_positions_count_and_list() {
        let usable = Usable::new(10, |p| p % 3 != 0);
        assert_eq!(usable.len(), 6);
        assert_eq!(usable.count(&[(0, 4), (6, 8)]), 3);
        assert_eq!(usable.nth(&[(0, 4), (6, 8)], 2), Some(7));
        assert_eq!(usable.nth(&[(0, 4), (6, 8)], 3), None);
        let sums = PrefixSums::new(usable.len(), 8, |place| usable.position(place) as i128).unwrap();
        assert_eq!(sums.sum(usable.places((2, 8))), 2 + 4 + 5 + 7);
    }

    #[test]
    fn threads_build_the_same_indexes() {
        // as DOUBLEs of which the order of adding shows
        struct Thirds;
        impl Fold for Thirds {
            type State = f64;
            fn empty(&self) -> f64 {
                0.0
            }
            fn add(&self, state: &mut f64, position: usize) {
                *state += position as f64 / 3.0;
            }
            fn combine(&self, state: &mut f64, other: &f64) {
                *state += other;
            }
        }
        let mut random = random(5);
        for count in [MORSEL * 3 + 5, MORSEL * 8, MORSEL * 8 + 64] {
            let (one, many) = (SegmentTree::new(Thirds, count, 1), SegmentTree::new(Thirds, count, 8));
            assert!(one.unwrap().levels == many.unwrap().levels);
            let mut numbers: Vec<u32> = (0..count as u32).collect();
            for at in (1..count).rev() {
                numbers.swap(at, random(at + 1));
            }
            let one = RankIndex::new(numbers.clone(), count, 1).unwrap();
            let many = RankIndex::new(numbers, count, 8).unwrap();
            assert!(one.levels == many.levels);
        }
    }
}
