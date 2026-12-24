//! Windows whose frames move with the row, over rows that come in order from files: they are worked out for a block of
//! rows after another, each with the rows around it that its frames have, as [`Evaluation`] does for all rows in
//! memory.
//!
//! The rows of a block get their results once the ends of their frames are known. How many rows before the next block
//! are kept goes by the frames so far; where one has more, they are read again ([`Blocks::earlier`]).

use super::super::parquet::referenced_columns;
use super::super::sort_spill::SortedInput;
use super::super::temporary::{Buffered, current, estimated_bytes};
use super::external::Done;
use super::{
    Boundary, Evaluation, Inputs, PARALLEL_ROWS, Part, Peers, Sorted, joined, order_keys, parts_of, work_bytes,
};
use crate::planner::expression::BoundWindow;
use pintaildb_common::Result;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{OrderModifiers, SortKeys};
use pintaildb_common::vector::{DataChunk, StringCopy, Vector};
use pintaildb_parser::ast::{WindowBoundary, WindowExclude};
use std::collections::VecDeque;
use std::sync::Arc;

/// Whether the frames of `window` start and end near their row, rather than with the partition.
pub(super) fn moves(window: &BoundWindow) -> bool {
    use WindowBoundary::*;
    let near = |boundary| {
        matches!(
            boundary,
            CurrentRowRows
                | CurrentRowRange
                | CurrentRowGroups
                | ExprPrecedingRows
                | ExprFollowingRows
                | ExprPrecedingRange
                | ExprFollowingRange
                | ExprPrecedingGroups
                | ExprFollowingGroups
        )
    };
    near(window.start) && (near(window.end) || window.end == Invalid)
}

/// Whether the frames of `window` go by its peers, so that it doesn't matter which of them comes first.
pub(super) fn by_peers(window: &BoundWindow) -> bool {
    use WindowBoundary::*;
    let by_rows = |boundary| matches!(boundary, CurrentRowRows | ExprPrecedingRows | ExprFollowingRows);
    !by_rows(window.start) && !by_rows(window.end)
}

/// The rows that a window is worked out for, and those before them that its frames may have.
pub(super) struct Blocks {
    window: BoundWindow,
    input: Arc<SortedInput>,
    /// which columns it reads
    reads: Vec<bool>,
    /// how many rows come before the first one here
    before: u64,
    /// the chunks, with nothing in the columns that aren't read, and what they take
    chunks: VecDeque<(DataChunk, usize)>,
    /// how many rows they have
    count: usize,
    /// how many of the first ones have their results, and the number of the next
    known: usize,
    next: u64,
    /// with how many rows it goes on: twice those it kept, so that all of them are gone through a few times at most
    enough: usize,
    memory: Buffered,
}

impl Blocks {
    pub fn new(window: &BoundWindow, input: Arc<SortedInput>, width: usize) -> Self {
        let mut columns = Vec::new();
        for expression in window.expressions() {
            referenced_columns(expression, &mut columns);
        }
        Self {
            window: window.clone(),
            input,
            reads: (0..width).map(|column| columns.contains(&column)).collect(),
            before: 0,
            chunks: VecDeque::new(),
            count: 0,
            known: 0,
            next: 0,
            enough: 0,
            memory: Buffered::new(MemoryTag::Window),
        }
    }

    /// The columns of `rows` that are read, and what they take.
    fn narrowed(&self, rows: &DataChunk) -> (DataChunk, usize) {
        let count = rows.len();
        let mut read = Vec::new();
        let columns = (rows.columns().iter().zip(&self.reads)).map(|(column, &reads)| {
            if reads {
                read.push(column.clone());
                column.clone()
            } else {
                Vector::constant_null(column.logical_type().clone())
            }
        });
        let chunk = DataChunk::from_columns(columns.collect(), count);
        let work = work_bytes(std::slice::from_ref(&self.window));
        let bytes = estimated_bytes(&DataChunk::from_columns(read, count)) + count * work;
        (chunk, bytes)
    }

    fn count_memory(&self) {
        self.memory.set(self.chunks.iter().map(|(_, bytes)| bytes).sum());
    }

    /// The next rows.
    pub fn push(&mut self, rows: &DataChunk) {
        self.count += rows.len();
        self.chunks.push_back(self.narrowed(rows));
    }

    /// Adds the results of the chunks whose frames are known by now to `done`; at the `end` of the input, those of all.
    /// `parts` has the first row of each part of the input so far.
    pub fn go_on(&mut self, end: bool, parts: &[u64], done: &mut Done) -> Result<()> {
        if self.known == self.chunks.len() || (!end && self.count < self.enough) {
            return Ok(());
        }
        self.count_memory();
        while !self.evaluate(end, done)? {
            self.earlier(parts)?;
            self.count_memory();
        }
        self.enough = self.count * 2;
        if end {
            self.chunks.clear();
            (self.known, self.count) = (0, 0);
        }
        self.count_memory();
        Ok(())
    }

    /// The rows here as those of a window with one partition.
    fn sorted(&self, chunks: &[DataChunk], threads: usize) -> Result<Sorted> {
        use WindowBoundary::*;
        let count = self.count;
        let ranges = [ExprPrecedingRange, ExprFollowingRange];
        let searches_keys = ranges.contains(&self.window.start) || ranges.contains(&self.window.end);
        let needs_peers = !matches!(
            (self.window.start, self.window.end, self.window.exclude),
            (
                CurrentRowRows | ExprPrecedingRows | ExprFollowingRows,
                CurrentRowRows | ExprPrecedingRows | ExprFollowingRows,
                WindowExclude::NoOther | WindowExclude::CurrentRow
            )
        );
        let (keys, parts) = if searches_keys || needs_peers {
            let orders: Vec<(_, OrderModifiers)> = self.window.orders.iter().map(|(e, m)| (e, *m)).collect();
            let keys = order_keys(&orders, chunks, count, threads)?.keys;
            let parts = parts_of(count, threads, |_| true, |a, b| keys[a].cmp(&keys[b]))?;
            (keys, parts)
        } else {
            let part = Part {
                range: 0..count,
                partitions: vec![(0, count)],
                peers: Peers::Each,
            };
            (SortKeys::empty(count), vec![part])
        };
        Ok(Sorted {
            rows: (0..count).collect(),
            in_order: true,
            backwards: false,
            order_keys: keys,
            parts,
        })
    }

    /// As [`Self::go_on`]; false where a frame may have rows before those that are here.
    fn evaluate(&mut self, end: bool, done: &mut Done) -> Result<bool> {
        let count = self.count;
        let threads = match count >= PARALLEL_ROWS {
            true => current().threads().max(1),
            false => 1,
        };
        let chunks: Vec<DataChunk> = self.chunks.iter().map(|(chunk, _)| chunk.clone()).collect();
        let sorted = self.sorted(&chunks, threads)?;
        let inputs = Inputs::new(&self.window, &chunks, count, threads)?;
        let [part] = sorted.parts.as_slice() else {
            unreachable!("the rows are of one partition");
        };
        let mut evaluation = Evaluation::new(&self.window, &sorted, part, &inputs, threads)?;
        evaluation.before = self.before;
        evaluation.allowed = current().threads().max(1);
        let from: usize = chunks[..self.known].iter().map(DataChunk::len).sum();
        let mut frames = evaluation.all_frames(from)?;
        if self.before > 0 && frames[from..].iter().any(|frame| frame.0 == 0) {
            return Ok(false);
        }

        // the chunks whose frames won't get more rows
        let (mut known, mut to) = (self.known, from);
        for chunk in &chunks[self.known..] {
            let rows = to..to + chunk.len();
            if !end && !rows.clone().all(|row| evaluation.is_known(row, frames[row])) {
                break;
            }
            known += 1;
            to = rows.end;
        }
        // Those that come start no earlier than the first of the others, or than the last of all where there are none,
        // or as many rows before them as any here: most often. One row more tells a frame that starts with the first
        // from one that has rows before it.
        let last = to.min(count - 1);
        let starts = frames[last..].iter().map(|frame| frame.0);
        let reach = (from..)
            .zip(&frames[from..])
            .map(|(row, frame)| row.saturating_sub(frame.0));
        let keep = (starts.min().unwrap_or(0))
            .min(to.saturating_sub(reach.max().unwrap_or(0)))
            .min(evaluation.peers.at(last).0)
            .saturating_sub(1);

        if known > self.known {
            frames[to..].fill((0, 0));
            let pieces = evaluation.run_over(&frames, true, false)?;
            let results = joined(&self.window.return_type, pieces, count, threads)?;
            let mut row = from;
            for chunk in &chunks[self.known..known] {
                let mut column = Vector::new(self.window.return_type.clone(), chunk.len().max(1));
                column.copy_range_from(&results, row, chunk.len(), 0, StringCopy::Reference);
                done.push((self.next, column));
                self.next += 1;
                row += chunk.len();
            }
            self.known = known;
        }
        let mut dropped = 0;
        while self.known > 0
            && let Some((chunk, _)) = self.chunks.front()
            && dropped + chunk.len() <= keep
        {
            dropped += chunk.len();
            self.chunks.pop_front();
            self.known -= 1;
        }
        self.before += dropped as u64;
        self.count -= dropped;
        Ok(true)
    }

    /// Reads rows before those that are here again, about as many as they are.
    fn earlier(&mut self, parts: &[u64]) -> Result<()> {
        let enough = self.count * 2;
        while self.before > 0 && self.count < enough {
            let part = parts.partition_point(|&first| first < self.before) - 1;
            let mut row = parts[part];
            let mut chunks = Vec::new();
            for rows in self.input.part(part)? {
                // the last one may have rows that are here
                let count = (self.before.saturating_sub(row) as usize).min(rows.len());
                row += rows.len() as u64;
                if count > 0 {
                    let columns = rows.columns()[..self.reads.len()].to_vec();
                    chunks.push(self.narrowed(&DataChunk::from_columns(columns, count)));
                }
            }
            self.known += chunks.len();
            self.count += (self.before - parts[part]) as usize;
            self.before = parts[part];
            chunks.into_iter().rev().for_each(|chunk| self.chunks.push_front(chunk));
        }
        Ok(())
    }
}

impl Evaluation<'_> {
    /// Whether the `frame` of `position` stays as it is with more rows after those of the part.
    fn is_known(&self, position: usize, frame: (usize, usize)) -> bool {
        let count = self.rows.len();
        let peers_known = || self.peers.at(position).1 < count;
        let excludes_peers = matches!(self.window.exclude, WindowExclude::Group | WindowExclude::Ties);
        let ends = match (self.window.end, &self.end) {
            (WindowBoundary::CurrentRowRows | WindowBoundary::ExprPrecedingRows, _) => true,
            (WindowBoundary::ExprFollowingRows, Boundary::Offset(_) | Boundary::Offsets(_)) => {
                let offset = self.end.offset(position).unwrap_or(0).max(0) as usize;
                (position + 1).saturating_add(offset) <= count
            }
            _ => frame.1 < count,
        };
        ends && (!excludes_peers || peers_known())
    }
}
