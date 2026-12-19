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

use pintaildb_common::Result;

/// `WindowSegmentTree::TREE_FANOUT`
const FANOUT: usize = 16;

/// The positions that count: those FILTER lets in, and where NULLs are left out, those with a value.
pub struct Usable {
    /// before each position, and at last of all, how many count
    before: Vec<u32>,
    /// the positions that count, ascending; `None` where all do
    positions: Option<Vec<u32>>,
}

impl Usable {
    pub fn new(count: usize, usable: impl Fn(usize) -> bool) -> Self {
        let mut before = Vec::with_capacity(count + 1);
        let mut positions = Vec::with_capacity(count);
        for position in 0..count {
            before.push(positions.len() as u32);
            if usable(position) {
                positions.push(position as u32);
            }
        }
        before.push(positions.len() as u32);
        let positions = (positions.len() < count).then_some(positions);
        Self { before, positions }
    }

    /// How many there are.
    pub fn len(&self) -> usize {
        self.before[self.before.len() - 1] as usize
    }

    /// The places in the list of them that the positions `begin..end` have.
    #[inline]
    pub fn places(&self, (begin, end): (usize, usize)) -> (usize, usize) {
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
    pub fn new(values: impl ExactSizeIterator<Item = i128>) -> Self {
        let mut sums = Vec::with_capacity(values.len() + 1);
        let mut sum = 0i128;
        sums.push(sum);
        for value in values {
            sum += value;
            sums.push(sum);
        }
        Self(sums)
    }

    #[inline]
    pub fn sum(&self, (from, to): (usize, usize)) -> i128 {
        self.0[to] - self.0[from]
    }
}

/// What a [`SegmentTree`] folds rows into.
pub trait Fold {
    type State: Copy;
    fn empty(&self) -> Self::State;
    /// Adds the row at `position`, if it counts.
    fn add(&self, state: &mut Self::State, position: usize);
    fn combine(&self, state: &mut Self::State, other: &Self::State);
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
    /// `check` is called now and then, and stops the build with its error.
    pub fn new(fold: F, count: usize, mut check: impl FnMut() -> Result<()>) -> Result<Self> {
        let mut levels: Vec<Vec<F::State>> = Vec::new();
        let mut size = count;
        while size > 1 {
            let mut level = Vec::with_capacity(size.div_ceil(FANOUT));
            for begin in (0..size).step_by(FANOUT) {
                if begin.is_multiple_of(FANOUT * 256) {
                    check()?;
                }
                let mut state = fold.empty();
                let range = begin..(begin + FANOUT).min(size);
                match levels.last() {
                    None => range.for_each(|position| fold.add(&mut state, position)),
                    Some(below) => below[range].iter().for_each(|node| fold.combine(&mut state, node)),
                }
                level.push(state);
            }
            size = level.len();
            levels.push(level);
        }
        Ok(Self { fold, levels })
    }

    fn rows(&self, state: &mut F::State, begin: usize, end: usize) {
        for position in begin..end {
            self.fold.add(state, position);
        }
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

    pub fn fold(&self) -> &F {
        &self.fold
    }
}

/// 64 bits of a level of a [`RankIndex`], and how many zeros come before them.
#[derive(Clone, Copy, Default)]
struct Word {
    bits: u64,
    zeros: u32,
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
    /// `bound` is more than each of `numbers`.
    pub fn new(mut numbers: Vec<u32>, bound: usize, mut check: impl FnMut() -> Result<()>) -> Result<Self> {
        let bits = usize::BITS - bound.saturating_sub(1).leading_zeros();
        let mut levels = Vec::with_capacity(bits as usize);
        let mut ones = Vec::with_capacity(numbers.len());
        for bit in (0..bits).rev() {
            check()?;
            let mut words = vec![Word::default(); numbers.len() / 64 + 1];
            let mut zeros = 0u32;
            ones.clear();
            // the zeros go to the front as they come
            for at in 0..numbers.len() {
                if at.is_multiple_of(64) {
                    words[at / 64].zeros = zeros;
                }
                let number = numbers[at];
                if number >> bit & 1 == 1 {
                    words[at / 64].bits |= 1 << (at % 64);
                    ones.push(number);
                } else {
                    numbers[zeros as usize] = number;
                    zeros += 1;
                }
            }
            if numbers.len().is_multiple_of(64) {
                words[numbers.len() / 64].zeros = zeros;
            }
            numbers.truncate(zeros as usize);
            numbers.extend_from_slice(&ones);
            levels.push((words, zeros));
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
    previous: &[Option<u32>],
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
                if let Some(previous) = previous[seen] {
                    add(&mut tree, previous as usize, value.wrapping_neg(), -1);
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
            let trace = SegmentTree::new(Trace, count, || Ok(())).unwrap();
            let sums = SegmentTree::new(Sum, count, || Ok(())).unwrap();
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
            let index = RankIndex::new(numbers.clone(), bound, || Ok(())).unwrap();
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
        let previous: Vec<Option<u32>> = (0..count)
            .map(|at| values[at].and_then(|value| last.insert(value, at as u32)))
            .collect();
        let frames: Vec<(usize, usize)> = (0..1000).map(|_| (next(count + 1), next(count + 1))).collect();
        let results = distinct_sums(count, &frames, &previous, |at| values[at], |_| Ok(())).unwrap();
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
        let sums = PrefixSums::new((0..usable.len()).map(|place| usable.position(place) as i128));
        assert_eq!(sums.sum(usable.places((2, 8))), 2 + 4 + 5 + 7);
    }
}
