//! Windows without PARTITION BY whose rows are more than the memory limit has room for. A sort has put the rows in order
//! in files ([`SortedInput`]); here they come back a few parts at a time, on all threads, and the windows go on from one
//! part to the next: what each keeps in between is a number, a sum or a value ([`Evaluator`]).
//!
//! A result may need rows that come later: those of the same peers, or the one that `lead` reads. Rows wait for it
//! ([`Waiting`]), in a file once they are many, as where all rows are peers.
//!
//! Frames that move with the row have the rows near it, which stay in memory for them ([`Blocks`]).
//!
//! The results are those of the rows in memory, to the last digit. A window that has to have more than that of the rows
//! before ([`plan`]) keeps all rows in memory, as before.

use super::super::sort_spill::SortedInput;
use super::super::streaming_window::{lead_lag_default, lead_lag_offset, nth_index};
use super::super::temporary::{Buffered, SpillFile, SpillReader, current, estimated_bytes};
use super::super::{expression_executor::execute, workers};
use super::blocks::{self, Blocks};
use super::{gives_value, parallel_window, value_bytes};
use crate::function::aggregates::{AggregateKind, AggregateState, value_key_buffer};
use crate::function::exact_sum::ExactSum;
use crate::function::holistic_states::is_deviation;
use crate::planner::expression::{BoundExpr, BoundExprKind, BoundWindow, WindowFunction};
use parking_lot::Mutex;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{OrderModifiers, SortKeys};
use pintaildb_common::types::{LogicalType, PhysicalType};
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use pintaildb_parser::ast::{WindowBoundary, WindowExclude};
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;

/// What of the memory limit rows that wait for a result may take: a part of it.
const WAITING_SHARE: usize = 8;

/// How a window goes on from row to row.
#[derive(Debug, Clone)]
enum Kind {
    RowNumber,
    Rank,
    DenseRank,
    PercentRank,
    CumeDist,
    Ntile(u64),
    /// the row so many before, or after where that is negative
    Shift(i64),
    /// the state of the aggregate itself
    Aggregate,
    /// `sum` or, if so, `avg` of DOUBLEs
    DoubleSum(bool),
    Pick(Pick),
    /// of frames that move with the row
    Blocks,
}

/// A result that is the argument of one of the rows so far.
#[derive(Debug, Clone, Copy)]
enum Pick {
    /// the n-th, from 1; none for 0
    Nth(u64),
    Last,
    Min,
    Max,
}

/// A window that can go on from row to row.
#[derive(Debug, Clone)]
struct Plan {
    kind: Kind,
    /// a row's result is that of its last peer by the first so many values of the order: of the last of all rows if by none.
    /// Otherwise it is of the rows up to it
    peers: Option<usize>,
    /// a NULL of the argument is passed over
    skips_nulls: bool,
}

/// How `window` goes on from row to row, where the rows come in an order whose first values are those of its own; `same` if
/// it has no more.
fn plan(window: &BoundWindow, same: bool) -> Option<Plan> {
    use AggregateKind::*;
    if !window.partitions.is_empty()
        || !parallel_window(window)
        || window.expressions().into_iter().any(BoundExpr::is_volatile)
    {
        return None;
    }
    if blocks::moves(window) && (window.function == WindowFunction::Aggregate || gives_value(window.function)) {
        return blocks_plan(window, same);
    }
    if !window.arg_orders.is_empty()
        || window.exclude != WindowExclude::NoOther
        || window.distinct
        || window.start_expr.is_some()
        || window.end_expr.is_some()
    {
        return None;
    }
    let peers = window.orders.len();
    let starts = matches!(
        window.start,
        WindowBoundary::UnboundedPreceding | WindowBoundary::Invalid
    );
    let frame = match window.end {
        WindowBoundary::CurrentRowRows => Some(None),
        WindowBoundary::CurrentRowRange | WindowBoundary::CurrentRowGroups | WindowBoundary::Invalid => {
            Some(Some(peers))
        }
        WindowBoundary::UnboundedFollowing => Some(Some(0)),
        _ => None,
    };
    let of_peers = |kind| Plan {
        kind,
        peers: Some(peers),
        skips_nulls: false,
    };
    let of_rows = |kind| Plan {
        kind,
        peers: None,
        skips_nulls: false,
    };
    // of rows that this window has as peers, another one may decide which comes first
    let (plan, needs_same) = match window.function {
        WindowFunction::Rank => (of_peers(Kind::Rank), false),
        WindowFunction::DenseRank => (of_peers(Kind::DenseRank), false),
        WindowFunction::PercentRank => (of_peers(Kind::PercentRank), false),
        WindowFunction::CumeDist => (of_peers(Kind::CumeDist), false),
        WindowFunction::RowNumber => (of_rows(Kind::RowNumber), true),
        WindowFunction::Ntile => {
            let BoundExprKind::Constant(buckets) = &window.children.first()?.kind else {
                return None;
            };
            let buckets = buckets.as_i128().filter(|&buckets| buckets > 0)?;
            (of_rows(Kind::Ntile(u64::try_from(buckets).ok()?)), true)
        }
        WindowFunction::Lag | WindowFunction::Lead => {
            if window.ignore_nulls || window.filter.is_some() {
                return None;
            }
            lead_lag_default(window)?;
            // the rows between one and the one it reads are in memory
            let offset = lead_lag_offset(window)?;
            if offset.unsigned_abs() >= STANDARD_VECTOR_SIZE as u64 {
                return None;
            }
            (of_rows(Kind::Shift(offset)), true)
        }
        WindowFunction::FirstValue | WindowFunction::LastValue | WindowFunction::NthValue => {
            if !starts || window.filter.is_some() {
                return None;
            }
            let pick = match window.function {
                WindowFunction::FirstValue => Pick::Nth(1),
                WindowFunction::LastValue => Pick::Last,
                _ => Pick::Nth(nth_index(window)?),
            };
            let plan = Plan {
                kind: Kind::Pick(pick),
                peers: frame?,
                skips_nulls: window.ignore_nulls,
            };
            (plan, true)
        }
        WindowFunction::Aggregate => {
            let function = window.aggregate.as_ref()?;
            if !starts || function.user.is_some() || function.export.is_some() || window.children.len() > 1 {
                return None;
            }
            let argument = window.children.first().map(|argument| &argument.return_type);
            let gives_argument = argument == Some(&window.return_type);
            let doubles = argument.is_some_and(|ty| ty.physical_type() == PhysicalType::Double);
            let frame = frame?;
            let (kind, skips_nulls, ordered) = match function.kind {
                SumDouble | AvgDouble if doubles && window.return_type == LogicalType::DOUBLE => {
                    (Kind::DoubleSum(function.kind == AvgDouble), true, false)
                }
                CountStar | Count | SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal | SumDouble
                | AvgDouble => (Kind::Aggregate, true, false),
                // (its result depends on the order of its rows in the last digits)
                Holistic(kind) if is_deviation(kind) && doubles => (Kind::Aggregate, true, true),
                Min if gives_argument => (Kind::Pick(Pick::Min), true, true),
                Max if gives_argument => (Kind::Pick(Pick::Max), true, true),
                First if gives_argument => (Kind::Pick(Pick::Nth(1)), false, true),
                AnyValue if gives_argument => (Kind::Pick(Pick::Nth(1)), true, true),
                Last if gives_argument => (Kind::Pick(Pick::Last), false, true),
                _ => return None,
            };
            let plan = Plan {
                kind,
                peers: frame,
                skips_nulls,
            };
            (plan, ordered || frame.is_none())
        }
        WindowFunction::Fill => return None,
    };
    (same || !needs_same).then_some(plan)
}

/// [`plan`] of a window whose frames move with the row.
fn blocks_plan(window: &BoundWindow, same: bool) -> Option<Plan> {
    use AggregateKind::*;
    let mut any_order = false;
    if let Some(function) = &window.aggregate {
        if function.user.is_some() || function.export.is_some() {
            return None;
        }
        // (how those round depends on where the distinct values are among all rows)
        if window.distinct && matches!(function.kind, Holistic(kind) if is_deviation(kind)) {
            return None;
        }
        any_order = matches!(
            function.kind,
            CountStar
                | Count
                | SumInteger
                | SumNoOverflow
                | SumDecimal
                | SumDouble
                | AvgInteger
                | AvgDecimal
                | AvgDouble
        );
    }
    let plan = Plan {
        kind: Kind::Blocks,
        peers: None,
        skips_nulls: false,
    };
    (same || (any_order && blocks::by_peers(window))).then_some(plan)
}

/// The order that the rows of `windows` can be put in on disk, for [`SortedScan`]; `None` where a window needs all rows in
/// memory. They share the first values of their orders.
pub(super) fn order(windows: &[BoundWindow]) -> Option<Vec<(BoundExpr, OrderModifiers)>> {
    // the window that the rows leave in the order of
    let orders = longest_order(windows);
    windows
        .iter()
        .all(|window| plan(window, window.orders.len() == orders.len()).is_some())
        .then(|| orders.to_vec())
}

fn longest_order(windows: &[BoundWindow]) -> &[(BoundExpr, OrderModifiers)] {
    let orders = windows.iter().map(|window| window.orders.as_slice());
    orders.max_by_key(|orders| orders.len()).unwrap_or(&[])
}

/// The peers in a chunk by some values of the order.
struct Groups {
    /// whether its first row is no peer of the row before it
    first: bool,
    /// the rows after the first one that are no peers of the one before them: where peers end
    ends: Vec<u32>,
}

/// What a window reads of a chunk.
struct Argument {
    /// flat
    values: Option<Vector>,
    /// the order of the values, where the window compares them
    keys: Option<SortKeys>,
    /// the rows that count, unless all do
    counts: Option<Vec<bool>>,
}

/// A chunk of rows, ready for the windows.
struct Prepared {
    /// how many rows come before it
    start: u64,
    /// the columns of the input
    rows: DataChunk,
    /// for each of [`SortedScan::prefixes`]
    groups: Vec<Groups>,
    /// for each window
    arguments: Vec<Argument>,
}

/// The rows of a part, and for each of [`SortedScan::prefixes`] the keys of its first and its last row.
struct Part {
    chunks: Vec<Prepared>,
    ends: Vec<(Vec<u8>, Vec<u8>)>,
}

/// What a [`Kind::Pick`] has so far.
#[derive(Default)]
struct Picked {
    /// a vector of one value
    value: Option<Vector>,
    /// of the least or the greatest value
    key: Vec<u8>,
    /// how many rows counted
    count: u64,
}

/// Results that wait for the last peer of their rows.
#[derive(Default)]
struct Open {
    /// a chunk, by its number, whose rows from some row on wait; how many it has
    partial: Option<(u64, Vector, usize, usize)>,
    /// the chunks after it, all of whose rows do
    whole: Vec<(u64, usize)>,
}

/// The results for a chunk, by its number.
pub(super) type Done = Vec<(u64, Vector)>;

/// A window on its way through the rows.
struct Evaluator {
    window: BoundWindow,
    plan: Plan,
    /// which of [`SortedScan::prefixes`] has its peers
    prefix: usize,
    /// of all rows
    total: u64,
    /// how many rows it has seen
    seen: u64,
    /// the groups of peers so far, and the first row of the last
    groups: u64,
    group_start: u64,
    state: AggregateState,
    double: ExactSum,
    /// how many values are in `double`
    values: u64,
    picked: Picked,
    open: Open,
    /// for `lag` and `lead`: the arguments that are still read, with the row of the first and how many there are; the
    /// chunks that wait for theirs; and what rows without one get
    arguments: VecDeque<(u64, Vector, usize)>,
    shifted: VecDeque<(u64, u64, usize)>,
    default: Option<Vector>,
    blocks: Option<Blocks>,
}

impl Evaluator {
    fn new(window: &BoundWindow, plan: Plan, prefix: usize, input: &Arc<SortedInput>, width: usize) -> Self {
        let state = match &window.aggregate {
            Some(function) => function.kind.initial_state(),
            None => AggregateState::Count(0),
        };
        let default = matches!(plan.kind, Kind::Shift(_))
            .then(|| Vector::constant(&lead_lag_default(window).expect("checked when planned")));
        let blocks = matches!(plan.kind, Kind::Blocks).then(|| Blocks::new(window, input.clone(), width));
        Self {
            window: window.clone(),
            plan,
            prefix,
            total: input.len(),
            seen: 0,
            groups: 0,
            group_start: 0,
            state,
            double: ExactSum::default(),
            values: 0,
            picked: Picked::default(),
            open: Open::default(),
            arguments: VecDeque::new(),
            shifted: VecDeque::new(),
            default,
            blocks,
        }
    }

    fn column(&self, count: usize) -> Vector {
        Vector::new(self.window.return_type.clone(), count.max(1))
    }

    /// The next rows, whose chunk has the number `number`. Adds the results that are known by now to `done`.
    fn next(&mut self, number: u64, chunk: &Prepared, argument: &Argument, done: &mut Done) -> Result<()> {
        let count = chunk.rows.len();
        let start = chunk.start;
        match self.plan.kind {
            Kind::RowNumber => {
                let mut column = self.column(count);
                for (at, number) in column.data_mut::<i64>()[..count].iter_mut().enumerate() {
                    *number = (start + at as u64) as i64 + 1;
                }
                done.push((number, column));
            }
            Kind::Ntile(buckets) => {
                let mut column = self.column(count);
                // as `super::ntile`: the first buckets have a row more
                let buckets = buckets.min(self.total);
                let (size, large) = (self.total / buckets, self.total % buckets);
                let small_start = large * (size + 1);
                for (at, bucket) in column.data_mut::<i64>()[..count].iter_mut().enumerate() {
                    let row = start + at as u64;
                    let before = if row < small_start {
                        row / (size + 1)
                    } else {
                        large + (row - small_start) / size
                    };
                    *bucket = before as i64 + 1;
                }
                done.push((number, column));
            }
            Kind::Rank | Kind::DenseRank | Kind::PercentRank => {
                let column = self.ranks(start, count, &chunk.groups[self.prefix]);
                done.push((number, column));
            }
            Kind::Shift(offset) => {
                let values = argument.values.clone().expect("lag and lead have an argument");
                self.arguments.push_back((start, values, count));
                self.shifted.push_back((number, start, count));
                self.seen = start + count as u64;
                self.shift(offset, false, done);
                return Ok(());
            }
            Kind::Blocks => self.blocks.as_mut().expect("made with it").push(&chunk.rows),
            Kind::CumeDist | Kind::Aggregate | Kind::DoubleSum(_) | Kind::Pick(_) => {
                if self.plan.peers.is_none() {
                    let ends: Vec<u32> = (1..=count as u32).collect();
                    let column = self.advance(argument, start, count, &ends)?;
                    done.push((number, column));
                } else {
                    self.next_peers(number, chunk, argument, done)?;
                }
            }
        }
        self.seen = start + count as u64;
        Ok(())
    }

    fn ranks(&mut self, start: u64, count: usize, groups: &Groups) -> Vector {
        let mut column = self.column(count);
        let last = (self.total.max(2) - 1) as f64;
        let mut from = 0;
        for at in 0..=groups.ends.len() {
            if at > 0 || groups.first {
                self.groups += 1;
                self.group_start = start + from as u64;
            }
            let to = groups.ends.get(at).map_or(count, |&end| end as usize);
            match self.plan.kind {
                Kind::Rank => column.data_mut::<i64>()[from..to].fill(self.group_start as i64 + 1),
                Kind::DenseRank => column.data_mut::<i64>()[from..to].fill(self.groups as i64),
                _ => column.data_mut::<f64>()[from..to].fill(self.group_start as f64 / last),
            }
            from = to;
        }
        column
    }

    /// The results for a chunk where they are those of the last peer.
    fn next_peers(&mut self, number: u64, chunk: &Prepared, argument: &Argument, done: &mut Done) -> Result<()> {
        let count = chunk.rows.len();
        let Groups { first, ends } = &chunk.groups[self.prefix];
        if *first && (self.open.partial.is_some() || !self.open.whole.is_empty()) {
            let value = self.advance(&Argument::none(), chunk.start, 0, &[0])?;
            self.close(&value, done);
        }
        let values = self.advance(argument, chunk.start, count, ends)?;
        let Some(&last) = ends.last() else {
            self.open.whole.push((number, count));
            return Ok(());
        };
        if !first {
            self.close(&values, done);
        }
        let last = last as usize;
        let mut column = self.column(count);
        if last == ends.len() {
            // each is its only peer
            column.copy_range_from(&values, 0, last, 0, StringCopy::Reference);
        } else {
            let mut sel = Vec::with_capacity(last);
            for (group, &end) in ends.iter().enumerate() {
                sel.resize(end as usize, group as u32);
            }
            column.copy_from(&values, &SelectionVector::from_vec(sel), last, 0, StringCopy::Reference);
        }
        self.open.partial = Some((number, column, last, count));
        Ok(())
    }

    /// The first of `values` is the result of the rows that wait for their last peer.
    fn close(&mut self, values: &Vector, done: &mut Done) {
        if let Some((number, mut column, from, count)) = self.open.partial.take() {
            let waiting = count - from;
            let sel = SelectionVector::from_vec(vec![0; waiting]);
            column.copy_from(values, &sel, waiting, from, StringCopy::Reference);
            done.push((number, column));
        }
        if self.open.whole.is_empty() {
            return;
        }
        // of peers that fill whole chunks
        let value = Vector::constant(&values.get_value(0));
        done.extend(self.open.whole.drain(..).map(|(number, _)| (number, value.clone())));
    }

    /// Goes on by the `count` rows of a chunk that starts at row `start`. Gives the results after the rows before each of
    /// `ends`.
    fn advance(&mut self, argument: &Argument, start: u64, count: usize, ends: &[u32]) -> Result<Vector> {
        match self.plan.kind {
            Kind::CumeDist => {
                let mut column = self.column(ends.len());
                for (result, &end) in column.data_mut::<f64>().iter_mut().zip(ends) {
                    *result = (start + u64::from(end)) as f64 / self.total as f64;
                }
                Ok(column)
            }
            Kind::DoubleSum(average) => Ok(self.sum_doubles(argument, count, ends, average)),
            Kind::Pick(pick) => Ok(self.pick(pick, argument, count, ends)),
            _ => self.aggregate(argument, count, ends),
        }
    }

    fn sum_doubles(&mut self, argument: &Argument, count: usize, ends: &[u32], average: bool) -> Vector {
        let mut column = self.column(ends.len());
        let data = argument.values.as_ref().map_or(&[][..], |values| values.data::<f64>());
        let mut nulls = Vec::new();
        let results = column.data_mut::<f64>();
        for (at, rows) in ranges(ends, count).enumerate() {
            for row in rows {
                if argument.counts(row) {
                    self.double.add(data[row]);
                    self.values += 1;
                }
            }
            if at < ends.len() {
                match self.values {
                    0 => nulls.push(at),
                    values if average => results[at] = self.double.value() / values as f64,
                    _ => results[at] = self.double.value(),
                }
            }
        }
        nulls.into_iter().for_each(|at| column.set_null(at, true));
        column
    }

    fn aggregate(&mut self, argument: &Argument, count: usize, ends: &[u32]) -> Result<Vector> {
        let function = self
            .window
            .aggregate
            .clone()
            .expect("an aggregate window has a function");
        let input = argument.values.as_ref();
        let unified = input.map(|input| input.to_unified(count));
        let mut states = Vec::with_capacity(ends.len());
        let mut pairs = Vec::new();
        for (at, rows) in ranges(ends, count).enumerate() {
            match (&mut self.state, &unified) {
                (AggregateState::Count(counted), _) => {
                    *counted += match &argument.counts {
                        None => rows.len(),
                        Some(counts) => counts[rows].iter().filter(|&&counts| counts).count(),
                    } as i64;
                }
                (state, Some(unified)) => {
                    for row in rows.clone() {
                        if !argument.counts(row) || function.update_row(unified, row, state) {
                            continue;
                        }
                        // the others at once, or the error of one that doesn't fit
                        pairs.clear();
                        pairs.extend((row..rows.end).filter(|&row| argument.counts(row)).map(|row| (row, 0)));
                        function.update_keyed(input, count, &pairs, std::slice::from_mut(state), None)?;
                        break;
                    }
                }
                (_, None) => debug_assert!(rows.is_empty(), "only a count has no argument"),
            }
            if at < ends.len() {
                states.push(self.state.clone());
            }
        }
        let mut column = self.column(ends.len());
        let input_type = self.window.children.first().map(|child| &child.return_type);
        function.finalize_into(&states, &self.window.return_type, input_type, &mut column)?;
        Ok(column)
    }

    fn pick(&mut self, pick: Pick, argument: &Argument, count: usize, ends: &[u32]) -> Vector {
        // where the results are: the rows of the chunk, then the value from before, then NULL
        let before = count as u32;
        let null = before + 1;
        let mut source = if self.picked.value.is_some() { before } else { null };
        let mut sources = Vec::with_capacity(ends.len());
        for (at, rows) in ranges(ends, count).enumerate() {
            for row in rows {
                if !argument.counts(row) {
                    continue;
                }
                self.picked.count += 1;
                let takes = match pick {
                    Pick::Nth(n) => self.picked.count == n,
                    Pick::Last => true,
                    Pick::Min | Pick::Max => {
                        let key = &argument.keys.as_ref().expect("made for what compares")[row];
                        let best = self.picked.key.as_slice();
                        let better = match pick {
                            Pick::Min => key < best,
                            _ => key > best,
                        };
                        if source == null || better {
                            self.picked.key.clear();
                            self.picked.key.extend_from_slice(key);
                            true
                        } else {
                            false
                        }
                    }
                };
                if takes {
                    source = row as u32;
                }
            }
            if at < ends.len() {
                sources.push(source);
            }
        }
        let mut values = self.column(count + 2);
        if let Some(argument) = &argument.values {
            values.copy_range_from(argument, 0, count, 0, StringCopy::Reference);
        }
        match &self.picked.value {
            Some(value) => values.copy_range_from(value, 0, 1, count, StringCopy::Reference),
            None => values.set_null(count, true),
        }
        values.set_null(count + 1, true);
        if source < before {
            // a copy, as the chunk's strings go with it
            let mut value = self.column(1);
            value.copy_range_from(&values, source as usize, 1, 0, StringCopy::Deep);
            self.picked.value = Some(value);
        }
        let mut column = self.column(ends.len());
        let count = sources.len();
        let sel = SelectionVector::from_vec(sources);
        column.copy_from(&values, &sel, count, 0, StringCopy::Reference);
        column
    }

    /// The results of `lag` and `lead` for the chunks whose rows there are by now, or for all at the end of the input.
    fn shift(&mut self, offset: i64, end: bool, done: &mut Done) {
        let default = self.default.clone().expect("lag and lead have a default");
        while let Some(&(number, start, count)) = self.shifted.front() {
            // the rows it reads, of which some may be before the first or after the last
            let from = start as i64 - offset;
            let to = from + count as i64;
            if to > self.seen as i64 && !end {
                return;
            }
            self.shifted.pop_front();
            while self
                .arguments
                .front()
                .is_some_and(|(first, _, len)| *first as i64 + *len as i64 <= from)
            {
                self.arguments.pop_front();
            }
            let mut column = self.column(count);
            let mut at = from;
            let fill = |column: &mut Vector, rows: Range<i64>| {
                let len = (rows.end - rows.start).max(0) as usize;
                let sel = SelectionVector::from_vec(vec![0; len]);
                column.copy_from(&default, &sel, len, (rows.start - from) as usize, StringCopy::Reference);
            };
            for (first, values, len) in &self.arguments {
                let first = *first as i64;
                if first >= to {
                    break;
                }
                if at < first {
                    fill(&mut column, at..first);
                    at = first;
                }
                let until = to.min(first + *len as i64);
                let (row, rows) = ((at - first) as usize, (until - at) as usize);
                column.copy_range_from(values, row, rows, (at - from) as usize, StringCopy::Reference);
                at = until;
            }
            if at < to {
                fill(&mut column, at..to);
            }
            done.push((number, column));
        }
    }

    /// Adds what is known by now of windows whose frames move, [`Blocks::go_on`].
    fn go_on(&mut self, end: bool, parts: &[u64], done: &mut Done) -> Result<()> {
        match &mut self.blocks {
            Some(blocks) => blocks.go_on(end, parts, done),
            None => Ok(()),
        }
    }

    /// All rows were there.
    fn finish(&mut self, done: &mut Done) -> Result<()> {
        if let Kind::Shift(offset) = self.plan.kind {
            self.shift(offset, true, done);
        } else if self.open.partial.is_some() || !self.open.whole.is_empty() {
            let value = self.advance(&Argument::none(), self.seen, 0, &[0])?;
            self.close(&value, done);
        }
        Ok(())
    }
}

/// The rows before each of `ends` and after the one before it, then the rest of the `count` rows.
fn ranges(ends: &[u32], count: usize) -> impl Iterator<Item = Range<usize>> {
    let mut from = 0;
    let ends = ends.iter().map(|&end| end as usize);
    ends.chain(std::iter::once(count)).map(move |end| {
        let range = from..end;
        from = end;
        range
    })
}

impl Argument {
    /// Of no rows.
    fn none() -> Self {
        Self {
            values: None,
            keys: None,
            counts: None,
        }
    }

    fn new(window: &BoundWindow, plan: &Plan, chunk: &DataChunk) -> Result<Self> {
        let count = chunk.len();
        if matches!(plan.kind, Kind::Blocks) {
            return Ok(Self::none());
        }
        let reads = window.aggregate.is_some() || gives_value(window.function) || matches!(plan.kind, Kind::Shift(_));
        let mut values = None;
        if let Some(argument) = window.children.first().filter(|_| reads) {
            let mut column = execute(argument, chunk)?;
            column.flatten(count);
            values = Some(column);
        }
        let mut counts = None;
        if let Some(filter) = &window.filter {
            let mut passes = execute(filter, chunk)?;
            passes.flatten(count);
            let data = passes.data::<bool>();
            counts = Some(
                (0..count)
                    .map(|row| passes.is_valid(row) && data[row])
                    .collect::<Vec<bool>>(),
            );
        }
        if let Some(values) = &values
            && plan.skips_nulls
            && !values.validity().all_valid()
        {
            let counts = counts.get_or_insert_with(|| vec![true; count]);
            for (row, counts) in counts.iter_mut().enumerate() {
                *counts &= values.is_valid(row);
            }
        }
        let keys = match (&plan.kind, &values) {
            (Kind::Pick(Pick::Min | Pick::Max), Some(values)) => Some(value_key_buffer(values, count)?),
            _ => None,
        };
        Ok(Self { values, keys, counts })
    }

    #[inline]
    fn counts(&self, row: usize) -> bool {
        self.counts.as_ref().is_none_or(|counts| counts[row])
    }
}

/// A chunk that waits for results.
struct WaitingChunk {
    /// its rows, unless they are in a file
    rows: Option<DataChunk>,
    /// by window
    results: Vec<Option<Vector>>,
    /// the windows whose results are in the file, after the rows
    stored: Vec<usize>,
}

/// The chunks that wait for results, in order. They go to a file where they are more than there is room for.
struct Waiting {
    /// the number of the first
    first: u64,
    chunks: VecDeque<WaitingChunk>,
    /// how many of the first ones are in files
    stored: usize,
    readers: VecDeque<SpillReader>,
    writing: Option<SpillFile>,
    windows: usize,
    /// what the results of a row take
    result_bytes: usize,
    /// what those in memory take
    bytes: usize,
    memory: Buffered,
}

impl Waiting {
    fn new(windows: usize, result_bytes: usize) -> Self {
        Self {
            windows,
            result_bytes,
            first: 0,
            chunks: VecDeque::new(),
            stored: 0,
            readers: VecDeque::new(),
            writing: None,
            bytes: 0,
            memory: Buffered::new(MemoryTag::Window),
        }
    }

    /// The number of the next chunk.
    fn next_number(&self) -> u64 {
        self.first + self.chunks.len() as u64
    }

    /// What a chunk takes with its results.
    fn bytes_of(&self, rows: &DataChunk) -> usize {
        estimated_bytes(rows) + rows.len() * self.result_bytes
    }

    fn push(&mut self, rows: DataChunk) {
        self.bytes += self.bytes_of(&rows);
        self.chunks.push_back(WaitingChunk {
            rows: Some(rows),
            results: vec![None; self.windows],
            stored: Vec::new(),
        });
    }

    fn set(&mut self, number: u64, window: usize, result: Vector) {
        self.chunks[(number - self.first) as usize].results[window] = Some(result);
    }

    /// The first chunk with its results, if it has all.
    fn pop(&mut self) -> Result<Option<DataChunk>> {
        let ready = |chunk: &WaitingChunk| {
            let missing = chunk.results.iter().enumerate();
            missing
                .filter(|(_, result)| result.is_none())
                .all(|(window, _)| chunk.stored.contains(&window))
        };
        if !self.chunks.front().is_some_and(ready) {
            return Ok(None);
        }
        let mut chunk = self.chunks.pop_front().expect("just looked");
        self.first += 1;
        let rows = match chunk.rows.take() {
            Some(rows) => {
                self.bytes -= self.bytes_of(&rows);
                rows
            }
            None => {
                self.stored -= 1;
                let stored = self.read()?;
                let count = stored.len();
                let width = stored.column_count() - chunk.stored.len();
                for (at, &window) in chunk.stored.iter().enumerate() {
                    chunk.results[window] = Some(stored.column(width + at).clone());
                }
                DataChunk::from_columns(stored.columns()[..width].to_vec(), count)
            }
        };
        let count = rows.len();
        let mut columns = rows.columns().to_vec();
        columns.extend(chunk.results.into_iter().map(|result| result.expect("all there")));
        Ok(Some(DataChunk::from_columns(columns, count)))
    }

    fn read(&mut self) -> Result<DataChunk> {
        loop {
            if let Some(reader) = self.readers.front_mut() {
                if let Some(chunk) = reader.next_chunk()? {
                    return Ok(chunk);
                }
                self.readers.pop_front();
                continue;
            }
            let file = self.writing.take().expect("the chunk was written");
            self.readers.push_back(file.into_reader()?);
        }
    }

    /// Counts what waits, and writes it where that is more than there is room for: up to the first chunk that a window
    /// has no result for that is not `late`, as that one is known soon.
    fn settle(&mut self, late: &[bool]) -> Result<()> {
        let memory = current();
        let room = if memory.forces_spill() {
            0
        } else {
            memory.limit() / WAITING_SHARE
        };
        if self.bytes > room && memory.can_spill() {
            for chunk in self.chunks.iter_mut().skip(self.stored) {
                let soon = (chunk.results.iter().zip(late)).any(|(result, late)| result.is_none() && !late);
                if soon {
                    break;
                }
                let rows = chunk.rows.take().expect("it is not in a file");
                let count = rows.len();
                self.bytes -= estimated_bytes(&rows) + count * self.result_bytes;
                let mut columns = rows.columns().to_vec();
                for (window, result) in chunk.results.iter_mut().enumerate() {
                    if let Some(result) = result.take() {
                        columns.push(result);
                        chunk.stored.push(window);
                    }
                }
                if self.writing.is_none() {
                    self.writing = Some(memory.spill_file(MemoryTag::Window)?);
                }
                let file = self.writing.as_mut().expect("just made");
                file.write(&DataChunk::from_columns(columns, count))?;
                self.stored += 1;
            }
        }
        self.memory.set(self.bytes);
        Ok(())
    }
}

/// Reads the rows of a window operator with their results on one thread, which has the others do what they can.
pub(super) struct SortedScan {
    input: Arc<SortedInput>,
    /// how many columns the rows have without those of the order
    width: usize,
    /// by how many values of the order rows are peers for some window
    prefixes: Vec<usize>,
    /// for each of `prefixes`, the key of the last row so far
    last: Vec<Option<Vec<u8>>>,
    windows: Vec<(BoundWindow, Plan)>,
    evaluators: Vec<Mutex<Evaluator>>,
    /// the windows whose results may take long to be known
    late: Vec<bool>,
    next_part: usize,
    /// the first row of each part so far
    parts: Vec<u64>,
    rows: u64,
    waiting: Waiting,
    done: bool,
}

impl SortedScan {
    /// Of `windows`, which [`order`] gave the order of the `input` for, whose rows have `width` columns.
    pub fn new(input: Arc<SortedInput>, windows: &[BoundWindow], width: usize) -> Self {
        let longest = longest_order(windows).len();
        let plans: Vec<Plan> = windows
            .iter()
            .map(|window| plan(window, window.orders.len() == longest).expect("checked by `order`"))
            .collect();
        let mut prefixes: Vec<usize> = plans.iter().filter_map(|plan| plan.peers).collect();
        prefixes.sort_unstable();
        prefixes.dedup();
        let late = (plans.iter())
            .map(|plan| plan.peers.is_some() || matches!(plan.kind, Kind::Blocks))
            .collect();
        let windows: Vec<(BoundWindow, Plan)> = windows.iter().cloned().zip(plans).collect();
        let evaluators = windows.iter().map(|(window, plan)| {
            let prefix = plan
                .peers
                .and_then(|peers| prefixes.iter().position(|&prefix| prefix == peers));
            Mutex::new(Evaluator::new(window, plan.clone(), prefix.unwrap_or(0), &input, width))
        });
        Self {
            evaluators: evaluators.collect(),
            last: vec![None; prefixes.len()],
            late,
            prefixes,
            input,
            width,
            next_part: 0,
            parts: Vec::new(),
            rows: 0,
            waiting: Waiting::new(
                windows.len(),
                windows.iter().map(|(window, _)| value_bytes(&window.return_type)).sum(),
            ),
            windows,
            done: false,
        }
    }

    pub fn next_chunk(&mut self) -> Result<Option<DataChunk>> {
        loop {
            crate::execution::interrupt::check()?;
            if let Some(chunk) = self.waiting.pop()? {
                return Ok(Some(chunk));
            }
            if self.done {
                return Ok(None);
            }
            self.advance()?;
        }
    }

    /// Reads the next parts, as many as there is room for at once, and goes on with the windows.
    fn advance(&mut self) -> Result<()> {
        let threads = current().threads().max(1);
        let first = self.next_part;
        let count = (self.input.parts() - first).min(self.input.at_once());
        self.next_part += count;
        let parts = workers::parts(self.input.at_once(), count, |part| self.prepare(first + part))?;
        let mut chunks = Vec::new();
        for Part { chunks: mut rows, ends } in parts {
            self.parts.push(self.rows);
            // whether its first row is a peer of the last one before the part
            for (at, (first, last)) in ends.into_iter().enumerate() {
                rows[0].groups[at].first = self.last[at].as_ref() != Some(&first);
                self.last[at] = Some(last);
            }
            for mut chunk in rows {
                chunk.start = self.rows;
                self.rows += chunk.rows.len() as u64;
                chunks.push(chunk);
            }
        }
        self.done = self.next_part == self.input.parts();
        let first = self.waiting.next_number();
        for chunk in &chunks {
            self.waiting.push(chunk.rows.clone());
        }
        let done = workers::parts(threads, self.evaluators.len(), |window| {
            let mut evaluator = self.evaluators[window].lock();
            let mut done = Vec::new();
            for (number, chunk) in (first..).zip(&chunks) {
                evaluator.next(number, chunk, &chunk.arguments[window], &mut done)?;
            }
            evaluator.go_on(self.done, &self.parts, &mut done)?;
            if self.done {
                evaluator.finish(&mut done)?;
            }
            Ok(done)
        })?;
        for (window, done) in done.into_iter().enumerate() {
            for (number, result) in done {
                self.waiting.set(number, window, result);
            }
        }
        self.waiting.settle(&self.late)
    }

    /// Part `part` of the rows, ready for the windows but for what depends on the rows before it.
    fn prepare(&self, part: usize) -> Result<Part> {
        crate::execution::interrupt::check()?;
        let order = self.input.order();
        let mut chunks: Vec<Prepared> = Vec::new();
        let mut ends: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
        for rows in self.input.part(part)? {
            let count = rows.len();
            if count == 0 {
                continue;
            }
            let mut groups = Vec::with_capacity(self.prefixes.len());
            for (at, &prefix) in self.prefixes.iter().enumerate() {
                let columns: Vec<_> = (order[..prefix].iter())
                    .map(|&(column, modifiers)| (rows.column(column), modifiers))
                    .collect();
                let mut keys = SortKeys::default();
                keys.append(&columns, count)?;
                let first = ends.get(at).is_none_or(|(_, last)| last.as_slice() != &keys[0]);
                groups.push(Groups {
                    first,
                    ends: (1..count)
                        .filter(|&row| keys[row] != keys[row - 1])
                        .map(|row| row as u32)
                        .collect(),
                });
                let last = keys[count - 1].to_vec();
                match ends.get_mut(at) {
                    Some(ends) => ends.1 = last,
                    None => ends.push((keys[0].to_vec(), last)),
                }
            }
            let rows = DataChunk::from_columns(rows.columns()[..self.width].to_vec(), count);
            let arguments = (self.windows.iter()).map(|(window, plan)| Argument::new(window, plan, &rows));
            chunks.push(Prepared {
                start: 0,
                arguments: arguments.collect::<Result<_>>()?,
                rows,
                groups,
            });
        }
        Ok(Part { chunks, ends })
    }
}
