// cpp-baseline/extension/core_functions/aggregate/holistic/mode.cpp (`Window`) and `AggregateExecutor::IntersectFrames`
// @ rust-port-baseline
//
//! Frames that go on from the one before by the rows that enter and leave, where EXCLUDE takes some out of their
//! middle: those are a hole that moves along.

use super::Work;
use super::distinct::Occurrences;
use pintaildb_common::Result;

/// No position, or no kind of value.
const NONE: u32 = u32::MAX;

/// The rows of a frame, and what is kept of them.
pub(super) trait Rows {
    fn add(&mut self, position: usize);
    /// Takes out a row that was added.
    fn remove(&mut self, position: usize);
    /// The rows of `hole` are about to be removed, those that are in the frame, and then others from around it; or
    /// with an empty one, may be added again.
    fn hole(&mut self, _hole: (usize, usize)) {}
}

/// Rows of one frame after another, without those that are excluded.
pub(super) struct Moving<R> {
    pub rows: R,
    frame: (usize, usize),
    hole: (usize, usize),
    /// the row of the hole that is there nevertheless
    kept: Option<usize>,
    work: Work,
}

impl<R: Rows> Moving<R> {
    pub fn new(rows: R) -> Self {
        Self {
            rows,
            frame: (0, 0),
            hole: (0, 0),
            kept: None,
            work: Work::default(),
        }
    }

    fn set(&mut self, position: usize, there: bool) {
        if position >= self.hole.0 && position < self.hole.1 {
            return;
        }
        match there {
            true => self.rows.add(position),
            false => self.rows.remove(position),
        }
    }

    fn cut(&self, part: (usize, usize)) -> std::ops::Range<usize> {
        part.0.max(self.frame.0)..part.1.min(self.frame.1)
    }

    fn set_hole(&mut self, hole: (usize, usize)) {
        if hole == self.hole {
            return;
        }
        let before = std::mem::take(&mut self.hole);
        self.rows.hole((0, 0));
        self.cut(before).for_each(|position| self.rows.add(position));
        self.rows.hole(hole);
        self.cut(hole).for_each(|position| self.rows.remove(position));
        self.hole = hole;
    }

    /// Goes on to `frame` without `hole`, but with its row `keep`.
    pub fn go_to(&mut self, frame: (usize, usize), hole: (usize, usize), keep: Option<usize>) -> Result<()> {
        // at least as many rows as enter and leave: a frame may be far from the one before
        let moved = frame.0.abs_diff(self.frame.0) + frame.1.abs_diff(self.frame.1);
        let holes = if hole == self.hole {
            0
        } else {
            (hole.1 - hole.0) + (self.hole.1 - self.hole.0)
        };
        self.work.add(moved + holes)?;
        if let Some(kept) = self.kept.take() {
            self.rows.remove(kept);
        }
        let empty = frame.0 >= frame.1;
        if empty || frame.0 >= self.frame.1 || frame.1 <= self.frame.0 {
            (self.frame.0..self.frame.1).for_each(|position| self.set(position, false));
            self.frame = (frame.0, frame.0);
            if empty {
                return Ok(());
            }
        }
        // with the hole that takes fewer rows in or out
        self.set_hole(hole);
        while self.frame.1 < frame.1 {
            self.set(self.frame.1, true);
            self.frame.1 += 1;
        }
        while self.frame.0 > frame.0 {
            self.frame.0 -= 1;
            self.set(self.frame.0, true);
        }
        while self.frame.1 > frame.1 {
            self.frame.1 -= 1;
            self.set(self.frame.1, false);
        }
        while self.frame.0 < frame.0 {
            self.set(self.frame.0, false);
            self.frame.0 += 1;
        }
        if let Some(keep) = keep.filter(|&keep| keep >= frame.0 && keep < frame.1) {
            self.rows.add(keep);
            self.kept = Some(keep);
        }
        Ok(())
    }
}

/// The values of a column by number: equal ones have the same, from 0 on.
pub(super) struct Kinds {
    /// by position; [`NONE`] where none counts
    of: Vec<u32>,
    count: usize,
}

impl Kinds {
    pub fn new(occurrences: &Occurrences, usable: &[bool]) -> Self {
        let mut of: Vec<u32> = Vec::with_capacity(usable.len());
        let mut count = 0;
        for (position, &usable) in usable.iter().enumerate() {
            let kind = match occurrences.before(position) {
                _ if !usable => NONE,
                Some(before) => of[before],
                None => {
                    count += 1;
                    count - 1
                }
            };
            of.push(kind);
        }
        Self {
            of,
            count: count as usize,
        }
    }
}

/// The sum and the number of the distinct values of the rows.
pub(super) struct DistinctSum<'a, V> {
    kinds: &'a Kinds,
    value: V,
    /// by kind, the rows with it
    counts: Vec<u32>,
    pub sum: i128,
    pub count: u64,
}

impl<'a, V: Fn(usize) -> i128> DistinctSum<'a, V> {
    pub fn new(kinds: &'a Kinds, value: V) -> Self {
        Self {
            kinds,
            value,
            counts: vec![0; kinds.count],
            sum: 0,
            count: 0,
        }
    }
}

impl<V: Fn(usize) -> i128> Rows for DistinctSum<'_, V> {
    #[inline]
    fn add(&mut self, position: usize) {
        let kind = self.kinds.of[position];
        if kind != NONE {
            let count = &mut self.counts[kind as usize];
            *count += 1;
            if *count == 1 {
                self.sum = self.sum.wrapping_add((self.value)(position));
                self.count += 1;
            }
        }
    }

    #[inline]
    fn remove(&mut self, position: usize) {
        let kind = self.kinds.of[position];
        if kind != NONE {
            let count = &mut self.counts[kind as usize];
            *count -= 1;
            if *count == 0 {
                self.sum = self.sum.wrapping_sub((self.value)(position));
                self.count -= 1;
            }
        }
    }
}

/// The most frequent value of the rows, of several the one that comes first.
pub(super) struct Mode<'a> {
    kinds: &'a Kinds,
    occurrences: &'a Occurrences,
    /// by kind, how many rows have it, and the first of them
    counts: Vec<(u32, u32)>,
    hole: (usize, usize),
    /// by kind with rows in the hole, the first row after that
    after_hole: Vec<u32>,
    /// a tree of which each node has the more frequent of the kinds of the two below it, from the root at 1 on; the
    /// leaves, the kinds in order, are left out
    winners: Vec<u32>,
}

impl<'a> Mode<'a> {
    pub fn new(kinds: &'a Kinds, occurrences: &'a Occurrences) -> Self {
        let leaves = kinds.count.next_power_of_two().max(2);
        let mut mode = Self {
            kinds,
            occurrences,
            counts: vec![(0, 0); kinds.count],
            hole: (0, 0),
            after_hole: vec![NONE; kinds.count],
            winners: vec![NONE; leaves],
        };
        (1..leaves)
            .rev()
            .for_each(|node| mode.winners[node] = mode.winner(node));
        mode
    }

    /// Where the most frequent value is first.
    pub fn first(&self) -> Option<usize> {
        let (count, first) = *self.counts.get(self.winners[1] as usize)?;
        (count > 0).then_some(first as usize)
    }

    fn winner(&self, node: usize) -> u32 {
        let of = |node: usize| match node.checked_sub(self.winners.len()) {
            None => self.winners[node],
            Some(kind) if kind < self.kinds.count => kind as u32,
            Some(_) => NONE,
        };
        let (left, right) = (of(2 * node), of(2 * node + 1));
        if right == NONE {
            return left;
        }
        let (a, b) = (self.counts[left as usize], self.counts[right as usize]);
        if b.0 > a.0 || (b.0 == a.0 && b.1 < a.1) {
            right
        } else {
            left
        }
    }

    /// The count or the first row of `kind` changed.
    fn update(&mut self, kind: u32) {
        let mut node = (self.winners.len() + kind as usize) / 2;
        while node > 0 {
            let winner = self.winner(node);
            let before = std::mem::replace(&mut self.winners[node], winner);
            if winner == before && winner != kind {
                return;
            }
            node /= 2;
        }
    }
}

impl Rows for Mode<'_> {
    fn add(&mut self, position: usize) {
        let kind = self.kinds.of[position];
        if kind != NONE {
            let (count, first) = &mut self.counts[kind as usize];
            *first = if *count == 0 {
                position as u32
            } else {
                (*first).min(position as u32)
            };
            *count += 1;
            self.update(kind);
        }
    }

    fn remove(&mut self, position: usize) {
        let kind = self.kinds.of[position];
        if kind != NONE {
            let (count, first) = &mut self.counts[kind as usize];
            *count -= 1;
            if *first == position as u32 {
                *first = self.occurrences.after(position);
                if *first as usize >= self.hole.0 && (*first as usize) < self.hole.1 {
                    *first = self.after_hole[kind as usize];
                }
            }
            self.update(kind);
        }
    }

    fn hole(&mut self, hole: (usize, usize)) {
        self.hole = hole;
        for position in hole.0..hole.1 {
            let kind = self.kinds.of[position];
            if kind != NONE {
                self.after_hole[kind as usize] = self.occurrences.after(position);
            }
        }
    }
}
