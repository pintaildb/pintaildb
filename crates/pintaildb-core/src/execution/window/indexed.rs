// What cpp-baseline/src/function/window/window_{segment_tree,distinct_aggregator,value_function,rank_function}.cpp and
// extension/core_functions/aggregate/holistic/{quantile,mad}.cpp (their `Window` callbacks) compute @ rust-port-baseline
//
//! The windows whose frames are answered by an index over the rows ([`super::frame_index`]), rather than by going
//! through the rows of each frame.

use super::columns::with_fixed;
use super::distinct::{DistinctTree, Occurrences, Sliding};
use super::frame_index::{
    FANOUT, FirstRows, Fold, PrefixSums, RankIndex, SegmentTree, Usable, distinct_sums, morsels, written,
};
use super::moving::{DistinctSum, Kinds, Mode, Moving};
use super::{Evaluation, Pieces, Results, SubFrames, Work, check_at, ntile, rows_of, sort_by_ranges};
use crate::execution::{interrupt, workers};
use crate::function::aggregates::{
    AggregateFunction, AggregateKind, AggregateState, ordered_as_stored, value_key_buffer,
};
use crate::function::exact_sum::ExactSum;
use crate::function::holistic::{self, Quantile, mad_of};
use crate::function::holistic_states::{Dev, is_deviation};
use crate::function::hyperloglog::{HyperLogLog, M};
use crate::planner::expression::WindowFunction;
use pintaildb_common::Result;
use pintaildb_common::comparison::DuckOrd;
use pintaildb_common::hash::{hash_bytes, hash_vector, murmur64};
use pintaildb_common::types::decimal::MAX_WIDTH;
use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::vector::{SelectionVector, StringCopy, Vector};
use pintaildb_parser::ast::{WindowBoundary, WindowExclude};
use std::cmp::Ordering;
use std::ops::Range;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};

/// No position.
const NONE: u32 = u32::MAX;

type Frames<'a> = &'a [(usize, usize)];

/// Runs `$body` with `$data` as the values of `$input`, for the integers of at most 64 bits; `$other` for other types.
macro_rules! with_integers {
    ($input:expr, $data:ident => $body:expr, $other:expr) => {
        match $input.physical_type() {
            PhysicalType::Int8 => with_integers!(@ $input, $data, i8, $body),
            PhysicalType::Int16 => with_integers!(@ $input, $data, i16, $body),
            PhysicalType::Int32 => with_integers!(@ $input, $data, i32, $body),
            PhysicalType::Int64 => with_integers!(@ $input, $data, i64, $body),
            PhysicalType::UInt8 => with_integers!(@ $input, $data, u8, $body),
            PhysicalType::UInt16 => with_integers!(@ $input, $data, u16, $body),
            PhysicalType::UInt32 => with_integers!(@ $input, $data, u32, $body),
            PhysicalType::UInt64 => with_integers!(@ $input, $data, u64, $body),
            _ => $other,
        }
    };
    (@ $input:expr, $data:ident, $t:ty, $body:expr) => {{
        let $data = $input.data::<$t>();
        $body
    }};
}

/// Runs `$body` with `$compare` as the order of two positions by the values of `$input` there, as their sort keys
/// order them: by the values themselves where they order the same, and else by `$keys`.
macro_rules! with_order {
    ($input:expr, $keys:expr, $compare:ident => $body:expr) => {
        match ($input.logical_type().id(), $input.physical_type()) {
            (LogicalTypeId::Float, _) => with_order!(@ $input, $compare, f32, $body),
            (LogicalTypeId::Double, _) => with_order!(@ $input, $compare, f64, $body),
            (LogicalTypeId::Boolean, _) => with_order!(@ $input, $compare, bool, $body),
            (_, PhysicalType::Int128) if ordered_as_stored($input.logical_type()) => {
                with_order!(@ $input, $compare, i128, $body)
            }
            (_, PhysicalType::UInt128) if ordered_as_stored($input.logical_type()) => {
                with_order!(@ $input, $compare, u128, $body)
            }
            _ if ordered_as_stored($input.logical_type()) => with_integers!(
                $input,
                data => {
                    let $compare = |a: usize, b: usize| data[a].duck_cmp(&data[b]);
                    $body
                },
                unreachable!("{} is stored as a number", $input.logical_type())
            ),
            _ => {
                let keys = $keys;
                let $compare = |a: usize, b: usize| keys[a].cmp(&keys[b]);
                $body
            }
        }
    };
    (@ $input:expr, $compare:ident, $t:ty, $body:expr) => {{
        let data = $input.data::<$t>();
        let $compare = |a: usize, b: usize| data[a].duck_cmp(&data[b]);
        $body
    }};
}

/// `sum` and `avg` of DOUBLEs.
struct Doubles<'a> {
    data: &'a [f64],
    usable: &'a [bool],
}

/// The sum of some DOUBLEs, which values can be taken out of again.
#[derive(Clone, Copy, Default)]
struct DoubleState {
    sum: ExactSum,
    /// how many values there are, at most one for each position
    count: u32,
    /// how many of them have the [`ExactSum::top`] of the sum
    at_top: u32,
}

impl DoubleState {
    /// Counts `count` values more whose highest top is `top`, which `at_top` of them have; before they are added.
    #[inline]
    fn count(&mut self, count: u32, top: u8, at_top: u32) {
        self.count += count;
        match top.cmp(&self.sum.top()) {
            Ordering::Greater => self.at_top = at_top,
            Ordering::Equal => self.at_top += at_top,
            Ordering::Less => {}
        }
    }

    #[inline]
    fn add(&mut self, value: f64) {
        let top = ExactSum::top_of(value);
        self.count(1, top, u32::from(top != 0));
        self.sum.add(value);
    }

    /// Takes out a value that was added; false where that doesn't give the sum of the others.
    #[inline]
    fn remove(&mut self, value: f64) -> bool {
        self.count -= 1;
        let top = ExactSum::top_of(value);
        if top != 0 && top == self.sum.top() {
            self.at_top -= 1;
            if self.at_top == 0 {
                return false;
            }
        }
        self.sum.add(-value);
        value.is_finite()
    }
}

impl Doubles<'_> {
    /// The state of the frame `to`, from that of the frame `from`, where only a few rows come and go.
    #[inline]
    fn moved(&self, mut state: DoubleState, from: (usize, usize), to: (usize, usize)) -> Option<DoubleState> {
        const FEW: usize = 16;
        if to.0 < from.0 || to.1 < from.1 || to.0 >= from.1 || (to.0 - from.0) + (to.1 - from.1) > FEW {
            return None;
        }
        (from.1..to.1).for_each(|position| self.add(&mut state, position));
        (from.0..to.0)
            .all(|position| !self.usable[position] || state.remove(self.data[position]))
            .then_some(state)
    }
}

impl Fold for Doubles<'_> {
    type State = DoubleState;

    fn empty(&self) -> DoubleState {
        DoubleState::default()
    }

    #[inline]
    fn add(&self, state: &mut DoubleState, position: usize) {
        if self.usable[position] {
            state.add(self.data[position]);
        }
    }

    #[inline]
    fn combine(&self, state: &mut DoubleState, other: &DoubleState) {
        state.count(other.count, other.sum.top(), other.at_top);
        state.sum.combine(&other.sum);
    }

    fn add_range(&self, state: &mut DoubleState, positions: Range<usize>) {
        const VALUES: usize = 16;
        for from in positions.clone().step_by(VALUES) {
            let part = from..(from + VALUES).min(positions.end);
            let (mut values, mut count) = ([0f64; VALUES], 0);
            for (&value, &usable) in self.data[part.clone()].iter().zip(&self.usable[part]) {
                values[count] = value;
                count += usize::from(usable);
            }
            let values = &values[..count];
            let tops = values.iter().map(|&value| ExactSum::top_of(value));
            let top = tops.clone().max().unwrap_or(0);
            let at_top = tops.filter(|&of| of != 0 && of == top).count();
            state.count(count as u32, top, at_top as u32);
            state.sum.add_all(values);
        }
    }
}

/// `sum` and `avg` of integers of 128 bits.
struct Wide<'a> {
    data: &'a [i128],
    usable: &'a [bool],
}

#[derive(Clone, Copy, Default)]
struct WideSum {
    sum: i128,
    count: u64,
    /// `sum` is not the sum
    overflow: bool,
}

impl Fold for Wide<'_> {
    type State = WideSum;

    fn empty(&self) -> WideSum {
        WideSum::default()
    }

    #[inline]
    fn add(&self, state: &mut WideSum, position: usize) {
        if self.usable[position] {
            let other = WideSum {
                sum: self.data[position],
                count: 1,
                overflow: false,
            };
            self.combine(state, &other);
        }
    }

    #[inline]
    fn combine(&self, state: &mut WideSum, other: &WideSum) {
        let (sum, overflow) = state.sum.overflowing_add(other.sum);
        *state = WideSum {
            sum,
            count: state.count + other.count,
            overflow: state.overflow | other.overflow | overflow,
        };
    }
}

/// The variances and standard deviations.
struct Deviations<'a> {
    data: &'a [f64],
    usable: &'a [bool],
}

impl Fold for Deviations<'_> {
    const ROUNDS: bool = true;
    type State = Dev;

    fn empty(&self) -> Dev {
        Dev::default()
    }

    #[inline]
    fn add(&self, state: &mut Dev, position: usize) {
        if self.usable[position] {
            state.update(self.data[position]);
        }
    }

    #[inline]
    fn combine(&self, state: &mut Dev, other: &Dev) {
        // it fails where there are more than 2^64 rows
        state.combine(other).expect("the rows of a window can be counted");
    }
}

/// `product`, and how many values it is of.
struct Product<'a> {
    data: &'a [f64],
    usable: &'a [bool],
}

impl Fold for Product<'_> {
    const ROUNDS: bool = true;
    type State = (f64, u64);

    fn empty(&self) -> (f64, u64) {
        (1.0, 0)
    }

    #[inline]
    fn add(&self, state: &mut (f64, u64), position: usize) {
        if self.usable[position] {
            state.0 *= self.data[position];
            state.1 += 1;
        }
    }

    #[inline]
    fn combine(&self, state: &mut (f64, u64), other: &(f64, u64)) {
        state.0 *= other.0;
        state.1 += other.1;
    }
}

/// `bool_and`, `bool_or` and the `bit_` functions of numbers: the values put together by `with`, `None` without any.
struct Together<'a, T, W> {
    data: &'a [T],
    with: W,
    usable: &'a [bool],
}

impl<T: Copy + Send + Sync, W: Fn(T, T) -> T + Sync> Fold for Together<'_, T, W> {
    type State = Option<T>;

    fn empty(&self) -> Option<T> {
        None
    }

    #[inline]
    fn add(&self, state: &mut Option<T>, position: usize) {
        if self.usable[position] {
            self.combine(state, &Some(self.data[position]));
        }
    }

    #[inline]
    fn combine(&self, state: &mut Option<T>, other: &Option<T>) {
        *state = match (*state, *other) {
            (Some(a), Some(b)) => Some((self.with)(a, b)),
            (a, b) => a.or(b),
        };
    }
}

/// The sketch of `approx_count_distinct`, of the hashes of the values.
struct Sketch<'a> {
    hashes: &'a [u64],
    usable: &'a [bool],
}

impl Fold for Sketch<'_> {
    const SMALL: bool = false;
    type State = [u8; M];

    fn empty(&self) -> [u8; M] {
        [0; M]
    }

    #[inline]
    fn add(&self, state: &mut [u8; M], position: usize) {
        if self.usable[position] {
            let (register, value) = HyperLogLog::register(self.hashes[position]);
            state[register] = state[register].max(value);
        }
    }

    #[inline]
    fn combine(&self, state: &mut [u8; M], other: &[u8; M]) {
        for (register, other) in state.iter_mut().zip(other) {
            *register = (*register).max(*other);
        }
    }
}

/// The position of the row `arg_min` or `arg_max` takes: the first with the least or greatest key. One without a key,
/// where those are `usable`, goes after all others.
struct ArgExtreme<'a, C> {
    compare: C,
    wins: Ordering,
    keyed: &'a [bool],
    usable: &'a [bool],
}

impl<C: Fn(usize, usize) -> Ordering + Sync> Fold for ArgExtreme<'_, C> {
    type State = u32;

    fn empty(&self) -> u32 {
        NONE
    }

    #[inline]
    fn add(&self, state: &mut u32, position: usize) {
        if self.usable[position] {
            self.combine(state, &(position as u32));
        }
    }

    #[inline]
    fn combine(&self, state: &mut u32, other: &u32) {
        if *other == NONE {
            return;
        }
        let better = *state == NONE || {
            let (other, state) = (*other as usize, *state as usize);
            match (self.keyed[other], self.keyed[state]) {
                (true, true) => (self.compare)(other, state) == self.wins,
                (keyed, _) => keyed && !self.keyed[state],
            }
        };
        if better {
            *state = *other;
        }
    }
}

/// The position of the least or greatest value, the first of equal ones; [`NONE`] without any.
struct Extreme<'a, C> {
    compare: C,
    /// which of two values wins, as the first compares with the second
    wins: Ordering,
    usable: &'a [bool],
}

impl<C: Fn(usize, usize) -> Ordering + Sync> Fold for Extreme<'_, C> {
    type State = u32;

    fn empty(&self) -> u32 {
        NONE
    }

    #[inline]
    fn add(&self, state: &mut u32, position: usize) {
        if self.usable[position] {
            self.combine(state, &(position as u32));
        }
    }

    #[inline]
    fn combine(&self, state: &mut u32, other: &u32) {
        if *other != NONE && (*state == NONE || (self.compare)(*other as usize, *state as usize) == self.wins) {
            *state = *other;
        }
    }
}

/// The rows of the partition that starts at `begin`, counted from there, after `missing` ones that aren't there.
struct Partition<'a, F> {
    fold: &'a F,
    begin: usize,
    missing: usize,
}

impl<F: Fold> Fold for Partition<'_, F> {
    const SMALL: bool = F::SMALL;
    const ROUNDS: bool = F::ROUNDS;
    type State = F::State;

    fn empty(&self) -> F::State {
        self.fold.empty()
    }

    #[inline]
    fn add(&self, state: &mut F::State, position: usize) {
        if let Some(row) = position.checked_sub(self.missing) {
            self.fold.add(state, self.begin + row);
        }
    }

    #[inline]
    fn add_range(&self, state: &mut F::State, positions: Range<usize>) {
        let row = |position: usize| self.begin + position.saturating_sub(self.missing);
        self.fold.add_range(state, row(positions.start)..row(positions.end));
    }

    #[inline]
    fn combine(&self, state: &mut F::State, other: &F::State) {
        self.fold.combine(state, other);
    }
}

/// Positions in an order of theirs, and an index that finds the one at a place of the order in any frame.
struct Ranked {
    /// the position at each place of the order
    order: Vec<u32>,
    /// over [`Usable::places`], the place of each in the order
    index: RankIndex,
}

impl Ranked {
    /// The positions `usable` lists, by `compare` and then as they come.
    fn of_usable(usable: &Usable, compare: impl Fn(usize, usize) -> Ordering + Sync, threads: usize) -> Result<Self> {
        let order: Vec<u32> = (0..usable.len()).map(|place| usable.position(place) as u32).collect();
        Self::new(order, usable, compare, threads)
    }

    /// `order` has the positions to put in order, those `usable` lists among them.
    fn new(
        mut order: Vec<u32>,
        usable: &Usable,
        compare: impl Fn(usize, usize) -> Ordering + Sync,
        threads: usize,
    ) -> Result<Self> {
        interrupt::check()?;
        let count = order.iter().max().map_or(0, |&last| last as usize + 1);
        // no two are equal, so any sort gives this order
        let compare = |&a: &u32, &b: &u32| compare(a as usize, b as usize).then(a.cmp(&b));
        sort_by_ranges(&mut order, threads, compare)?;
        interrupt::check()?;
        let place_of: Vec<AtomicU32> = (0..count).map(|_| AtomicU32::new(0)).collect();
        let ranges = morsels(order.len(), threads, 1);
        workers::parts(threads, ranges.len(), |range| {
            for place in ranges[range].clone() {
                place_of[order[place] as usize].store(place as u32, Relaxed);
            }
            Ok(())
        })?;
        let numbers = written(usable.len(), threads, |range, numbers: &mut [u32]| {
            for (number, place) in numbers.iter_mut().zip(range) {
                *number = place_of[usable.position(place)].load(Relaxed);
            }
            Ok(())
        })?;
        let index = RankIndex::new(numbers, order.len(), threads)?;
        Ok(Self { order, index })
    }
}

/// How the folds of the frames of a partition are found.
enum Folds<'a, F: Fold> {
    /// by row: each frame had the rows of the one before, and took the ones it added
    Grown(Vec<F::State>),
    Tree(SegmentTree<Partition<'a, F>>),
}

/// Whether [`Evaluation::indexed_rows`] may have the results of `kind`.
fn by_rows(kind: holistic::Holistic) -> bool {
    use holistic::Holistic::*;
    matches!(
        kind,
        StringAgg
            | Product
            | BoolAnd
            | BoolOr
            | BitAnd
            | BitOr
            | BitXor
            | ApproxCountDistinct
            | Mode
            | ArgMin
            | ArgMax
            | ArgMinNull
            | ArgMaxNull
            | ArgMinNullsLast
            | ArgMaxNullsLast
    )
}

/// Whether values that are there more than once count the same as once.
fn same_if_distinct(kind: AggregateKind) -> bool {
    use holistic::Holistic::*;
    matches!(
        kind,
        AggregateKind::Holistic(BoolAnd | BoolOr | BitAnd | BitOr | ApproxCountDistinct)
    )
}

/// The places among the usable positions of the parts of a frame.
fn places(usable: &Usable, parts: &SubFrames) -> SubFrames {
    let mut places = SubFrames::default();
    parts.iter().for_each(|&part| places.push(usable.places(part)));
    places
}

/// The `values` at `positions`, NULL where there is [`NONE`].
fn gather(mut values: Vector, mut positions: Vec<u32>) -> Vector {
    let count = positions.len();
    let mut nulls = Vec::new();
    for (at, position) in positions.iter_mut().enumerate() {
        if *position == NONE {
            *position = at as u32;
            nulls.push(at);
        }
    }
    values.slice(&SelectionVector::from_vec(positions), count);
    values.flatten(count);
    nulls.into_iter().for_each(|at| values.set_null(at, true));
    values
}

impl Evaluation<'_> {
    /// The results of all positions of the part, whose `frames` are given, from an index over its rows; `None` for
    /// the windows that have none.
    pub(super) fn indexed(&self, frames: Frames) -> Result<Option<Pieces>> {
        use WindowFunction::*;
        match self.window.function {
            Aggregate => self.indexed_aggregate(frames),
            FirstValue | LastValue | NthValue => self.indexed_values(frames).map(Some),
            RowNumber | Rank | PercentRank | CumeDist | Ntile if self.arg_keys.is_some() => {
                self.indexed_ranks(frames).map(Some)
            }
            _ => Ok(None),
        }
    }

    /// The results of the states `state_of` gives by position.
    fn states(&self, state_of: impl Fn(usize) -> Result<AggregateState> + Sync) -> Result<Pieces> {
        self.per_range(|range| {
            let count = range.len();
            let mut result = Results::new(self.window, count);
            for position in range {
                check_at(position)?;
                result.push_state(state_of(position)?, self.window)?;
            }
            result.flush(self.window)?;
            Ok((result.column, count))
        })
    }

    /// The `values` at the positions `source_of` gives by position, NULL where that is [`NONE`].
    fn gathered(&self, values: &Vector, source_of: impl Fn(usize) -> Result<u32> + Sync) -> Result<Pieces> {
        self.per_range(|range| {
            let count = range.len();
            let sources = range
                .map(|position| {
                    check_at(position)?;
                    source_of(position)
                })
                .collect::<Result<Vec<u32>>>()?;
            Ok((gather(values.clone(), sources), count))
        })
    }

    /// A column that `fill` writes: given it, the index of a result in it and the position whose it is.
    fn filled(&self, fill: impl Fn(&mut Vector, usize, usize) -> Result<()> + Sync) -> Result<Pieces> {
        self.filled_in(0, fill)
    }

    /// [`Self::filled`] for `work` rows gone through in all.
    fn filled_in(&self, work: usize, fill: impl Fn(&mut Vector, usize, usize) -> Result<()> + Sync) -> Result<Pieces> {
        self.per_work(work, |range| {
            let count = range.len();
            let mut column = Results::new(self.window, count).column;
            for (index, position) in range.enumerate() {
                check_at(position)?;
                fill(&mut column, index, position)?;
            }
            Ok((column, count))
        })
    }

    /// The positions FILTER lets in, and where `values` says so, only those with a value.
    fn usable(&self, values: bool) -> Usable {
        let has_nulls = |input: &Vector| !input.validity().all_valid();
        if self.window.filter.is_none() && !(values && self.input.as_ref().is_some_and(has_nulls)) {
            return Usable::all(self.rows.len());
        }
        let mask = self.usable_mask(values);
        Usable::new(self.rows.len(), |position| mask[position])
    }

    fn usable_mask(&self, values: bool) -> Vec<bool> {
        let mut mask = self.filtered_in.clone();
        if values && let Some(input) = &self.input {
            let validity = input.validity();
            for (position, usable) in mask.iter_mut().enumerate() {
                *usable &= validity.is_valid(position);
            }
        }
        mask
    }

    fn indexed_aggregate(&self, frames: Frames) -> Result<Option<Pieces>> {
        use AggregateKind::*;
        let window = self.window;
        let function = window.aggregate.as_ref().expect("an aggregate window has a function");
        if function.user.is_some() {
            return Ok(None);
        }
        let exported = function.export.is_some();
        // the least of the distinct values is the least of them all
        if window.distinct
            && self.input.is_some()
            && !matches!(function.kind, Min | Max)
            && !same_if_distinct(function.kind)
        {
            let result = if window.exclude == WindowExclude::NoOther {
                self.indexed_distinct(function, frames)?
            } else {
                self.distinct_without_excluded(function, frames)?
            };
            return match (result, function.kind) {
                (None, List | Holistic(holistic::Holistic::StringAgg)) if !exported => self.lists(function, frames),
                (result, _) => Ok(result),
            };
        }
        match (function.kind, &self.input) {
            (CountStar, _) | (Count, None) => self.indexed_counts(frames, &self.usable(false)).map(Some),
            (Count, Some(_)) => self.indexed_counts(frames, &self.usable(true)).map(Some),
            (SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal, Some(input)) => {
                if input.physical_type() == PhysicalType::Int128 {
                    let fold = Wide {
                        data: input.data::<i128>(),
                        usable: &self.usable_mask(true),
                    };
                    return self.indexed_fold(fold, frames, |position, state| {
                        if state.overflow {
                            return self.naive_state(frames[position], position);
                        }
                        Ok(AggregateState::Integer {
                            sum: state.sum,
                            count: state.count,
                        })
                    });
                }
                let usable = self.usable(true);
                let sums = with_integers!(
                    input,
                    data => PrefixSums::new(usable.len(), self.threads, |place| i128::from(data[usable.position(place)]))?,
                    return Ok(None)
                );
                let sum_at = |position: usize| {
                    let (mut sum, mut count) = (0, 0u64);
                    for &part in self.sub_frames(frames[position], position).iter() {
                        let places = usable.places(part);
                        sum += sums.sum(places);
                        count += (places.1 - places.0) as u64;
                    }
                    Ok((sum, count))
                };
                self.summed(function, frames, &self.ranges(), || &sum_at).map(Some)
            }
            // (the same in any order, so also in that of an ORDER BY of the argument)
            (SumDouble | AvgDouble, Some(input)) if input.physical_type() == PhysicalType::Double => {
                let fold = Doubles {
                    data: input.data::<f64>(),
                    usable: &self.usable_mask(true),
                };
                if !exported && window.return_type == LogicalType::DOUBLE {
                    return self.double_sums(&fold, frames, function.kind == AvgDouble).map(Some);
                }
                self.indexed_fold(fold, frames, |_, state| {
                    Ok(AggregateState::Double {
                        sum: Box::new(state.sum),
                        count: state.count.into(),
                    })
                })
            }
            (Holistic(kind), Some(input))
                if is_deviation(kind)
                    && !exported
                    && input.physical_type() == PhysicalType::Double
                    && self.arg_keys.is_none() =>
            {
                let fold = Deviations {
                    data: input.data::<f64>(),
                    usable: &self.usable_mask(true),
                };
                self.indexed_fold(fold, frames, |_, state| Ok(AggregateState::Deviation(state)))
            }
            (Min | Max, Some(input)) if !exported && *input.logical_type() == window.return_type => {
                let wins = if function.kind == Min {
                    Ordering::Less
                } else {
                    Ordering::Greater
                };
                let usable = &self.usable_mask(true);
                with_order!(input, self.input_keys()?, compare => {
                    let fold = Extreme { compare, wins, usable };
                    let folds = self.folds(&fold, frames)?;
                    self.gathered(input, |position| Ok(self.fold_at(&folds, frames, position)))
                })
                .map(Some)
            }
            (First | Last | AnyValue, Some(input)) if !exported && *input.logical_type() == window.return_type => {
                let usable = self.usable(function.kind == AnyValue);
                self.indexed_places(frames, &usable, |_, count| match (count, function.kind) {
                    (0, _) => None,
                    (_, Last) => Some(count - 1),
                    _ => Some(0),
                })
                .map(Some)
            }
            (List, Some(_)) if !exported => self.lists(function, frames),
            (Holistic(kind), Some(_)) if !exported && by_rows(kind) => self.indexed_rows(function, kind, frames),
            (Holistic(holistic::Holistic::Mad), Some(_)) if !exported => self.indexed_mad(frames),
            (Holistic(kind), Some(_)) if !exported => self.indexed_quantile(kind, frames),
            _ => Ok(None),
        }
    }

    /// The ranges of positions that threads take one after another.
    fn ranges(&self) -> Vec<Range<usize>> {
        morsels(self.rows.len(), self.threads, 1)
    }

    /// [`Self::ranges`] for frames that go on from the one before. The first of a range is gone through: where those
    /// are wide, there is a range for each thread.
    fn moving_ranges(&self, frames: Frames) -> Vec<Range<usize>> {
        let ranges = self.ranges();
        let width = |range: &Range<usize>| match frames.get(range.start) {
            Some(frame) => frame.1.saturating_sub(frame.0),
            None => 0,
        };
        if ranges.iter().map(width).sum::<usize>() <= self.rows.len() {
            return ranges;
        }
        let share = ranges.len().div_ceil(self.threads.max(1));
        (ranges.chunks(share))
            .map(|ranges| ranges[0].start..ranges[ranges.len() - 1].end)
            .collect()
    }

    /// The results of a sum, average or count from the sum and the number of the values of each frame. What `start`
    /// gives is asked for those of the positions of one of the `ranges`, one after another.
    fn summed<F: FnMut(usize) -> Result<(i128, u64)>>(
        &self,
        function: &AggregateFunction,
        frames: Frames,
        ranges: &[Range<usize>],
        start: impl Fn() -> F + Sync,
    ) -> Result<Pieces> {
        use AggregateKind::*;
        let window = self.window;
        // the sum is the result: no number of rows adds up 64-bit values to one that doesn't fit
        let is_result = function.export.is_none()
            && match function.kind {
                SumInteger => window.return_type == LogicalType::HUGEINT,
                SumDecimal => (window.return_type.decimal_properties()).is_some_and(|(width, _)| width == MAX_WIDTH),
                _ => false,
            };
        workers::parts(self.threads, ranges.len(), |range| {
            let range = ranges[range].clone();
            let count = range.len();
            let mut sum_at = start();
            if !is_result {
                let mut result = Results::new(window, count);
                for position in range {
                    check_at(position)?;
                    let (sum, values) = sum_at(position)?;
                    let state = match function.kind {
                        Count => AggregateState::Count(values as i64),
                        _ => self.integer_sum(function, frames, position, sum, values)?,
                    };
                    result.push_state(state, window)?;
                }
                result.flush(window)?;
                return Ok((result.column, count));
            }
            let mut column = Vector::new(window.return_type.clone(), count.max(1));
            let mut nulls = Vec::new();
            for (at, (result, position)) in column.data_mut::<i128>().iter_mut().zip(range).enumerate() {
                check_at(position)?;
                let (sum, values) = sum_at(position)?;
                *result = sum;
                if values == 0 {
                    nulls.push(at);
                }
            }
            nulls.into_iter().for_each(|at| column.set_null(at, true));
            Ok((column, count))
        })
    }

    /// The state of a sum of integers; of one that doesn't fit what the function adds up in, its error.
    fn integer_sum(
        &self,
        function: &AggregateFunction,
        frames: Frames,
        position: usize,
        sum: i128,
        count: u64,
    ) -> Result<AggregateState> {
        if function.kind == AggregateKind::SumNoOverflow && i64::try_from(sum).is_err() {
            return self.naive_state(frames[position], position);
        }
        Ok(AggregateState::Integer { sum, count })
    }

    fn indexed_counts(&self, frames: Frames, usable: &Usable) -> Result<Pieces> {
        let function = self
            .window
            .aggregate
            .as_ref()
            .expect("an aggregate window has a function");
        if function.export.is_none() && self.window.return_type == LogicalType::BIGINT {
            return self.per_range(|range| {
                let count = range.len();
                let mut column = Vector::new(LogicalType::BIGINT, count.max(1));
                for (result, position) in column.data_mut::<i64>().iter_mut().zip(range) {
                    check_at(position)?;
                    *result = usable.count(&self.sub_frames(frames[position], position)) as i64;
                }
                Ok((column, count))
            });
        }
        self.states(|position| {
            let count = usable.count(&self.sub_frames(frames[position], position));
            Ok(AggregateState::Count(count as i64))
        })
    }

    /// The aggregates that [`by_rows`] names.
    fn indexed_rows(
        &self,
        function: &AggregateFunction,
        kind: holistic::Holistic,
        frames: Frames,
    ) -> Result<Option<Pieces>> {
        use holistic::Holistic::*;
        let input = self.input.as_ref().expect("checked by the caller");
        let ty = &self.window.return_type;
        // in the order of the argument's own ORDER BY, each frame is another order of the rows
        let in_order = self.arg_keys.is_none();
        match kind {
            StringAgg => self.lists(function, frames),
            Product if in_order && input.physical_type() == PhysicalType::Double && *ty == LogicalType::DOUBLE => {
                let fold = self::Product {
                    data: input.data::<f64>(),
                    usable: &self.usable_mask(true),
                };
                self.folded(fold, frames, |(product, count)| (count > 0).then_some(product))
                    .map(Some)
            }
            BoolAnd | BoolOr if input.logical_type() == ty && input.physical_type() == PhysicalType::Bool => {
                let with = match kind {
                    BoolAnd => |a: bool, b: bool| a && b,
                    _ => |a, b| a || b,
                };
                self.together(input.data::<bool>(), with, frames).map(Some)
            }
            BitAnd | BitOr | BitXor if input.logical_type() == ty && ordered_as_stored(ty) => {
                macro_rules! bits {
                    ($data:expr) => {
                        match kind {
                            BitAnd => self.together($data, |a, b| a & b, frames),
                            BitOr => self.together($data, |a, b| a | b, frames),
                            _ => self.together($data, |a, b| a ^ b, frames),
                        }
                        .map(Some)
                    };
                }
                match input.physical_type() {
                    PhysicalType::Int128 => bits!(input.data::<i128>()),
                    PhysicalType::UInt128 => bits!(input.data::<u128>()),
                    _ => with_integers!(input, data => bits!(data), Ok(None)),
                }
            }
            ApproxCountDistinct if *ty == LogicalType::BIGINT => {
                let hashes = hash_vector(input, self.rows.len())?;
                let fold = Sketch {
                    hashes: &hashes.data::<u64>()[..self.rows.len()],
                    usable: &self.usable_mask(true),
                };
                self.folded(fold, frames, |registers| Some(HyperLogLog::count_of(&registers)))
                    .map(Some)
            }
            Mode if in_order && !self.window.distinct && input.logical_type() == ty => self.modes(frames).map(Some),
            ArgMin | ArgMax | ArgMinNull | ArgMaxNull | ArgMinNullsLast | ArgMaxNullsLast
                if in_order && input.physical_type() == PhysicalType::Struct =>
            {
                let [value, key] = input.struct_children() else {
                    return Ok(None);
                };
                let count = self.rows.len();
                let flat = |child: &Vector| {
                    let mut child = child.clone();
                    child.flatten(count);
                    child
                };
                let (value, key) = (flat(value), flat(key));
                if value.logical_type() != ty {
                    return Ok(None);
                }
                let valid = |of: &Vector| (0..count).map(|position| of.is_valid(position)).collect::<Vec<bool>>();
                let keyed = valid(&key);
                let mut usable = self.filtered_in.clone();
                if !matches!(kind, ArgMinNullsLast | ArgMaxNullsLast) {
                    usable
                        .iter_mut()
                        .zip(&keyed)
                        .for_each(|(usable, keyed)| *usable &= keyed);
                }
                if matches!(kind, ArgMin | ArgMax) {
                    usable
                        .iter_mut()
                        .zip(valid(&value))
                        .for_each(|(usable, valid)| *usable &= valid);
                }
                let wins = match kind {
                    ArgMin | ArgMinNull | ArgMinNullsLast => Ordering::Less,
                    _ => Ordering::Greater,
                };
                with_order!(&key, &value_key_buffer(&key, count)?, compare => {
                    let fold = ArgExtreme { compare, wins, keyed: &keyed, usable: &usable };
                    let folds = self.folds(&fold, frames)?;
                    self.gathered(&value, |position| Ok(self.fold_at(&folds, frames, position)))
                })
                .map(Some)
            }
            _ => Ok(None),
        }
    }

    /// A fold of each frame, whose result is a number, or NULL.
    fn folded<F: Fold, T: NativeType>(
        &self,
        fold: F,
        frames: Frames,
        result_of: impl Fn(F::State) -> Option<T> + Sync,
    ) -> Result<Pieces> {
        let folds = self.folds(&fold, frames)?;
        // a state that isn't small is as much work as many rows
        let work = if F::SMALL { 0 } else { frames.len() * 64 };
        self.filled_in(work, |column, index, position| {
            match result_of(self.fold_at(&folds, frames, position)) {
                Some(result) => column.data_mut::<T>()[index] = result,
                None => column.set_null(index, true),
            }
            Ok(())
        })
    }

    /// `sum` and `avg` of DOUBLEs. A frame that few rows leave and enter goes on from the one before, as in sums that
    /// don't round the values can be taken out again; the others are folds of a tree.
    fn double_sums(&self, fold: &Doubles, frames: Frames, average: bool) -> Result<Pieces> {
        let folds = self.folds(fold, frames)?;
        let moves = self.window.exclude == WindowExclude::NoOther;
        self.per_work(0, |range| {
            let count = range.len();
            let mut column = Results::new(self.window, count).column;
            let mut before: Option<((usize, usize), DoubleState)> = None;
            for (index, position) in range.enumerate() {
                check_at(position)?;
                let frame = frames[position];
                let state = before
                    .and_then(|(from, state)| fold.moved(state, from, frame))
                    .unwrap_or_else(|| self.fold_at(&folds, frames, position));
                match state.count {
                    0 => column.set_null(index, true),
                    count => {
                        let sum = state.sum.value();
                        column.data_mut::<f64>()[index] = if average { sum / f64::from(count) } else { sum };
                    }
                }
                before = moves.then_some((frame, state));
            }
            Ok((column, count))
        })
    }

    fn together<T: NativeType + Copy + Send + Sync>(
        &self,
        data: &[T],
        with: impl Fn(T, T) -> T + Sync,
        frames: Frames,
    ) -> Result<Pieces> {
        let fold = Together {
            data,
            with,
            usable: &self.usable_mask(true),
        };
        self.folded(fold, frames, |state| state)
    }

    /// What EXCLUDE leaves out around `position`, and the row of it that stays.
    fn hole(&self, position: usize) -> ((usize, usize), Option<usize>) {
        match self.window.exclude {
            WindowExclude::NoOther => ((0, 0), None),
            WindowExclude::CurrentRow => ((position, position + 1), None),
            WindowExclude::Group => (self.peers.at(position), None),
            WindowExclude::Ties => (self.peers.at(position), Some(position)),
        }
    }

    /// `mode`.
    fn modes(&self, frames: Frames) -> Result<Pieces> {
        let input = self.input.as_ref().expect("a mode has an argument");
        let occurrences = self.occurrences()?;
        let kinds = Kinds::new(&occurrences, &self.usable_mask(true));
        let ranges = self.moving_ranges(frames);
        workers::parts(self.threads, ranges.len(), |range| {
            let mut moving = Moving::new(Mode::new(&kinds, &occurrences));
            let count = ranges[range].len();
            let sources = (ranges[range].clone())
                .map(|position| {
                    check_at(position)?;
                    let (hole, keep) = self.hole(position);
                    moving.go_to(frames[position], hole, keep)?;
                    Ok(moving.rows.first().map_or(NONE, |first| first as u32))
                })
                .collect::<Result<Vec<u32>>>()?;
            Ok((gather(input.clone(), sources), count))
        })
    }

    /// Counts and sums of the distinct integers of frames with EXCLUDE.
    fn distinct_without_excluded(&self, function: &AggregateFunction, frames: Frames) -> Result<Option<Pieces>> {
        use AggregateKind::*;
        let input = self.input.as_ref().expect("checked by the caller");
        if !matches!(
            function.kind,
            Count | SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal
        ) {
            return Ok(None);
        }
        let occurrences = self.occurrences()?;
        let kinds = Kinds::new(&occurrences, &self.usable_mask(true));
        let ranges = self.moving_ranges(frames);
        macro_rules! of {
            ($value:expr) => {
                self.summed(function, frames, &ranges, || {
                    let mut moving = Moving::new(DistinctSum::new(&kinds, $value));
                    move |position| {
                        let (hole, keep) = self.hole(position);
                        moving.go_to(frames[position], hole, keep)?;
                        Ok((moving.rows.sum, moving.rows.count))
                    }
                })
                .map(Some)
            };
        }
        if function.kind == Count {
            return of!(|_: usize| 0i128);
        }
        with_integers!(input, data => of!(|position: usize| i128::from(data[position])), Ok(None))
    }

    /// One buffer of a part for each position, `size` values long and written by `fill`, and where each part ends.
    /// Threads share the positions by what they write.
    fn shared_out<T: Copy + Default + Send>(
        &self,
        size: impl Fn(usize) -> usize,
        fill: impl Fn(usize, &mut [T]) + Sync,
    ) -> Result<(Vec<T>, Vec<usize>)> {
        let count = self.rows.len();
        let mut ends = Vec::with_capacity(count);
        let mut all = 0;
        for position in 0..count {
            check_at(position)?;
            all += size(position);
            ends.push(all);
        }
        let mut values = vec![T::default(); all];
        self.fill_shares(&ends, &mut values, fill)?;
        Ok((values, ends))
    }

    /// Has threads `fill` the part of `values` of each position, which `ends` tells.
    fn fill_shares<T: Send>(
        &self,
        ends: &[usize],
        values: &mut [T],
        fill: impl Fn(usize, &mut [T]) + Sync,
    ) -> Result<()> {
        let (all, count) = (values.len(), ends.len());
        let shares = (all / super::PARALLEL_WORK).clamp(1, self.allowed.max(1) * 4);
        let mut tasks = Vec::with_capacity(shares);
        let (mut rest, mut first, mut begin) = (values, 0, 0);
        for share in 1..=shares {
            let last = match share == shares {
                true => count,
                false => ends.partition_point(|&end| end <= all / shares * share).max(first),
            };
            let end = if last == 0 { 0 } else { ends[last - 1] };
            let mut places;
            (places, rest) = std::mem::take(&mut rest).split_at_mut(end - begin);
            let (positions, fill) = (first..last, &fill);
            (first, begin) = (last, end);
            tasks.push(move || {
                let mut work = Work::default();
                for position in positions {
                    let before = if position == 0 { 0 } else { ends[position - 1] };
                    let part;
                    (part, places) = std::mem::take(&mut places).split_at_mut(ends[position] - before);
                    work.add(part.len())?;
                    fill(position, part);
                }
                Ok(())
            });
        }
        workers::each(tasks).map(|_| ())
    }

    /// `list` of values of a fixed size, over all rows of each frame but those of EXCLUDE.
    fn whole_lists<T: NativeType + Copy + Send + Sync>(&self, frames: Frames) -> Result<Pieces> {
        let input = self.input.as_ref().expect("a list has an argument");
        let count = self.rows.len();
        let parts = |position: usize| self.sub_frames(frames[position], position);
        let mut ends = Vec::with_capacity(count);
        let mut column = Vector::new(self.window.return_type.clone(), count.max(1));
        let mut all = 0;
        for (position, entry) in column.data_mut::<ListEntry>()[..count].iter_mut().enumerate() {
            check_at(position)?;
            let size: usize = parts(position).iter().map(|part| part.1 - part.0).sum();
            *entry = ListEntry::new(all as u64, size as u64);
            all += size;
            ends.push(all);
        }
        column.set_list_size(all);
        let data = input.data::<T>();
        let child = column.list_child_mut();
        self.fill_shares(&ends, &mut child.data_mut::<T>()[..all], |position, mut to| {
            for &(from, end) in parts(position).iter() {
                let place;
                (place, to) = std::mem::take(&mut to).split_at_mut(end - from);
                place.copy_from_slice(&data[from..end]);
            }
        })?;
        if !input.validity().all_valid() {
            let valid = input.validity();
            let (mut at, mut work) = (0, Work::default());
            for position in 0..count {
                let begin = at;
                for &(from, end) in parts(position).iter() {
                    child
                        .validity_mut()
                        .set_range(at, end - from, |row| valid.is_valid(from + row));
                    at += end - from;
                }
                work.add(at - begin)?;
            }
        }
        let empty = (0..count).filter(|&position| ends[position] == if position == 0 { 0 } else { ends[position - 1] });
        empty.for_each(|position| column.set_null(position, true));
        Ok(vec![(column, count)])
    }

    /// `list` and `string_agg`, from the rows of each frame: their results are as large.
    fn lists(&self, function: &AggregateFunction, frames: Frames) -> Result<Option<Pieces>> {
        let window = self.window;
        let input = self.input.as_ref().expect("checked by the caller");
        let keys = window.distinct.then(|| self.input_keys()).transpose()?;
        let count = self.rows.len();
        let plain = window.filter.is_none() && self.arg_keys.is_none() && keys.is_none();
        // the rows of a frame, as ranges of those that follow each other
        let each = |position: usize, add: &mut dyn FnMut(usize, usize)| -> Result<()> {
            if plain {
                let parts = self.sub_frames(frames[position], position);
                parts.iter().for_each(|&(from, to)| add(from, to));
                return Ok(());
            }
            let mut rows = Vec::new();
            self.aggregated_rows(frames[position], position, keys, &mut rows)?;
            rows.chunk_by(|a, b| a.0 + 1 == b.0)
                .for_each(|rows| add(rows[0].0, rows[rows.len() - 1].0 + 1));
            Ok(())
        };
        if function.kind == AggregateKind::List {
            if window.return_type != LogicalType::list(input.logical_type().clone()) {
                return Ok(None);
            }
            if plain && self.partitions.len() == 1 {
                let whole = with_fixed!(input, T => Some(self.whole_lists::<T>(frames)?), None);
                if whole.is_some() {
                    return Ok(whole);
                }
            }
            return self
                .per_work(rows_of(frames), |range| {
                    let rows = range.len();
                    let mut column = Vector::new(window.return_type.clone(), rows.max(1));
                    let (mut size, mut work) = (0, Work::default());
                    for (index, position) in range.enumerate() {
                        let begin = size;
                        each(position, &mut |from, to| {
                            column.set_list_size(size + to - from);
                            let child = column.list_child_mut();
                            child.copy_range_from(input, from, to - from, size, StringCopy::Reference);
                            size += to - from;
                        })?;
                        work.add(size - begin)?;
                        let entry = ListEntry::new(begin as u64, (size - begin) as u64);
                        column.data_mut::<ListEntry>()[index] = entry;
                        if size == begin {
                            column.set_null(index, true);
                        }
                    }
                    Ok((column, rows))
                })
                .map(Some);
        }
        let is_text = |of: &Vector| of.logical_type().id() == LogicalTypeId::Varchar;
        let (texts, separators) = match function.arguments.len() {
            1 if is_text(input) => (input, None),
            2 if input.physical_type() == PhysicalType::Struct => match input.struct_children() {
                [texts, separators] if is_text(texts) && is_text(separators) => (texts, Some(separators)),
                _ => return Ok(None),
            },
            _ => return Ok(None),
        };
        let texts = texts.to_unified(count);
        let separators = separators.map(|separators| separators.to_unified(count));
        // `StringAggBind`: a NULL separator leaves the bound one, a comma
        let separator = |row: usize| match &separators {
            Some(separators) if separators.is_valid(row) => separators.str_at(row),
            _ => b",",
        };
        if plain && self.partitions.len() == 1 {
            let size = |row: usize| match texts.is_valid(row) {
                true => texts.str_at(row).len() + separator(row).len(),
                false => 0,
            };
            let mut before = vec![0];
            (0..count).for_each(|row| before.push(before[row] + size(row)));
            let usable = Usable::new(count, |row| texts.is_valid(row));
            let first = |position: usize| usable.nth(&self.sub_frames(frames[position], position), 0);
            let (bytes, ends) = self.shared_out(
                |position| {
                    let parts = self.sub_frames(frames[position], position);
                    let all: usize = parts.iter().map(|part| before[part.1] - before[part.0]).sum();
                    all - first(position).map_or(0, |first| separator(first).len())
                },
                |position, mut to: &mut [u8]| {
                    let mut add = |bytes: &[u8]| {
                        let place;
                        (place, to) = std::mem::take(&mut to).split_at_mut(bytes.len());
                        place.copy_from_slice(bytes);
                    };
                    let first = first(position);
                    for row in self
                        .sub_frames(frames[position], position)
                        .iter()
                        .flat_map(|part| part.0..part.1)
                    {
                        if texts.is_valid(row) {
                            if first != Some(row) {
                                add(separator(row));
                            }
                            add(texts.str_at(row));
                        }
                    }
                },
            )?;
            let mut column = Vector::new(window.return_type.clone(), count.max(1));
            column.set_strs_owned(bytes, &ends);
            (0..count)
                .filter(|&position| first(position).is_none())
                .for_each(|position| column.set_null(position, true));
            return Ok(Some(vec![(column, count)]));
        }
        self.per_work(rows_of(frames), |range| {
            let rows = range.len();
            let mut work = Work::default();
            let (mut bytes, mut ends, mut nulls) = (Vec::new(), Vec::with_capacity(rows), Vec::new());
            for (index, position) in range.enumerate() {
                let (mut first, before) = (true, bytes.len());
                each(position, &mut |from, to| {
                    for row in (from..to).filter(|&row| texts.is_valid(row)) {
                        if !std::mem::take(&mut first) {
                            bytes.extend_from_slice(separator(row));
                        }
                        bytes.extend_from_slice(texts.str_at(row));
                    }
                })?;
                let frame = frames[position];
                work.add((bytes.len() - before) / 8 + frame.1.saturating_sub(frame.0))?;
                ends.push(bytes.len());
                if first {
                    nulls.push(index);
                }
            }
            let mut column = Vector::new(window.return_type.clone(), rows.max(1));
            column.set_strs_owned(bytes, &ends);
            nulls.into_iter().for_each(|index| column.set_null(index, true));
            Ok((column, rows))
        })
        .map(Some)
    }

    /// `sum`, `avg` and `count` of the distinct values of each frame, and what else is a [`Fold`] of them.
    fn indexed_distinct(&self, function: &AggregateFunction, frames: Frames) -> Result<Option<Pieces>> {
        use AggregateKind::*;
        let input = self.input.as_ref().expect("checked by the caller");
        match (function.kind, input.physical_type()) {
            (Count, _) => return self.distinct_sums(function, frames, |_| 0).map(Some),
            (SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal, PhysicalType::Int128) => {
                let fold = Wide {
                    data: input.data::<i128>(),
                    usable: &self.usable_mask(true),
                };
                return self.distinct_folds(&fold, frames, |position, state| {
                    if state.overflow {
                        return self.naive_state(frames[position], position);
                    }
                    Ok(AggregateState::Integer {
                        sum: state.sum,
                        count: state.count,
                    })
                });
            }
            (SumInteger | SumNoOverflow | SumDecimal | AvgInteger | AvgDecimal, _) => {}
            // in the order of the argument's own ORDER BY, each frame is another order of the rows
            (SumDouble | AvgDouble, PhysicalType::Double) if self.arg_keys.is_none() => {
                let fold = Doubles {
                    data: input.data::<f64>(),
                    usable: &self.usable_mask(true),
                };
                return self.distinct_folds(&fold, frames, |_, state| {
                    Ok(AggregateState::Double {
                        sum: Box::new(state.sum),
                        count: state.count.into(),
                    })
                });
            }
            (Holistic(kind), PhysicalType::Double)
                if is_deviation(kind) && function.export.is_none() && self.arg_keys.is_none() =>
            {
                let fold = Deviations {
                    data: input.data::<f64>(),
                    usable: &self.usable_mask(true),
                };
                return self.distinct_folds(&fold, frames, |_, state| Ok(AggregateState::Deviation(state)));
            }
            _ => return Ok(None),
        }
        with_integers!(
            input,
            data => self.distinct_sums(function, frames, |position| i128::from(data[position])).map(Some),
            Ok(None)
        )
    }

    /// The sums of the distinct values of each frame, or how many there are. Of frames that start with their
    /// partition, they are those of the rows with the first of each value; where no end goes back, each frame goes on
    /// from the one before.
    fn distinct_sums(
        &self,
        function: &AggregateFunction,
        frames: Frames,
        value: impl Fn(usize) -> i128 + Copy + Sync,
    ) -> Result<Pieces> {
        let occurrences = self.occurrences()?;
        let kinds = self.per_range(|range| {
            let running = (self.partitions_in(range.clone())).all(|(begin, _, positions)| {
                frames[positions]
                    .iter()
                    .all(|frame| frame.0 == begin && frame.0 <= frame.1)
            });
            let forward = (frames[range.start.saturating_sub(1)..range.end].windows(2))
                .all(|pair| pair[0].0 <= pair[1].0 && pair[0].1 <= pair[1].1);
            Ok((running, forward))
        })?;
        let ranges = self.ranges();
        if kinds.iter().all(|kind| kind.0) {
            let firsts = written(self.rows.len(), self.threads, |range, firsts: &mut [bool]| {
                let first = range.start;
                for (begin, _, positions) in self.partitions_in(range) {
                    for position in positions {
                        firsts[position - first] = occurrences.is_first_from(begin, position);
                    }
                }
                Ok(())
            })?;
            let usable = Usable::new(firsts.len(), |position| firsts[position]);
            if function.kind == AggregateKind::Count {
                return self.indexed_counts(frames, &usable);
            }
            let sums = PrefixSums::new(usable.len(), self.threads, |place| value(usable.position(place)))?;
            let sum_at = |position: usize| {
                let places = usable.places(frames[position]);
                Ok((sums.sum(places), (places.1 - places.0) as u64))
            };
            return self.summed(function, frames, &ranges, || &sum_at);
        }
        if kinds.iter().all(|kind| kind.1) {
            let ranges = self.moving_ranges(frames);
            return self.summed(function, frames, &ranges, || {
                let mut sliding = Sliding::new(&occurrences, value);
                move |position| Ok(sliding.at(frames[position]))
            });
        }
        let usable = self.usable_mask(true);
        let value = |position: usize| usable[position].then(|| value(position));
        let previous = |position: usize| occurrences.before(position);
        let results = distinct_sums(usable.len(), frames, previous, value, check_at)?;
        self.summed(function, frames, &ranges, || |position: usize| Ok(results[position]))
    }

    /// A fold of the distinct values of each frame.
    fn distinct_folds<F: Fold>(
        &self,
        fold: &F,
        frames: Frames,
        state_of: impl Fn(usize, F::State) -> Result<AggregateState> + Sync,
    ) -> Result<Option<Pieces>> {
        let occurrences = self.occurrences()?;
        let trees = (self.partitions.iter())
            .map(|&(begin, end)| {
                let missing = 0;
                let fold = Partition { fold, begin, missing };
                DistinctTree::new(fold, begin, end - begin, &occurrences, self.threads)
            })
            .collect::<Result<Vec<_>>>()?;
        self.states(|position| {
            let partition = self.partitions.partition_point(|partition| partition.1 <= position);
            let begin = self.partitions[partition].0;
            let (from, to) = frames[position];
            let state = match from < to {
                true => trees[partition].fold((from - begin, to - begin)),
                false => fold.empty(),
            };
            state_of(position, state)
        })
        .map(Some)
    }

    /// Where the value at each position is the time before and the next time.
    fn occurrences(&self) -> Result<Occurrences> {
        let input = self.input.as_ref().expect("DISTINCT is of an argument");
        let (count, usable) = (self.rows.len(), &self.usable_mask(true));
        let is_text = matches!(input.logical_type().id(), LogicalTypeId::Varchar | LogicalTypeId::Blob);
        if is_text {
            let texts = input.to_unified(count);
            return Occurrences::new(
                count,
                self.threads,
                |position| usable[position].then(|| hash_bytes(texts.str_at(position))),
                |a, b| texts.str_at(a) == texts.str_at(b),
            );
        }
        // equal values have equal hashes, those of which compare as the same too
        let wide = |value: u128| murmur64(value as u64 ^ murmur64((value >> 64) as u64));
        let float = |value: f64| match value {
            0.0 => 0,
            value if value.is_nan() => 1,
            value => murmur64(value.to_bits()),
        };
        let stored = ordered_as_stored(input.logical_type());
        let hash = |of: &(dyn Fn(usize) -> u64 + Sync)| {
            written(count, self.threads, |range, hashes: &mut [u64]| {
                for (position, hash) in range.zip(hashes) {
                    check_at(position)?;
                    if usable[position] {
                        *hash = of(position);
                    }
                }
                Ok(())
            })
        };
        let hashes = match (input.logical_type().id(), input.physical_type()) {
            (LogicalTypeId::Float, _) => hash(&|at| float(f64::from(input.data::<f32>()[at])))?,
            (LogicalTypeId::Double, _) => hash(&|at| float(input.data::<f64>()[at]))?,
            (LogicalTypeId::Boolean, _) => hash(&|at| murmur64(u64::from(input.data::<bool>()[at])))?,
            (_, PhysicalType::Int128) if stored => hash(&|at| wide(input.data::<i128>()[at] as u128))?,
            (_, PhysicalType::UInt128) if stored => hash(&|at| wide(input.data::<u128>()[at]))?,
            _ if stored => with_integers!(
                input,
                data => hash(&|at| murmur64(i128::from(data[at]) as u64))?,
                unreachable!("{} is stored as a number", input.logical_type())
            ),
            _ => {
                let keys = self.input_keys()?;
                hash(&|at| hash_bytes(&keys[at]))?
            }
        };
        with_order!(input, self.input_keys()?, compare => Occurrences::new(
            count,
            self.threads,
            |position| usable[position].then(|| hashes[position]),
            |a, b| compare(a, b) == Ordering::Equal,
        ))
    }

    /// What finds the folds of the frames of each partition. Each has a tree of its own, so that how sums of floating
    /// point numbers round does not depend on which partitions a thread happens to get together.
    fn folds<'f, F: Fold>(&self, fold: &'f F, frames: Frames) -> Result<Vec<Folds<'f, F>>> {
        let from_start = matches!(
            self.window.start,
            WindowBoundary::UnboundedPreceding | WindowBoundary::Invalid
        );
        let folds = |&(begin, end): &(usize, usize)| {
            let frames = &frames[begin..end];
            // a partition of which only some rows are there has the nodes it would have with all of them
            let missing = if F::ROUNDS && self.before > 0 {
                let widest = frames.iter().map(|frame| frame.1.saturating_sub(frame.0)).max();
                let alignment = SegmentTree::<Partition<F>>::alignment(widest.unwrap_or(0));
                (self.before % alignment as u64) as usize
            } else {
                0
            };
            let fold = Partition { fold, begin, missing };
            // from the frame before, each takes the rows it adds
            if !F::SMALL
                || (F::ROUNDS && self.before > 0)
                || self.window.exclude != WindowExclude::NoOther
                || frames.iter().any(|frame| frame.0 != begin)
                || frames.windows(2).any(|pair| pair[0].1 > pair[1].1)
            {
                return Ok(Folds::Tree(SegmentTree::new(
                    fold,
                    missing + end - begin,
                    self.threads,
                )?));
            }
            let mut grown = Vec::with_capacity(frames.len());
            // Where that rounds, it goes by what the frames are of, not by how many rows there happen to be: frames that
            // move are put together as the tree does.
            if F::ROUNDS && !from_start && end - begin >= FANOUT {
                let mut first = FirstRows::new(&fold);
                for (row, frame) in frames.iter().enumerate() {
                    check_at(begin + row)?;
                    (first.rows()..frame.1 - begin).for_each(|_| first.add());
                    grown.push(first.state());
                }
                return Ok(Folds::Grown(grown));
            }
            let (mut state, mut added) = (fold.empty(), 0);
            for (row, frame) in frames.iter().enumerate() {
                check_at(begin + row)?;
                let to = frame.1 - begin;
                (added..to).for_each(|row| fold.add(&mut state, row));
                added = to;
                grown.push(state);
            }
            Ok(Folds::Grown(grown))
        };
        self.partitions.iter().map(folds).collect()
    }

    /// The fold of the frame of `position`.
    #[inline]
    fn fold_at<F: Fold>(&self, folds: &[Folds<F>], frames: Frames, position: usize) -> F::State {
        let partition = match folds.len() {
            1 => 0,
            _ => self.partitions.partition_point(|partition| partition.1 <= position),
        };
        let begin = self.partitions[partition].0;
        let row = position - begin;
        match &folds[partition] {
            Folds::Grown(states) => states[row],
            Folds::Tree(tree) => {
                let (from, to) = frames[position];
                self.fold_of(tree, begin, row, (from - begin, to - begin))
            }
        }
    }

    /// The fold of the `frame` of a `row` of the partition from `begin` on, whose tree counts from there.
    fn fold_of<F: Fold>(
        &self,
        tree: &SegmentTree<Partition<F>>,
        begin: usize,
        row: usize,
        frame: (usize, usize),
    ) -> F::State {
        let missing = tree.fold().missing;
        let evaluate = |own: Option<usize>, (from, to): (usize, usize)| {
            tree.evaluate(own.map(|own| missing + own), (missing + from, missing + to))
        };
        let exclude = self.window.exclude;
        if exclude == WindowExclude::NoOther || frame.0 >= frame.1 {
            return evaluate(None, frame);
        }
        // C++ folds what is left of the part left out and what is right of it apart
        let (from, to) = match exclude {
            WindowExclude::CurrentRow => (row, row + 1),
            _ => {
                let (from, to) = self.peers.at(begin + row);
                (from - begin, to - begin)
            }
        };
        let cut = |at: usize| at.clamp(frame.0, frame.1);
        let own = (exclude == WindowExclude::Ties && (frame.0..frame.1).contains(&row)).then_some(row);
        let mut state = evaluate(None, (frame.0, cut(from)));
        tree.fold().combine(&mut state, &evaluate(own, (cut(to), frame.1)));
        state
    }

    /// An aggregate whose state is a fold.
    fn indexed_fold<F: Fold>(
        &self,
        fold: F,
        frames: Frames,
        state_of: impl Fn(usize, F::State) -> Result<AggregateState> + Sync,
    ) -> Result<Option<Pieces>> {
        let folds = self.folds(&fold, frames)?;
        self.states(|position| state_of(position, self.fold_at(&folds, frames, position)))
            .map(Some)
    }

    /// The order of the positions by the ORDER BY among the arguments.
    fn argument_order(&self) -> Option<impl Fn(usize, usize) -> Ordering + Sync> {
        self.arg_keys
            .as_ref()
            .map(|keys| |a: usize, b: usize| keys[a].cmp(&keys[b]))
    }

    /// The input at one of the usable positions of each frame: the one `nth` says, given the position and how many
    /// there are, in the order of the arguments' ORDER BY or else in that of the window.
    fn indexed_places(
        &self,
        frames: Frames,
        usable: &Usable,
        nth: impl Fn(usize, usize) -> Option<usize> + Sync,
    ) -> Result<Pieces> {
        let ranked = match self.argument_order() {
            Some(compare) => Some(Ranked::of_usable(usable, compare, self.threads)?),
            None => None,
        };
        let input = self.input.as_ref().expect("the values come from an argument");
        self.gathered(input, |position| {
            let parts = self.sub_frames(frames[position], position);
            let count = usable.count(&parts);
            let found = nth(position, count)
                .filter(|&nth| nth < count)
                .and_then(|nth| match &ranked {
                    Some(ranked) => {
                        let place = ranked.index.nth(&places(usable, &parts), nth);
                        Some(ranked.order[place] as usize)
                    }
                    None => usable.nth(&parts, nth),
                });
            Ok(found.map_or(NONE, |position| position as u32))
        })
    }

    /// `first_value`, `last_value` and `nth_value`.
    fn indexed_values(&self, frames: Frames) -> Result<Pieces> {
        let window = self.window;
        let usable = self.usable(window.ignore_nulls);
        self.indexed_places(frames, &usable, |position, count| match window.function {
            WindowFunction::FirstValue => Some(0),
            WindowFunction::LastValue => count.checked_sub(1),
            _ => {
                let n = self.children[1][position].as_i128()?;
                usize::try_from(n).ok()?.checked_sub(1)
            }
        })
    }

    /// The ranks with an ORDER BY among their arguments, [`Evaluation::ranking_in_frame`].
    fn indexed_ranks(&self, frames: Frames) -> Result<Pieces> {
        use WindowFunction::*;
        let compare = self.argument_order().expect("checked by the caller");
        let usable = self.usable(false);
        // a row has a rank in its frame though FILTER leaves it out
        let count = self.rows.len();
        let ranked = Ranked::new((0..count as u32).collect(), &usable, &compare, self.threads)?;
        // by position: its place in the order, and where those equal to it start and end there
        let mut own = vec![(0u32, 0u32, 0u32); count];
        let mut from = 0;
        while from < count {
            let first = ranked.order[from] as usize;
            let equal = ranked.order[from..]
                .iter()
                .take_while(|&&position| compare(first, position as usize).is_eq())
                .count();
            for place in from..from + equal {
                own[ranked.order[place] as usize] = (place as u32, from as u32, (from + equal) as u32);
            }
            from += equal;
        }
        self.filled(|column, index, position| {
            let parts = places(&usable, &self.sub_frames(frames[position], position));
            let rows: usize = parts.iter().map(|(from, to)| to - from).sum();
            let (place, equal_from, equal_to) = own[position];
            let below = |place: u32| ranked.index.count_below(&parts, place as usize);
            match self.window.function {
                RowNumber => column.data_mut::<i64>()[index] = below(place) as i64 + 1,
                Rank => column.data_mut::<i64>()[index] = below(equal_from) as i64 + 1,
                PercentRank => {
                    column.data_mut::<f64>()[index] = if rows > 1 {
                        below(equal_from) as f64 / (rows - 1) as f64
                    } else {
                        0.0
                    };
                }
                CumeDist => {
                    column.data_mut::<f64>()[index] = if rows > 0 {
                        below(equal_to) as f64 / rows as f64
                    } else {
                        0.0
                    };
                }
                _ if rows == 0 => column.set_null(index, true),
                _ => {
                    let bucket = ntile(&self.children[0][position], rows, below(place).min(rows - 1))?;
                    column.set_value(index, &bucket)?;
                }
            }
            Ok(())
        })
    }

    /// `median`, `quantile_cont` and `quantile_disc`.
    fn indexed_quantile(&self, kind: holistic::Holistic, frames: Frames) -> Result<Option<Pieces>> {
        let input = self.input.as_ref().expect("checked by the caller");
        let ty = &self.window.return_type;
        let Some(quantile) = Quantile::new(kind, input.get_value(0), ty)? else {
            return Ok(None);
        };
        // the arguments of more than one come as a STRUCT of them
        let mut values = input.clone();
        let mut mask = self.usable_mask(true);
        let count = mask.len();
        if kind != holistic::Holistic::Median && input.logical_type().id() == LogicalTypeId::Struct {
            values = input.struct_children()[0].clone();
            values.flatten(count);
            let validity = values.validity();
            for (position, usable) in mask.iter_mut().enumerate() {
                *usable &= validity.is_valid(position);
            }
        }
        let usable = Usable::new(count, |position| mask[position]);
        let ranked = with_order!(
            values,
            crate::function::aggregates::value_key_buffer(&values, count)?,
            compare => Ranked::of_usable(&usable, compare, self.threads)?
        );
        let rows_of = |position: usize| self.usable_rows(frames, &usable, position);
        let at = |parts: &SubFrames, nth: usize| ranked.order[ranked.index.nth(parts, nth)] as usize;
        if quantile.is_discrete() && values.logical_type() == ty {
            return self
                .gathered(&values, |position| {
                    let (parts, rows) = rows_of(position);
                    if rows == 0 {
                        return Ok(NONE);
                    }
                    Ok(at(&parts, quantile.place(rows)?) as u32)
                })
                .map(Some);
        }
        if quantile.is_double(ty) {
            macro_rules! doubles {
                ($number:expr) => {{
                    return self
                        .filled(|column, index, position| {
                            let (parts, rows) = rows_of(position);
                            if rows == 0 {
                                column.set_null(index, true);
                            } else {
                                column.data_mut::<f64>()[index] = quantile.double(rows, |nth| $number(at(&parts, nth)));
                            }
                            Ok(())
                        })
                        .map(Some);
                }};
            }
            match values.logical_type().id() {
                LogicalTypeId::Double => {
                    let data = values.data::<f64>();
                    doubles!(|position: usize| data[position])
                }
                _ if values.logical_type().is_integral() => {
                    with_integers!(values, data => doubles!(|position: usize| data[position] as f64), ())
                }
                _ => {}
            }
        }
        // lists of quantiles, and types with an interpolation of their own: a value or two per result
        self.filled(|column, index, position| {
            let (parts, rows) = rows_of(position);
            if rows == 0 {
                column.set_null(index, true);
                return Ok(());
            }
            let result = quantile.value(rows, ty, |nth| values.get_value(at(&parts, nth)))?;
            column.set_value(index, &result)
        })
        .map(Some)
    }

    /// `mad` of numbers.
    fn indexed_mad(&self, frames: Frames) -> Result<Option<Pieces>> {
        let input = self.input.as_ref().expect("checked by the caller");
        let ty = input.logical_type();
        if self.window.return_type != LogicalType::DOUBLE || !(ty.is_integral() || *ty == LogicalType::DOUBLE) {
            return Ok(None);
        }
        let mask = self.usable_mask(true);
        let numbers: Vec<f64> = if *ty == LogicalType::DOUBLE {
            input.data::<f64>().to_vec()
        } else {
            with_integers!(input, data => data.iter().map(|&v| v as f64).collect(), return Ok(None))
        };
        if numbers.iter().zip(&mask).any(|(v, &usable)| usable && !v.is_finite()) {
            return Ok(None);
        }
        let usable = Usable::new(mask.len(), |position| mask[position]);
        let ranked = Ranked::of_usable(&usable, |a, b| numbers[a].total_cmp(&numbers[b]), self.threads)?;
        self.filled(|column, index, position| {
            let (parts, rows) = self.usable_rows(frames, &usable, position);
            if rows == 0 {
                column.set_null(index, true);
            } else {
                let number = |nth| numbers[ranked.order[ranked.index.nth(&parts, nth)] as usize];
                column.data_mut::<f64>()[index] = mad_of(rows, number);
            }
            Ok(())
        })
        .map(Some)
    }

    /// The places of the usable positions of the frame of `position`, and how many they are.
    #[inline]
    fn usable_rows(&self, frames: Frames, usable: &Usable, position: usize) -> (SubFrames, usize) {
        let parts = places(usable, &self.sub_frames(frames[position], position));
        let rows = parts.iter().map(|(from, to)| to - from).sum();
        (parts, rows)
    }
}
