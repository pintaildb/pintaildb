// cpp-baseline/src/function/window/window_distinct_aggregator.cpp and
// cpp-baseline/src/include/duckdb/execution/merge_sort_tree.hpp (`AggregateLowerBound`) @ rust-port-baseline
//
//! What finds the distinct values of frames: where each value is the time before and the next time ([`Occurrences`]),
//! their sum in frames that slide ([`Sliding`]), and a fold of them in any frame ([`DistinctTree`]).

use super::frame_index::{Fold, morsels};
use crate::execution::{interrupt, workers};
use pintaildb_common::Result;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// No position.
const NONE: u32 = u32::MAX;

/// Rows of a share of the values, which a thread goes through at once.
const SHARE: usize = 1 << 14;

const FANOUT: usize = 32;

/// Where the value at each position is the time before and the next time.
pub(super) struct Occurrences {
    /// one more than the position of the value before, 0 for the first of its kind; [`NONE`] where none counts
    previous: Vec<u32>,
    /// the position of the value after, [`NONE`] for the last of its kind; 0 where none counts
    next: Vec<u32>,
}

impl Occurrences {
    /// Of the positions `0..count`. `hash` is that of the value at a position, `None` if it doesn't count, and `same`
    /// says whether two with the same hash are the same. Threads share the values by their hashes.
    pub fn new(
        count: usize,
        threads: usize,
        hash: impl Fn(usize) -> Option<u64> + Sync,
        same: impl Fn(usize, usize) -> bool + Sync,
    ) -> Result<Self> {
        let shares = (count / SHARE).next_power_of_two().clamp(1, 256);
        let share_of = |hash: u64| (hash >> 56) as usize & (shares - 1);
        let ranges = morsels(count, threads, 1);
        let found = workers::parts(threads, ranges.len(), |range| {
            let range = ranges[range].clone();
            let expected = range.len() / shares;
            let mut found: Vec<Vec<(u64, u32)>> = (0..shares)
                .map(|_| Vec::with_capacity(expected + expected / 8))
                .collect();
            for position in range {
                if position.is_multiple_of(1 << 16) {
                    interrupt::check()?;
                }
                if let Some(hash) = hash(position) {
                    found[share_of(hash)].push((hash, position as u32));
                }
            }
            Ok(found)
        })?;
        let filled = |value: u32| (0..count).map(|_| AtomicU32::new(value)).collect::<Vec<_>>();
        let (previous, next) = (filled(NONE), filled(0));
        workers::parts(threads, shares, |share| {
            interrupt::check()?;
            let rows: usize = found.iter().map(|found| found[share].len()).sum();
            let mask = (rows * 2).next_power_of_two() - 1;
            // of each value found, its hash and where it was last
            let mut last = vec![(0u64, NONE); mask + 1];
            for (row, &(hash, position)) in found.iter().flat_map(|found| &found[share]).enumerate() {
                if row.is_multiple_of(1 << 16) {
                    interrupt::check()?;
                }
                let mut slot = hash as usize & mask;
                let before = loop {
                    let (other, at) = last[slot];
                    if at == NONE {
                        break 0;
                    }
                    if other == hash && same(at as usize, position as usize) {
                        next[at as usize].store(position, Relaxed);
                        break at + 1;
                    }
                    slot = (slot + 1) & mask;
                };
                last[slot] = (hash, position);
                previous[position as usize].store(before, Relaxed);
                next[position as usize].store(NONE, Relaxed);
            }
            Ok(())
        })?;
        let plain = |values: Vec<AtomicU32>| values.into_iter().map(AtomicU32::into_inner).collect();
        Ok(Self {
            previous: plain(previous),
            next: plain(next),
        })
    }

    /// Whether the value at `position` counts and is the first of its kind from `begin` on.
    #[inline]
    pub fn is_first_from(&self, begin: usize, position: usize) -> bool {
        self.previous[position] as usize <= begin
    }

    /// Where the value at `position` is after that, `u32::MAX` if nowhere.
    #[inline]
    pub fn after(&self, position: usize) -> u32 {
        self.next[position]
    }

    /// Where the value at `position` was before, if anywhere.
    pub fn before(&self, position: usize) -> Option<usize> {
        match self.previous[position] {
            0 | NONE => None,
            previous => Some(previous as usize - 1),
        }
    }
}

/// The sum and the number of the distinct values of one frame after another, neither of whose ends goes back.
pub(super) struct Sliding<'a, V> {
    occurrences: &'a Occurrences,
    value: V,
    frame: (usize, usize),
    sum: i128,
    count: u64,
}

impl<'a, V: Fn(usize) -> i128> Sliding<'a, V> {
    pub fn new(occurrences: &'a Occurrences, value: V) -> Self {
        Self {
            occurrences,
            value,
            frame: (0, 0),
            sum: 0,
            count: 0,
        }
    }

    /// The result of `frame`, from that of the one before and the rows that only one of them has.
    #[inline]
    pub fn at(&mut self, frame: (usize, usize)) -> (i128, u64) {
        if frame.0 >= frame.1 {
            return (0, 0);
        }
        if frame.0 >= self.frame.1 {
            self.frame = (frame.0, frame.0);
            (self.sum, self.count) = (0, 0);
        }
        while self.frame.1 < frame.1 {
            let position = self.frame.1;
            if self.occurrences.is_first_from(self.frame.0, position) {
                self.sum = self.sum.wrapping_add((self.value)(position));
                self.count += 1;
            }
            self.frame.1 += 1;
        }
        while self.frame.0 < frame.0 {
            let position = self.frame.0;
            // the last of its kind in the frame
            if self.occurrences.next[position] as usize >= self.frame.1 {
                self.sum = self.sum.wrapping_sub((self.value)(position));
                self.count -= 1;
            }
            self.frame.0 += 1;
        }
        (self.sum, self.count)
    }
}

/// `WindowDistinctSortTree`: of each row, of each 32 rows, of each 32 of those and so on (the runs of a level), the
/// rows by where their value was before, and at each the fold of those up to there whose value is the first in the run.
/// A frame is put together from runs; in each, the rows whose value wasn't in the frame before are the first ones.
/// Those of C++, and the order in which a frame puts them together too, so that rounding is the same.
pub(super) struct DistinctTree<F: Fold> {
    fold: F,
    levels: Vec<Level<F::State>>,
}

struct Level<S> {
    /// one more than where the value was before, by which the rows of a run are in order
    previous: Vec<u32>,
    folds: Vec<S>,
}

impl<F: Fold> DistinctTree<F> {
    /// Of the rows `0..count` that are positions from `begin` on, on up to `threads` threads.
    pub fn new(fold: F, begin: usize, count: usize, occurrences: &Occurrences, threads: usize) -> Result<Self> {
        // where the value was before, then the row
        let mut rows: Vec<u64> = (occurrences.previous[begin..begin + count].iter().enumerate())
            .map(|(row, &previous)| {
                let previous = match previous {
                    NONE => NONE,
                    _ => previous.saturating_sub(begin as u32),
                };
                u64::from(previous) << 32 | row as u64
            })
            .collect();
        let mut levels = Vec::new();
        let mut width = 1;
        // no frame takes the run of all rows, but those of the level below
        while width < count || levels.is_empty() {
            let mut level = Level {
                previous: vec![0u32; count],
                folds: vec![fold.empty(); count],
            };
            let share = morsels(count, threads, 1)[0].len().div_ceil(width).max(1) * width;
            let parts = (rows.chunks_mut(share))
                .zip(level.previous.chunks_mut(share))
                .zip(level.folds.chunks_mut(share))
                .enumerate();
            let tasks: Vec<_> = parts
                .map(|(part, ((rows, previous), folds))| {
                    let fold = &fold;
                    move || {
                        let runs = rows.chunks_mut(width).zip(previous.chunks_mut(width));
                        for (run, ((rows, previous), folds)) in runs.zip(folds.chunks_mut(width)).enumerate() {
                            if run.is_multiple_of(1 << 12) {
                                interrupt::check()?;
                            }
                            Self::run(fold, part * share + run * width, rows, previous, folds);
                        }
                        Ok(())
                    }
                })
                .collect();
            if tasks.len() == 1 {
                tasks.into_iter().try_for_each(|mut task| task())?;
            } else {
                workers::each(tasks)?;
            }
            levels.push(level);
            width *= FANOUT;
        }
        Ok(Self { fold, levels })
    }

    /// `WindowDistinctSortTree::BuildRun`, of the run that starts at `begin`. The `rows` come in order by 32 parts.
    fn run(fold: &F, begin: usize, rows: &mut [u64], previous: &mut [u32], folds: &mut [F::State]) {
        if rows.len() > 1 {
            rows.sort();
        }
        let mut before: Option<F::State> = None;
        for ((row, previous), to) in rows.iter().zip(previous).zip(folds) {
            *previous = (row >> 32) as u32;
            let mut state = fold.empty();
            if *previous as usize <= begin {
                fold.add(&mut state, *row as u32 as usize);
            }
            if let Some(before) = &before {
                fold.combine(&mut state, before);
            }
            *to = state;
            before = Some(state);
        }
    }

    /// `AggregateLowerBound`: the fold of the distinct values in the rows `from..to`.
    pub fn fold(&self, (from, to): (usize, usize)) -> F::State {
        let mut state = self.fold.empty();
        if from >= to {
            return state;
        }
        let mut add = |level: usize, begin: usize, width: usize| {
            let Level { previous, folds } = &self.levels[level];
            let new = previous[begin..begin + width].partition_point(|&previous| previous as usize <= from);
            if new > 0 {
                self.fold.combine(&mut state, &folds[begin + new - 1]);
            }
        };
        // the lowest level of which one run has both ends, and where two runs of the one below meet between them
        let (mut first, mut last) = (from, to - 1);
        let (mut level, mut width, mut middle) = (0, 1, from);
        while first != last {
            middle = last * width;
            (first, last) = (first / FANOUT, last / FANOUT);
            level += 1;
            width *= FANOUT;
        }
        let (mut left, mut right) = (middle, middle);
        while level > 1 {
            level -= 1;
            width /= FANOUT;
            while left - from >= width {
                left -= width;
                add(level, left, width);
            }
            while to - right >= width {
                add(level, right, width);
                right += width;
            }
        }
        (from..left).chain(right..to).for_each(|row| add(0, row, 1));
        state
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Adds up the rows as integers, which is exact.
    struct Sum<'a>(&'a [Option<i64>]);

    impl Fold for Sum<'_> {
        type State = (i64, u64);
        fn empty(&self) -> (i64, u64) {
            (0, 0)
        }
        fn add(&self, state: &mut (i64, u64), row: usize) {
            let value = self.0[row].expect("a row that doesn't count is not added");
            *state = (state.0 + value, state.1 + 1);
        }
        fn combine(&self, state: &mut (i64, u64), other: &(i64, u64)) {
            *state = (state.0 + other.0, state.1 + other.1);
        }
    }

    #[test]
    fn frames_have_the_values_of_sets() {
        let mut state = 7u64;
        let mut next = |bound: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            (state >> 33) as usize % bound
        };
        for (count, kinds) in [(1, 1), (2, 1), (31, 5), (33, 100), (1025, 40), (3000, 2000)] {
            let values: Vec<Option<i64>> = (0..count)
                .map(|_| (next(10) > 0).then(|| next(kinds) as i64 - 20))
                .collect();
            // few hashes, so that different values share them
            let hash = |at: usize| values[at].map(|value| (value as u64 % 8) << 56 | (value as u64 % 3));
            let set_of = |(from, to): (usize, usize)| {
                let set: HashSet<i64> = values
                    .get(from..to)
                    .unwrap_or_default()
                    .iter()
                    .flatten()
                    .copied()
                    .collect();
                (set.iter().sum::<i64>(), set.len() as u64)
            };
            for threads in [1, 8] {
                let occurrences = Occurrences::new(count, threads, hash, |a, b| values[a] == values[b]).unwrap();
                let tree = DistinctTree::new(Sum(&values), 0, count, &occurrences, threads).unwrap();
                let mut frames: Vec<_> = (0..400).map(|_| (next(count + 1), next(count + 1))).collect();
                for &frame in &frames {
                    assert_eq!(tree.fold(frame), set_of(frame), "{count} rows, {frame:?}");
                }
                // ends that only go on
                frames.sort_unstable();
                let mut end = 0;
                for frame in &mut frames {
                    end = end.max(frame.1);
                    frame.1 = end;
                }
                let mut sliding = Sliding::new(&occurrences, |at| i128::from(values[at].unwrap()));
                for frame in frames {
                    let (sum, distinct) = sliding.at(frame);
                    assert_eq!((sum as i64, distinct), set_of(frame), "{count} rows, {frame:?}");
                }
            }
        }
    }
}
