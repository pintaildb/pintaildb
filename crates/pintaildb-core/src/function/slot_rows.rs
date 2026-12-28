//! The states of several aggregates by slot, side by side: a row of 64-bit words for each slot, with the rows the slot
//! had first and then the state of every aggregate, as the row layout of `TupleDataCollection` has them. With many
//! slots nearly every row of the input is a cache miss for each place its states are in, so one place is as fast for
//! five aggregates as for one, where a [`StateList`] each is five misses.
//!
//! The states are kept so that zero is a group before its first value, and a value that isn't there (NULL) changes
//! nothing as zero: sums as they are, a least value as the complement of its key, of which the greatest is kept. What
//! tells a NULL from a value are the rows less the NULLs, whose word an aggregate gets with its first NULL.

use super::aggregates::{AggregateFunction, AggregateKind, DoubleSum, ExtremeOf, IntegerSum, StateList, ValueList};
use super::exact_sum::ExactSum;
use pintaildb_common::types::{Interval, LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{SelectionVector, SharedStr, SharedStrs, Vector};

/// How many rows go into all their states before the next ones: few enough that what the first aggregate brought into
/// the cache is still there for the last.
const BLOCK: usize = 512;

/// The order key of a signed value has its sign bit flipped, so that the negative ones come first.
const SIGN: u64 = 1 << 63;

/// The state of one aggregate in a row.
#[derive(Debug, Clone)]
struct Cell {
    kind: CellKind,
    /// its first word
    at: usize,
    /// the word that counts the rows without a value for it
    nulls: Option<usize>,
    /// an aggregate before it with the same state, as an `avg` of the column of a `sum` has: its words are those of
    /// that one, which alone gets values
    same: Option<usize>,
    /// the first aggregate with a value from the same column: its words are the values of this one too, but for `flip`
    root: Option<usize>,
    /// the bits in which a value for it is another than the word its `root` has; a NULL is zero in both
    flip: u64,
    /// which of the words of a row of a [`RowBlock`] is for it, the first of two ([`CellKind::value_words`])
    column: usize,
}

impl Cell {
    /// The states of aggregates of the kinds and inputs `kinds` from word `stride` on, and the words of a slot then.
    /// Those of an equal input are given the same values, if these are kept alike; `None` is an input of its own.
    fn side_by_side<I: PartialEq>(kinds: Vec<(CellKind, Option<I>)>, mut stride: usize) -> (Vec<Cell>, usize) {
        let mut cells: Vec<Cell> = Vec::with_capacity(kinds.len());
        let mut columns = 0;
        for (i, (kind, input)) in kinds.iter().enumerate() {
            let mut of_input = (0..i).filter(|&before| {
                let (other, of_other) = &kinds[before];
                *kind != CellKind::Count
                    && *other != CellKind::Count
                    && kind.is_real() == other.is_real()
                    && input.is_some()
                    && input == of_other
            });
            let root = of_input.clone().next();
            let same = of_input.find(|&before| kinds[before].0 == *kind);
            let cell = Cell {
                kind: kind.clone(),
                at: same.map_or(stride, |same| cells[same].at),
                nulls: None,
                same,
                root,
                flip: root.map_or(0, |root| kind.flip() ^ kinds[root].0.flip()),
                column: root.map_or(columns, |root| cells[root].column),
            };
            stride += if same.is_none() { kind.words() } else { 0 };
            columns += if cell.has_column() { kind.value_words() } else { 0 };
            cells.push(cell);
        }
        (cells, stride)
    }

    /// Whether the rows of a [`RowBlock`] have a value for it that no aggregate before it has.
    fn has_column(&self) -> bool {
        self.kind != CellKind::Count && self.root.is_none()
    }
}

/// What an aggregate of [`SlotRows`] is, the type of its argument, and the column of the input that this is, if it is
/// one as it comes: aggregates of the same column are given the same values.
pub(crate) type SlotAggregate<'a> = (&'a AggregateFunction, Option<&'a LogicalType>, Option<usize>);

#[derive(Debug, Clone, PartialEq)]
enum CellKind {
    /// a count: the rows less the NULLs, and no word of its own
    Count,
    /// a sum in 64 bits
    Narrow,
    /// a sum of 64-bit values in 128 bits, the low word first
    Wide,
    /// an [`ExactSum`]
    Double,
    /// the greatest key, of a `min` the greatest complement of one
    Extreme(ExtremeOf),
    /// the greatest [`word_of_double`] of a FLOAT or DOUBLE, as `Extreme`
    Real(ExtremeOf),
    /// 1 for true, as `Extreme`
    Boolean(ExtremeOf),
    /// the [`words_of_interval`] that are longest, as `Extreme`
    Interval(ExtremeOf),
}

impl CellKind {
    fn words(&self) -> usize {
        match self {
            Self::Count => 0,
            Self::Narrow | Self::Extreme(_) | Self::Real(_) | Self::Boolean(_) => 1,
            Self::Wide | Self::Interval(_) => 2,
            Self::Double => 4,
        }
    }

    /// How many words a value of a row is.
    fn value_words(&self) -> usize {
        match self {
            Self::Count => 0,
            Self::Interval(_) => 2,
            _ => 1,
        }
    }

    /// Whether the word of a value is that of a number as it orders, which is not the one a sum of the same column adds.
    fn is_real(&self) -> bool {
        matches!(self, Self::Real(_))
    }

    /// The bits in which each word of a value is another than that of the value as it is.
    fn flip(&self) -> u64 {
        match self {
            Self::Extreme(of) => {
                let sign = if is_signed(&of.ty) == Some(true) { SIGN } else { 0 };
                // a least value is the greatest complement
                if of.least { !sign } else { sign }
            }
            Self::Real(of) | Self::Boolean(of) | Self::Interval(of) if of.least => u64::MAX,
            _ => 0,
        }
    }

    /// How `function` keeps its states here, whose list is of the kind of `states`; `None` if it can't.
    fn of(function: &AggregateFunction, argument: Option<&LogicalType>, states: &StateList) -> Option<Self> {
        use AggregateKind::*;
        if function.user.is_some() {
            return None;
        }
        let integer = argument.is_some_and(|ty| {
            matches!(
                ty.physical_type(),
                PhysicalType::Int8 | PhysicalType::Int16 | PhysicalType::Int32 | PhysicalType::Int64
            )
        });
        match (states, function.kind) {
            (StateList::Counts(_), CountStar | Count) => Some(Self::Count),
            (StateList::NarrowSums(_), SumInteger | SumDecimal | AvgInteger | AvgDecimal | SumNoOverflow)
                if integer =>
            {
                Some(Self::Narrow)
            }
            (StateList::IntegerSums(_), SumInteger | SumDecimal | AvgInteger | AvgDecimal) if integer => {
                Some(Self::Wide)
            }
            (StateList::DoubleSums(_), SumDouble | AvgDouble)
                if argument.is_some_and(|ty| ty.physical_type() == PhysicalType::Double) =>
            {
                Some(Self::Double)
            }
            (StateList::Extremes(_, of), _) if is_signed(&of.ty).is_some() => Some(Self::Extreme(of.clone())),
            (StateList::Values(ValueList::Floats(_) | ValueList::Doubles(_), of), _) => Some(Self::Real(of.clone())),
            (StateList::Values(ValueList::Booleans(_), of), _) => Some(Self::Boolean(of.clone())),
            (StateList::Values(ValueList::Intervals(_), of), _) => Some(Self::Interval(of.clone())),
            _ => None,
        }
    }
}

/// A number as a word that orders as it does, a NaN, of which there is one, as the greatest. No number has the word zero
/// or its complement, and those of -0.0 and 0.0 follow each other.
#[inline]
fn word_of_double(value: f64) -> u64 {
    let bits = if value.is_nan() { f64::NAN } else { value }.to_bits();
    if bits & SIGN == 0 { bits | SIGN } else { !bits }
}

fn double_of_word(word: u64) -> f64 {
    f64::from_bits(if word & SIGN == 0 { !word } else { word ^ SIGN })
}

/// The word of a number as it compares: that of -0.0 and 0.0, which are equal, is the same. They are the two in the
/// middle, also as complements.
#[inline]
fn compared(word: u64) -> u64 {
    word + u64::from(word == !SIGN)
}

/// The first word of an interval has its months and days, the second its microseconds, each from its least value on, so
/// that zeros are the shortest interval of all, and the complements of the words are shorter the longer it is.
#[inline]
fn words_of_interval(value: Interval) -> [u64; 2] {
    let from_least = |value: i32| u64::from(value as u32 ^ 1 << 31);
    [
        from_least(value.months) << 32 | from_least(value.days),
        value.micros as u64 ^ SIGN,
    ]
}

fn interval_of_words([first, second]: [u64; 2]) -> Interval {
    let value = |word: u64| (word as u32 ^ 1 << 31) as i32;
    Interval::new(value(first >> 32), value(first), (second ^ SIGN) as i64)
}

/// How long the interval of the words is, from that of zeros on ([`Interval::total_micros`]).
#[inline]
fn interval_length([first, second]: [u64; 2]) -> u128 {
    let days = (first >> 32) * Interval::DAYS_PER_MONTH as u64 + u64::from(first as u32);
    u128::from(days) * Interval::MICROS_PER_DAY as u128 + u128::from(second)
}

/// The words of `value` into `most` if it is longer.
#[inline]
fn keep_longer(most: &mut [u64], value: [u64; 2]) {
    if interval_length(value) > interval_length([most[0], most[1]]) {
        most.copy_from_slice(&value);
    }
}

/// `value` into `most` if it is a greater number.
#[inline]
fn keep_greater(most: &mut u64, value: u64) {
    if compared(value) > compared(*most) {
        *most = value;
    }
}

/// Whether the integers values of `ty` are stored as have a sign; `None` for those of more than 64 bits, and others.
pub(super) fn is_signed(ty: &LogicalType) -> Option<bool> {
    use PhysicalType::*;
    match ty.physical_type() {
        Int8 | Int16 | Int32 | Int64 => Some(true),
        UInt8 | UInt16 | UInt32 | UInt64 => Some(false),
        _ => None,
    }
}

/// The word of a least or greatest value from its key in a [`StateList::Extremes`], for many of them: what their type
/// is, is asked once.
pub(super) fn words_of_keys(of: &ExtremeOf) -> impl Fn(u128) -> u64 + Copy + use<> {
    let signed = is_signed(&of.ty) == Some(true);
    let flip = if of.least { u64::MAX } else { 0 };
    move |key| match signed {
        true => (key ^ (1 << 127)) as u64 ^ SIGN ^ flip,
        false => key as u64 ^ flip,
    }
}

/// The key of such a word, back.
pub(super) fn keys_of_words(of: &ExtremeOf) -> impl Fn(u64) -> u128 + Copy + use<> {
    let signed = is_signed(&of.ty) == Some(true);
    let flip = if of.least { u64::MAX } else { 0 };
    move |word| match signed {
        true => ((word ^ flip ^ SIGN) as i64 as i128 as u128) ^ (1 << 127),
        false => u128::from(word ^ flip),
    }
}

/// The values of a chunk for one aggregate, as words, and which rows have none.
#[derive(Debug, Default)]
struct Values {
    words: Vec<u64>,
    /// the second words, of values of two
    second: Vec<u64>,
    /// 1 for a row without a value, else 0; empty if every row has one
    nulls: Vec<u64>,
}

impl Values {
    /// Those of the first `count` rows of `input`; false if it isn't of a type `kind` reads.
    fn read(&mut self, kind: &CellKind, input: Option<&Vector>, count: usize) -> bool {
        self.words.clear();
        self.second.clear();
        self.nulls.clear();
        let Some(input) = input else {
            return *kind == CellKind::Count;
        };
        let unified = input.to_unified(count);
        let plain = matches!(unified.sel, SelectionVector::Identity);
        let all_valid = unified.validity.all_valid();
        if !all_valid {
            let valid = |row: usize| unified.validity.is_valid(unified.sel.get(row));
            self.nulls.extend((0..count).map(|row| u64::from(!valid(row))));
            if self.nulls.iter().all(|&null| null == 0) {
                self.nulls.clear();
            }
        }
        macro_rules! read {
            ($t:ty, $word:expr) => {{
                let data = unified.data::<$t>();
                let word = $word;
                if plain {
                    self.words.extend(data[..count].iter().map(|&value| word(value)));
                } else {
                    self.words
                        .extend((0..count).map(|row| word(data[unified.sel.get(row)])));
                }
            }};
        }
        match kind {
            CellKind::Count => {}
            CellKind::Narrow | CellKind::Wide => match input.physical_type() {
                PhysicalType::Int8 => read!(i8, |value: i8| value as i64 as u64),
                PhysicalType::Int16 => read!(i16, |value: i16| value as i64 as u64),
                PhysicalType::Int32 => read!(i32, |value: i32| value as i64 as u64),
                PhysicalType::Int64 => read!(i64, |value: i64| value as u64),
                _ => return false,
            },
            CellKind::Double => match input.physical_type() {
                PhysicalType::Double => read!(f64, f64::to_bits),
                _ => return false,
            },
            CellKind::Extreme(of) => {
                if input.physical_type() != of.ty.physical_type() {
                    return false;
                }
                // a least value is the greatest complement
                let flip = if of.least { u64::MAX } else { 0 };
                let signed = flip ^ SIGN;
                match input.physical_type() {
                    PhysicalType::Int8 => read!(i8, |value: i8| value as i64 as u64 ^ signed),
                    PhysicalType::Int16 => read!(i16, |value: i16| value as i64 as u64 ^ signed),
                    PhysicalType::Int32 => read!(i32, |value: i32| value as i64 as u64 ^ signed),
                    PhysicalType::Int64 => read!(i64, |value: i64| value as u64 ^ signed),
                    PhysicalType::UInt8 => read!(u8, |value: u8| u64::from(value) ^ flip),
                    PhysicalType::UInt16 => read!(u16, |value: u16| u64::from(value) ^ flip),
                    PhysicalType::UInt32 => read!(u32, |value: u32| u64::from(value) ^ flip),
                    PhysicalType::UInt64 => read!(u64, |value: u64| value ^ flip),
                    _ => return false,
                }
            }
            CellKind::Real(_) => {
                let flip = kind.flip();
                match input.physical_type() {
                    PhysicalType::Float => read!(f32, |value: f32| word_of_double(f64::from(value)) ^ flip),
                    PhysicalType::Double => read!(f64, |value: f64| word_of_double(value) ^ flip),
                    _ => return false,
                }
            }
            CellKind::Boolean(_) => {
                let flip = kind.flip();
                match input.physical_type() {
                    PhysicalType::Bool => read!(bool, |value: bool| u64::from(value) ^ flip),
                    _ => return false,
                }
            }
            CellKind::Interval(_) => {
                if input.physical_type() != PhysicalType::Interval {
                    return false;
                }
                let flip = kind.flip();
                read!(Interval, |value: Interval| words_of_interval(value)[0] ^ flip);
                let data = unified.data::<Interval>();
                let second = |index: usize| words_of_interval(data[index])[1] ^ flip;
                self.second.extend((0..count).map(|row| second(unified.sel.get(row))));
            }
        }
        // what a NULL has for a value is no value: zero changes nothing
        for words in [&mut self.words, &mut self.second] {
            for (word, null) in words.iter_mut().zip(&self.nulls) {
                *word &= null.wrapping_sub(1);
            }
        }
        true
    }
}

/// See the module.
#[derive(Debug)]
pub(crate) struct SlotRows {
    /// `stride` words a slot, the rows it had first, then its key where the slots are those of a [`KeyTable`]
    words: Vec<u64>,
    stride: usize,
    cells: Vec<Cell>,
    /// kept from chunk to chunk, by aggregate
    values: Vec<Values>,
}

impl SlotRows {
    /// States for `slots` slots of the aggregates `functions`, of arguments of the types given, whose lists are of the
    /// kinds of `states`; `None` if one of them can't be kept here.
    pub fn new<'a>(
        functions: impl Iterator<Item = SlotAggregate<'a>>,
        states: &[StateList],
        slots: usize,
    ) -> Option<Self> {
        Self::with_keys(functions, states, slots, 0)
    }

    /// How many bytes a slot of [`Self::new`] takes.
    pub fn slot_bytes<'a>(functions: impl Iterator<Item = SlotAggregate<'a>>, states: &[StateList]) -> Option<usize> {
        Some(Self::new(functions, states, 0)?.stride * std::mem::size_of::<u64>())
    }

    /// [`Self::new`] with room for a key of `keys` words in each slot.
    fn with_keys<'a>(
        functions: impl Iterator<Item = SlotAggregate<'a>>,
        states: &[StateList],
        slots: usize,
        keys: usize,
    ) -> Option<Self> {
        let mut kinds = Vec::with_capacity(states.len());
        for ((function, argument, input), states) in functions.zip(states) {
            kinds.push((CellKind::of(function, argument, states)?, input.zip(argument)));
        }
        let (cells, stride) = Cell::side_by_side(kinds, 1 + keys);
        Some(Self {
            words: vec![0; slots * stride],
            stride,
            values: cells.iter().map(|_| Values::default()).collect(),
            cells,
        })
    }

    pub fn slots(&self) -> usize {
        self.words.len() / self.stride
    }

    /// Whether a slot had a row.
    pub fn has_rows(&self, slot: usize) -> bool {
        self.words[slot * self.stride] > 0
    }

    /// By aggregate, whether it has a word for its NULLs.
    pub fn nullable(&self) -> impl Iterator<Item = bool> {
        self.cells.iter().map(|cell| cell.nulls.is_some())
    }

    /// Gives the aggregates of `nullable` that have no word for their NULLs one.
    pub fn make_nullable(&mut self, nullable: &[bool]) {
        let before = self.stride;
        debug_assert_eq!(nullable.len(), self.cells.len());
        for (i, &nullable) in nullable.iter().enumerate() {
            if let Some(same) = self.cells[i].same {
                self.cells[i].nulls = self.cells[same].nulls;
            } else if nullable && self.cells[i].nulls.is_none() {
                self.cells[i].nulls = Some(self.stride);
                self.stride += 1;
            }
        }
        if self.stride > before {
            let mut words = vec![0; self.words.len() / before * self.stride];
            for (to, from) in words.chunks_exact_mut(self.stride).zip(self.words.chunks_exact(before)) {
                to[..before].copy_from_slice(from);
            }
            self.words = words;
        }
    }

    /// Adds a row to the slot of each of `ids`, with the values of `inputs` by aggregate. False, with nothing done, for
    /// an input of another type than its aggregate was bound to.
    pub fn add<'a>(&mut self, ids: &[u32], inputs: impl Iterator<Item = Option<&'a Vector>>) -> bool {
        let mut all = std::mem::take(&mut self.values);
        let read = all
            .iter_mut()
            .zip(&self.cells)
            .zip(inputs)
            .all(|((values, cell), input)| cell.same.is_some() || values.read(&cell.kind, input, ids.len()));
        if read {
            if all.iter().any(|values| !values.nulls.is_empty()) {
                let nullable: Vec<bool> = all.iter().map(|values| !values.nulls.is_empty()).collect();
                self.make_nullable(&nullable);
            }
            for (block, ids) in ids.chunks(BLOCK).enumerate() {
                self.add_block(ids, block * BLOCK, &all);
            }
        }
        self.values = all;
        read
    }

    /// [`Self::add`] of the rows from `start`, whose slots are `ids`.
    fn add_block(&mut self, ids: &[u32], start: usize, values: &[Values]) {
        let stride = self.stride;
        let words = self.words.as_mut_slice();
        for &id in ids {
            words[id as usize * stride] += 1;
        }
        for (cell, values) in self.cells.iter().zip(values) {
            if cell.same.is_some() {
                continue;
            }
            if let Some(at) = cell.nulls
                && !values.nulls.is_empty()
            {
                for (&id, null) in ids.iter().zip(&values.nulls[start..start + ids.len()]) {
                    words[id as usize * stride + at] += null;
                }
            }
            if cell.kind == CellKind::Count {
                continue;
            }
            let rows = ids.iter().copied();
            let of_rows = start..start + ids.len();
            if matches!(cell.kind, CellKind::Interval(_)) {
                let pairs = values.words[of_rows.clone()].iter().zip(&values.second[of_rows]);
                add_intervals(words, stride, cell.at, rows.zip(pairs.map(|(&a, &b)| [a, b])));
                continue;
            }
            add_values(words, stride, cell, rows.zip(values.words[of_rows].iter().copied()));
        }
    }

    /// Whether states of the kinds of `lists`, one for each aggregate, can go into slots ([`Self::absorb`]).
    pub fn takes(&self, lists: &[StateList]) -> bool {
        self.cells.iter().zip(lists).all(|(cell, list)| {
            matches!(
                (&cell.kind, list),
                (CellKind::Count, StateList::Counts(_))
                    | (CellKind::Narrow, StateList::NarrowSums(_))
                    | (CellKind::Wide, StateList::IntegerSums(_))
                    | (CellKind::Double, StateList::DoubleSums(_))
                    | (CellKind::Extreme(_), StateList::Extremes(..))
                    | (
                        CellKind::Real(_),
                        StateList::Values(ValueList::Floats(_) | ValueList::Doubles(_), _)
                    )
                    | (CellKind::Boolean(_), StateList::Values(ValueList::Booleans(_), _))
                    | (CellKind::Interval(_), StateList::Values(ValueList::Intervals(_), _))
            )
        })
    }

    /// Puts the states of groups that were looked up into slots, each of `targets` a slot and the place of its group
    /// in `lists`, one for each aggregate. False, with nothing done, for lists of other kinds than those they were in.
    pub fn absorb(&mut self, targets: &[(u32, u32)], lists: &[StateList]) -> bool {
        if !self.takes(lists) {
            return false;
        }
        // the values the state of group `i` is of, where it counts them
        let counted = |list: &StateList, i: usize| match list {
            StateList::Counts(counts) => Some(counts[i] as u64),
            StateList::NarrowSums(sums) => Some(sums[i].count),
            StateList::IntegerSums(sums) => Some(sums[i].count),
            StateList::DoubleSums(sums) => Some(sums[i].count),
            _ => None,
        };
        // the rows of a group are the most values an aggregate had of it: no more is known where all have NULLs, and
        // only what a count lacks of the rows matters
        let rows_of = |i: usize| {
            let most = lists.iter().filter_map(|list| counted(list, i)).max();
            most.unwrap_or(1).max(1)
        };
        let missing = |list: &StateList, i: usize, rows: u64| match list {
            StateList::Extremes(keys, _) if keys[i].is_some() => 0,
            StateList::Values(ValueList::Floats(values), _) if values[i].is_some() => 0,
            StateList::Values(ValueList::Doubles(values), _) if values[i].is_some() => 0,
            StateList::Values(ValueList::Booleans(values), _) if values[i].is_some() => 0,
            StateList::Values(ValueList::Intervals(values), _) if values[i].is_some() => 0,
            list => rows - counted(list, i).unwrap_or(0),
        };
        let mut nullable = vec![false; lists.len()];
        for &(_, i) in targets {
            let rows = rows_of(i as usize);
            for (nullable, list) in nullable.iter_mut().zip(lists) {
                *nullable |= missing(list, i as usize, rows) > 0;
            }
        }
        self.make_nullable(&nullable);
        let stride = self.stride;
        for &(id, i) in targets {
            let i = i as usize;
            let rows = rows_of(i);
            let row = &mut self.words[id as usize * stride..][..stride];
            row[0] += rows;
            for (cell, list) in self.cells.iter().zip(lists) {
                if cell.same.is_some() {
                    continue;
                }
                let at = cell.at;
                match (&cell.kind, list) {
                    (CellKind::Narrow, StateList::NarrowSums(sums)) => {
                        row[at] = row[at].wrapping_add(sums[i].sum as u64);
                    }
                    (CellKind::Wide, StateList::IntegerSums(sums)) => {
                        add_wide(&mut row[at..at + 2], sums[i].sum as u128);
                    }
                    (CellKind::Double, StateList::DoubleSums(sums)) => {
                        change_sum(&mut row[at..], |sum| sum.combine(&sums[i].sum));
                    }
                    (CellKind::Extreme(of), StateList::Extremes(keys, _)) => {
                        if let Some(key) = keys[i] {
                            row[at] = row[at].max(words_of_keys(of)(key));
                        }
                    }
                    (CellKind::Real(_), StateList::Values(ValueList::Floats(values), _)) => {
                        if let Some(value) = values[i] {
                            keep_greater(&mut row[at], word_of_double(f64::from(value)) ^ cell.kind.flip());
                        }
                    }
                    (CellKind::Real(_), StateList::Values(ValueList::Doubles(values), _)) => {
                        if let Some(value) = values[i] {
                            keep_greater(&mut row[at], word_of_double(value) ^ cell.kind.flip());
                        }
                    }
                    (CellKind::Boolean(_), StateList::Values(ValueList::Booleans(values), _)) => {
                        if let Some(value) = values[i] {
                            row[at] = row[at].max(u64::from(value) ^ cell.kind.flip());
                        }
                    }
                    (CellKind::Interval(_), StateList::Values(ValueList::Intervals(values), _)) => {
                        if let Some(value) = values[i] {
                            let words = words_of_interval(value).map(|word| word ^ cell.kind.flip());
                            keep_longer(&mut row[at..at + 2], words);
                        }
                    }
                    _ => {}
                }
                if let Some(nulls) = cell.nulls {
                    row[nulls] += missing(list, i, rows);
                }
            }
        }
        true
    }

    /// The slot of `key` in a [`KeyTable`], which is the first free one for a key it has not, counted in `groups` and
    /// marked as taken by its key: a free slot has no rows, and zeros for a key, which a key of zeros finds too.
    #[inline(always)]
    fn find<const K: usize>(&mut self, key: &[u64; K], groups: &mut usize) -> usize {
        let last = self.words.len() / self.stride - 1;
        let mut slot = hash_key(key.iter().copied()) as usize >> 8 & last;
        loop {
            let row = &mut self.words[slot * self.stride..][..1 + K];
            if row[0] == 0 {
                row[1..].copy_from_slice(key);
                *groups += 1;
                return slot;
            }
            if row[1..] == key[..] {
                return slot;
            }
            slot = (slot + 1) & last;
        }
    }

    /// The slots `range` of `parts`, put together: those of all threads, which have words for the NULLs of the same
    /// aggregates ([`Self::make_nullable`]), in any order.
    pub fn merged(parts: &[SlotRows], range: std::ops::Range<usize>) -> SlotRows {
        let first = &parts[0];
        let stride = first.stride;
        let mut merged = SlotRows {
            words: first.words[range.start * stride..range.end * stride].to_vec(),
            stride,
            cells: first.cells.clone(),
            values: Vec::new(),
        };
        for part in &parts[1..] {
            debug_assert_eq!(part.stride, stride);
            // the words of the NULLs may have come in another order
            let nulls: Vec<(usize, usize)> = merged
                .cells
                .iter()
                .zip(&part.cells)
                .filter(|(cell, _)| cell.same.is_none())
                .filter_map(|(to, from)| to.nulls.zip(from.nulls))
                .collect();
            let words = &part.words[range.start * stride..range.end * stride];
            for (to, from) in merged.words.chunks_exact_mut(stride).zip(words.chunks_exact(stride)) {
                if from[0] == 0 {
                    continue;
                }
                to[0] += from[0];
                add_states(to, from, &first.cells);
                for &(to_at, from_at) in &nulls {
                    to[to_at] += from[from_at];
                }
            }
        }
        merged
    }

    /// The states of `slots`, a list for each aggregate.
    pub fn lists(&self, slots: &[u32]) -> Vec<StateList> {
        let row = |slot: u32| &self.words[slot as usize * self.stride..][..self.stride];
        self.cells
            .iter()
            .map(|cell| {
                let at = cell.at;
                let count = |row: &[u64]| row[0] - cell.nulls.map_or(0, |nulls| row[nulls]);
                let rows = slots.iter().map(|&slot| row(slot));
                match &cell.kind {
                    CellKind::Count => StateList::Counts(rows.map(|row| count(row) as i64).collect()),
                    CellKind::Narrow => StateList::NarrowSums(
                        rows.map(|row| IntegerSum {
                            sum: row[at] as i64,
                            count: count(row),
                        })
                        .collect(),
                    ),
                    CellKind::Wide => StateList::IntegerSums(
                        rows.map(|row| IntegerSum {
                            sum: wide(&row[at..at + 2]) as i128,
                            count: count(row),
                        })
                        .collect(),
                    ),
                    CellKind::Double => StateList::DoubleSums(
                        rows.map(|row| DoubleSum {
                            sum: sum_of(&row[at..]),
                            count: count(row),
                        })
                        .collect(),
                    ),
                    CellKind::Extreme(of) => {
                        let key = keys_of_words(of);
                        let keys = rows.map(|row| (count(row) > 0).then(|| key(row[at])));
                        StateList::Extremes(keys.collect(), of.clone())
                    }
                    CellKind::Real(of) => {
                        let flip = cell.kind.flip();
                        let values = rows.map(|row| (count(row) > 0).then(|| double_of_word(row[at] ^ flip)));
                        let list = match of.ty.physical_type() {
                            PhysicalType::Float => {
                                ValueList::Floats(values.map(|value| value.map(|value| value as f32)).collect())
                            }
                            _ => ValueList::Doubles(values.collect()),
                        };
                        StateList::Values(list, of.clone())
                    }
                    CellKind::Boolean(of) => {
                        let flip = cell.kind.flip();
                        let values = rows.map(|row| (count(row) > 0).then(|| row[at] ^ flip == 1));
                        StateList::Values(ValueList::Booleans(values.collect()), of.clone())
                    }
                    CellKind::Interval(of) => {
                        let flip = cell.kind.flip();
                        let value = |row: &[u64]| interval_of_words([row[at] ^ flip, row[at + 1] ^ flip]);
                        let values = rows.map(|row| (count(row) > 0).then(|| value(row)));
                        StateList::Values(ValueList::Intervals(values.collect()), of.clone())
                    }
                }
            })
            .collect()
    }
}

/// Adds the states of the slot `from` to those of `to`, but for the rows and the NULLs of each.
fn add_states(to: &mut [u64], from: &[u64], cells: &[Cell]) {
    for cell in cells.iter().filter(|cell| cell.same.is_none()) {
        let at = cell.at;
        match cell.kind {
            CellKind::Count => {}
            CellKind::Narrow => to[at] = to[at].wrapping_add(from[at]),
            CellKind::Wide => add_wide(&mut to[at..at + 2], wide(&from[at..at + 2])),
            CellKind::Double => change_sum(&mut to[at..], |sum| sum.combine(&sum_of(&from[at..]))),
            CellKind::Extreme(_) | CellKind::Boolean(_) => to[at] = to[at].max(from[at]),
            CellKind::Real(_) => keep_greater(&mut to[at], from[at]),
            CellKind::Interval(_) => keep_longer(&mut to[at..at + 2], [from[at], from[at + 1]]),
        }
    }
}

/// Adds to the state `cell` of slots their values, as words.
fn add_values(words: &mut [u64], stride: usize, cell: &Cell, rows: impl Iterator<Item = (u32, u64)>) {
    let at = cell.at;
    match cell.kind {
        CellKind::Count => {}
        CellKind::Narrow => {
            for (id, value) in rows {
                let sum = &mut words[id as usize * stride + at];
                *sum = sum.wrapping_add(value);
            }
        }
        CellKind::Wide => {
            for (id, value) in rows {
                let at = id as usize * stride + at;
                add_wide(&mut words[at..at + 2], value as i64 as i128 as u128);
            }
        }
        CellKind::Double => {
            for (id, value) in rows {
                let words = &mut words[id as usize * stride + at..];
                change_sum(words, |sum| sum.add(f64::from_bits(value)));
            }
        }
        CellKind::Extreme(_) | CellKind::Boolean(_) => {
            for (id, value) in rows {
                let most = &mut words[id as usize * stride + at];
                *most = (*most).max(value);
            }
        }
        CellKind::Real(_) => {
            for (id, value) in rows {
                keep_greater(&mut words[id as usize * stride + at], value);
            }
        }
        CellKind::Interval(_) => unreachable!("values of two words"),
    }
}

/// [`add_values`] of intervals, whose state is at `at` of a slot.
fn add_intervals(words: &mut [u64], stride: usize, at: usize, rows: impl Iterator<Item = (u32, [u64; 2])>) {
    for (id, value) in rows {
        let at = id as usize * stride + at;
        keep_longer(&mut words[at..at + 2], value);
    }
}

/// The sum of doubles whose words are the first of `words`.
#[inline(always)]
fn sum_of(words: &[u64]) -> ExactSum {
    ExactSum::from_words(*words.first_chunk().expect("the words of a sum"))
}

/// Changes the sum of doubles whose words are the first of `words`.
#[inline(always)]
fn change_sum(words: &mut [u64], change: impl FnOnce(&mut ExactSum)) {
    let words = words.first_chunk_mut().expect("the words of a sum");
    let mut sum = ExactSum::from_words(*words);
    change(&mut sum);
    *words = sum.to_words();
}

fn wide(words: &[u64]) -> u128 {
    u128::from(words[0]) | u128::from(words[1]) << 64
}

/// Adds to a sum of 128 bits, which values of 64 can't overflow.
fn add_wide(words: &mut [u64], value: u128) {
    let sum = wide(words).wrapping_add(value);
    words[0] = sum as u64;
    words[1] = (sum >> 64) as u64;
}

/// The word a NULL has in a key. A value that has it too can't be in one, which the reader of the keys finds
/// ([`read_key`]): an arbitrary one that no data is likely to have.
const NULL_KEY: u64 = 0x93c4_67e3_7db0_c7a4;

/// How many rows before its own a row's slot is asked for: a table of tens of thousands of groups is mostly not in the
/// caches, and the processor then waits for several slots at once.
const AHEAD: usize = 16;

/// The length of a NULL among texts, which no text has.
const NULL_TEXT: u64 = u32::MAX as u64;

/// How the values of a column of a key are kept as words.
#[derive(Debug, Clone, Copy, PartialEq)]
enum KeyKind {
    /// a number of up to 64 bits: a word
    Number,
    /// a text: its first 8 bytes in a word, then its length in half a word, with the next 4 bytes in the other half
    /// where it has no more, or else where its bytes start among those of all ([`text_place`]), in words of 8 bytes
    Text,
}

impl KeyKind {
    fn of(ty: &LogicalType) -> Option<Self> {
        match ty.id() {
            LogicalTypeId::Varchar | LogicalTypeId::Blob => Some(Self::Text),
            _ => (is_signed(ty).is_some() && super::aggregates::ordered_as_stored(ty)).then_some(Self::Number),
        }
    }
}

/// Whether values of `ty` can be in the key of a [`KeyTable`], as words that tell them apart as `=` does.
pub(crate) fn is_key(ty: &LogicalType) -> bool {
    KeyKind::of(ty).is_some()
}

/// What the key of a [`KeyTable`] is of. Its words are those of its columns in turn ([`KeyKind`]), after the hash of
/// all where one is a text, whose bytes are then not read again to find the slot.
#[derive(Debug, Clone)]
pub(crate) struct KeyShape {
    kinds: Vec<KeyKind>,
    /// the first word of each column
    starts: Vec<usize>,
    words: usize,
    texts: bool,
}

impl KeyShape {
    /// How many columns a key has at most.
    const MAX_COLUMNS: usize = 4;

    pub fn new(types: &[LogicalType]) -> Option<Self> {
        if types.is_empty() || types.len() > Self::MAX_COLUMNS {
            return None;
        }
        let kinds: Vec<KeyKind> = types.iter().map(KeyKind::of).collect::<Option<_>>()?;
        let texts = kinds.contains(&KeyKind::Text);
        let mut words = usize::from(texts);
        let starts = kinds
            .iter()
            .map(|kind| {
                let start = words;
                words += if *kind == KeyKind::Text { 2 } else { 1 };
                start
            })
            .collect();
        Some(Self {
            kinds,
            starts,
            words,
            texts,
        })
    }

    pub fn words(&self) -> usize {
        self.words
    }

    /// Whether it has texts, whose bytes may be apart from the words.
    pub fn texts(&self) -> bool {
        self.texts
    }

    /// The hash of a key whose words are `word`.
    #[inline(always)]
    fn hash(&self, word: impl Fn(usize) -> u64) -> u64 {
        match self.texts {
            true => word(0),
            false => hash_key((0..self.words).map(word)),
        }
    }

    /// Whether the keys `a` and `b`, with the bytes of their texts in `a_bytes` and `b_bytes`, are the same.
    #[inline(always)]
    fn same(&self, a: &[u64], a_bytes: &[u8], b: &[u64], b_bytes: &[u8]) -> bool {
        a[0] == b[0]
            && self.kinds.iter().zip(&self.starts).all(|(kind, &at)| {
                a[at] == b[at]
                    && match kind {
                        KeyKind::Number => true,
                        KeyKind::Text => match (text_place(a[at + 1]), text_place(b[at + 1])) {
                            (Some(place), Some(other)) => {
                                place.len() == other.len()
                                    && a[at + 1] as u32 == b[at + 1] as u32
                                    && same_text(&a_bytes[place], &b_bytes[other])
                            }
                            _ => a[at + 1] == b[at + 1],
                        },
                    }
            })
    }

    /// Copies the texts of `key`, whose places in `texts` it has ([`Keys::read`]), to the end of `to`, where `key` then
    /// has them.
    #[inline(always)]
    pub fn take_texts(&self, key: &mut [u64], texts: &[&[u8]], to: &mut Vec<u8>) {
        for (_, &at) in self
            .kinds
            .iter()
            .zip(&self.starts)
            .filter(|(kind, _)| **kind == KeyKind::Text)
        {
            let word = key[at + 1];
            if text_place(word).is_some() {
                let start = to.len();
                key[at + 1] = word & NULL_TEXT | (start as u64 / 8) << 32;
                let text = texts[(word >> 32) as usize];
                to.extend_from_slice(text);
                to.resize(start + text.len().next_multiple_of(8), 0);
            }
        }
    }

    /// Copies the bytes of the texts of `key`, which are in `from`, to the end of `to`, where `key` then has them.
    #[inline(always)]
    pub fn move_texts(&self, key: &mut [u64], from: &[u8], to: &mut Vec<u8>) {
        for (_, &at) in self
            .kinds
            .iter()
            .zip(&self.starts)
            .filter(|(kind, _)| **kind == KeyKind::Text)
        {
            if let Some(place) = text_place(key[at + 1]) {
                key[at + 1] = key[at + 1] & NULL_TEXT | (to.len() as u64 / 8) << 32;
                to.extend_from_slice(&from[place]);
            }
        }
    }
}

/// Whether two long texts of the same length, filled up to whole words, are the same, whose first words are known to
/// be. A few words are compared here, as a call to compare them costs more than that.
#[inline(always)]
fn same_text(a: &[u8], b: &[u8]) -> bool {
    if a.len() > 64 {
        return a == b;
    }
    let (a, b) = (a.as_chunks::<8>().0, b.as_chunks::<8>().0);
    a.iter().zip(b).skip(1).all(|(a, b)| a == b)
}

/// Where the bytes of a text are whose second word is `word`, up to the next multiple of 8 with zeros; `None` for one
/// that is in its words as a whole, or a NULL.
#[inline(always)]
fn text_place(word: u64) -> Option<std::ops::Range<usize>> {
    let len = word & NULL_TEXT;
    if len <= 12 || len == NULL_TEXT {
        return None;
    }
    let start = (word >> 32) as usize * 8;
    Some(start..start + (len as usize).next_multiple_of(8))
}

/// The keys of some rows: by word of the key, that of each row. Long texts are in a list beside them, where the word
/// of one has its place.
#[derive(Debug)]
pub(crate) struct Keys {
    shape: KeyShape,
    words: Vec<Vec<u64>>,
}

impl Keys {
    pub fn new(shape: &KeyShape) -> Self {
        Self {
            shape: shape.clone(),
            words: vec![Vec::new(); shape.words],
        }
    }

    pub fn clear(&mut self) {
        self.words.iter_mut().for_each(Vec::clear);
    }

    /// Adds the keys of `count` rows with the columns `columns`, and their long texts to `texts`, which has those of the
    /// rows already here; false if one of them can't be a key, when those here are no good any more.
    pub fn read<'a>(
        &mut self,
        columns: impl Iterator<Item = &'a Vector>,
        count: usize,
        texts: &mut Vec<&'a [u8]>,
    ) -> bool {
        let Self { shape, words } = self;
        if !shape.texts {
            return columns.zip(words).all(|(column, words)| read_key(column, count, words));
        }
        let (hashes, words) = words.split_at_mut(1);
        let start = hashes[0].len();
        hashes[0].resize(start + count, 0);
        let hashes = &mut hashes[0][start..];
        for ((column, kind), &at) in columns.zip(&shape.kinds).zip(&shape.starts) {
            let words = &mut words[at - 1..];
            let read = match kind {
                KeyKind::Number => {
                    let read = read_key(column, count, &mut words[0]);
                    if read {
                        for (hash, &word) in hashes.iter_mut().zip(&words[0][start..]) {
                            *hash = hash_key([*hash, word].into_iter());
                        }
                    }
                    read
                }
                KeyKind::Text => {
                    let [first, second, ..] = words else {
                        return false;
                    };
                    read_text(column, hashes, first, second, texts)
                }
            };
            if !read {
                return false;
            }
        }
        true
    }

    pub fn len(&self) -> usize {
        self.words[0].len()
    }

    /// Leaves only the rows `rows`, which go up.
    pub fn keep(&mut self, rows: &[u32]) {
        self.words.iter_mut().for_each(|words| keep_rows(words, rows));
    }

    /// The word of each row, where a key is one number.
    pub fn numbers(&self) -> Option<&[u64]> {
        (!self.shape.texts && self.shape.words == 1).then(|| self.words[0].as_slice())
    }

    /// The key of row `row`, whose long texts are in `texts`, with the bytes of its own.
    pub fn key(&self, row: usize, texts: &[&[u8]]) -> (Vec<u64>, Vec<u8>) {
        let mut key: Vec<u64> = self.words.iter().map(|words| words[row]).collect();
        let mut bytes = Vec::new();
        self.shape.take_texts(&mut key, texts, &mut bytes);
        (key, bytes)
    }

    #[inline(always)]
    pub fn hash(&self, row: usize) -> u64 {
        self.shape.hash(|word| self.words[word][row])
    }

    /// Asks for the bytes of the long texts in the key of row `row`, which are among `texts`.
    #[inline(always)]
    fn prefetch_texts(&self, row: usize, texts: &[&[u8]]) {
        let columns = self.shape.kinds.iter().zip(&self.shape.starts);
        for (_, &at) in columns.filter(|(kind, _)| **kind == KeyKind::Text) {
            let word = self.words[at + 1][row];
            if text_place(word).is_some() {
                pintaildb_common::prefetch(texts[(word >> 32) as usize]);
            }
        }
    }

    /// By word, that of each row.
    pub fn columns(&self) -> impl Iterator<Item = &[u64]> {
        self.words.iter().map(Vec::as_slice)
    }

    pub fn shape(&self) -> &KeyShape {
        &self.shape
    }
}

/// Leaves only the values of `rows`, which go up, in `words`.
fn keep_rows(words: &mut Vec<u64>, rows: &[u32]) {
    for (to, &from) in rows.iter().enumerate() {
        words[to] = words[from as usize];
    }
    words.truncate(rows.len());
}

/// The words of the texts of `column`, a row for each of `hashes`, which then take them in, into `first` and `second`,
/// and the long ones to the end of `texts`.
fn read_text<'a>(
    column: &'a Vector,
    hashes: &mut [u64],
    first: &mut Vec<u64>,
    second: &mut Vec<u64>,
    texts: &mut Vec<&'a [u8]>,
) -> bool {
    if column.physical_type() != PhysicalType::Varchar {
        return false;
    }
    const K: u64 = 0xd6e8_feb8_6659_fd93;
    let mut fits = true;
    // the text of the last row that was read in full, its words and the hash it was taken into, and gave: the rows of
    // one entry of a dictionary have their text at one place
    let mut last: (&[u8], [u64; 2], [u64; 2]) = (&[], [0; 2], [0; 2]);
    column.each_str(hashes.len(), |row, text| {
        if let Some(text) = text
            && text.len() > 12
            && std::ptr::eq(text, last.0)
            && hashes[row] == last.2[0]
        {
            first.push(last.1[0]);
            second.push(last.1[1]);
            hashes[row] = last.2[1];
            return;
        }
        let Some(text) = text else {
            hashes[row] = hash_key([hashes[row], NULL_KEY].into_iter());
            first.push(0);
            second.push(NULL_TEXT);
            return;
        };
        let len = text.len();
        if len <= 12 {
            let mut words = [0u8; 16];
            words[..len].copy_from_slice(text);
            let [low, high] = [0, 8].map(|at| u64::from_le_bytes(std::array::from_fn(|i| words[at + i])));
            first.push(low);
            second.push(len as u64 | high << 32);
            hashes[row] = hash_key([hashes[row] ^ low.wrapping_mul(K), len as u64 | high << 32].into_iter());
            return;
        }
        // (a place has 32 bits, which the rows of a chunk never need, nor the bytes of a partition in words of 8)
        fits &= len as u64 != NULL_TEXT && texts.len() < u32::MAX as usize;
        let word = |bytes: &[u8; 8]| u64::from_le_bytes(*bytes);
        let (words, _) = text.as_chunks::<8>();
        let low = word(&words[0]);
        first.push(low);
        second.push(len as u64 | (texts.len() as u64) << 32);
        texts.push(text);
        let hash = words[1..].iter().fold(low.wrapping_mul(K), |hash, bytes| {
            (hash.rotate_left(23) ^ word(bytes)).wrapping_mul(K)
        });
        // the last 8 bytes, some of which the words before may have had
        let hash = match text.last_chunk::<8>() {
            Some(last) => (hash.rotate_left(23) ^ word(last)).wrapping_mul(K),
            None => hash,
        };
        let before = hashes[row];
        hashes[row] = hash_key([before ^ hash, len as u64].into_iter());
        last = (
            text,
            [low, len as u64 | (texts.len() as u64 - 1) << 32],
            [before, hashes[row]],
        );
    });
    fits
}

/// The words of the first `count` values of a column of a key into `words`; false for a type that has none
/// ([`KeyKind::Number`]), or a value that has the word of a NULL.
fn read_key(column: &Vector, count: usize, words: &mut Vec<u64>) -> bool {
    let start = words.len();
    let unified = column.to_unified(count);
    let plain = matches!(unified.sel, SelectionVector::Identity);
    macro_rules! read {
        ($t:ty) => {{
            let data = unified.data::<$t>();
            if plain {
                words.extend(data[..count].iter().map(|&value| value as u64));
            } else {
                words.extend((0..count).map(|row| data[unified.sel.get(row)] as u64));
            }
        }};
    }
    match column.physical_type() {
        PhysicalType::Int8 => read!(i8),
        PhysicalType::Int16 => read!(i16),
        PhysicalType::Int32 => read!(i32),
        PhysicalType::Int64 => read!(i64),
        PhysicalType::UInt8 => read!(u8),
        PhysicalType::UInt16 => read!(u16),
        PhysicalType::UInt32 => read!(u32),
        PhysicalType::UInt64 => read!(u64),
        _ => return false,
    }
    let read = &mut words[start..];
    if unified.validity.all_valid() {
        return !read.contains(&NULL_KEY);
    }
    let mut taken = false;
    for (row, word) in read.iter_mut().enumerate() {
        match unified.validity.is_valid(unified.sel.get(row)) {
            true => taken |= *word == NULL_KEY,
            false => *word = NULL_KEY,
        }
    }
    !taken
}

/// The hash of a key, of its words: a [`KeyTable`] looks at the low bits but the last eight, the high ones tell
/// partitions apart.
#[inline(always)]
fn hash_key(words: impl Iterator<Item = u64>) -> u64 {
    words.fold(0, |hash, word| {
        let mixed = (hash.rotate_left(23) ^ word ^ word >> 32).wrapping_mul(0xd6e8_feb8_6659_fd93);
        let mixed = (mixed ^ mixed >> 32).wrapping_mul(0xd6e8_feb8_6659_fd93);
        mixed ^ mixed >> 32
    })
}

/// How many words the values of a row have for the aggregates `cells`.
fn value_words(cells: &[Cell]) -> usize {
    let with_column = cells.iter().filter(|cell| cell.has_column());
    with_column.map(|cell| cell.kind.value_words()).sum()
}

/// The values of a chunk as the rows of a [`RowBlock`]: the states' values by aggregate, and whether any is NULL.
#[derive(Debug)]
pub(crate) struct RowValues {
    cells: Vec<Cell>,
    /// by aggregate; those with the values of another ([`Cell::root`]) have none here
    values: Vec<Values>,
}

impl RowValues {
    /// Those of `inputs` by aggregate, of `count` rows; false for an input of another type than its aggregate's.
    pub fn read<'a>(&mut self, inputs: impl Iterator<Item = Option<&'a Vector>>, count: usize) -> bool {
        self.values
            .iter_mut()
            .zip(&self.cells)
            .zip(inputs)
            .all(|((values, cell), input)| cell.root.is_some() || values.read(&cell.kind, input, count))
    }

    /// Leaves only the rows `rows`, which go up.
    pub fn keep(&mut self, rows: &[u32]) {
        for values in &mut self.values {
            // (a count has no words, and most have no NULLs)
            for words in [&mut values.words, &mut values.second, &mut values.nulls] {
                if !words.is_empty() {
                    keep_rows(words, rows);
                }
            }
        }
    }

    pub fn has_nulls(&self) -> bool {
        self.values.iter().any(|values| !values.nulls.is_empty())
    }

    /// The values aggregate `i` is given, which those of another may be ([`Cell::root`]).
    fn of(&self, i: usize) -> &Values {
        &self.values[self.cells[i].root.unwrap_or(i)]
    }

    /// The word of a row's value for aggregate `i`, of two the first.
    fn word_of(&self, i: usize) -> impl Fn(u32) -> u64 + '_ {
        self.word_among(i, &self.of(i).words)
    }

    /// Both words of a row's value for aggregate `i`.
    fn words_of(&self, i: usize) -> impl Fn(u32) -> [u64; 2] + '_ {
        let (first, second) = (self.word_of(i), self.word_among(i, &self.of(i).second));
        move |row| [first(row), second(row)]
    }

    /// The word of a row for aggregate `i` from `words`, those of its values.
    fn word_among<'a>(&'a self, i: usize, words: &'a [u64]) -> impl Fn(u32) -> u64 + 'a {
        let flip = self.cells[i].flip;
        let nulls = &self.of(i).nulls;
        let masked = flip != 0 && !nulls.is_empty();
        move |row| {
            let row = row as usize;
            match masked && nulls[row] == 1 {
                true => 0,
                false => words[row] ^ flip,
            }
        }
    }

    /// By aggregate, whether it has no value in some row.
    fn nullable(&self) -> Vec<bool> {
        (0..self.cells.len()).map(|i| !self.of(i).nulls.is_empty()).collect()
    }

    /// The words of each column that some aggregates have values from, the second ones of values of two after the first.
    pub fn columns(&self) -> impl Iterator<Item = &[u64]> {
        let cells = self.cells.iter().zip(&self.values);
        cells.filter(|(cell, _)| cell.has_column()).flat_map(|(cell, values)| {
            let words = [values.words.as_slice(), values.second.as_slice()];
            words.into_iter().take(cell.kind.value_words())
        })
    }

    /// How many words a row has.
    pub fn width(&self) -> usize {
        value_words(&self.cells)
    }

    /// The aggregates that have no value in `row`, a bit each.
    pub fn null_bits(&self, row: usize) -> u64 {
        (0..self.cells.len()).fold(0, |bits, i| bits | self.of(i).nulls.get(row).copied().unwrap_or(0) << i)
    }
}

/// Rows on their way to a [`KeyTable`]: for each the words of its key ([`KeyShape`]), then of its values ([`RowValues::columns`]),
/// then, if any has NULLs, [`RowValues::null_bits`].
#[derive(Debug, Default)]
pub(crate) struct RowBlock {
    pub words: Vec<u64>,
    pub nulls: bool,
    /// the bytes of the texts in the keys
    pub bytes: Vec<u8>,
}

impl RowBlock {
    /// What it takes of memory.
    pub fn held_bytes(&self) -> usize {
        self.words.capacity() * std::mem::size_of::<u64>() + self.bytes.capacity()
    }
}

/// Groups by their key in a table, each with the states of its aggregates side by side in the slot it has there, so
/// that a row finds both in one place.
#[derive(Debug)]
pub(crate) struct KeyTable {
    rows: SlotRows,
    shape: KeyShape,
    groups: usize,
    /// the bytes of the texts in the keys
    bytes: Vec<u8>,
    /// the slots of the rows being added, kept from block to block
    ids: Vec<u32>,
    /// memory for the words when they grow ([`Self::take_spare`])
    spare: Vec<u64>,
    /// where the group of a hash is, once the groups are kept one after another ([`Self::pack`])
    index: Option<GroupIndex>,
}

/// Where the groups of a [`KeyTable`] are whose rows are packed: for each hash, from its slot on, the number of a group
/// and half of its hash. With states of several aggregates the table has many words a group, and half of its slots are
/// free, where this has one word, so that it is in the caches when the table is not.
#[derive(Debug, Default)]
struct GroupIndex {
    /// the number of the group plus one in the low half, the high half of its hash in the other; zero for a free slot
    slots: Vec<u64>,
}

impl GroupIndex {
    const GROUP: u64 = u32::MAX as u64;

    /// Makes it one of `slots` free slots, a power of two.
    fn clear(&mut self, slots: usize) {
        self.slots.clear();
        self.slots.resize(slots, 0);
    }

    /// The first slot of `hash`.
    #[inline(always)]
    fn slot(&self, hash: u64) -> usize {
        hash as usize >> 8 & (self.slots.len() - 1)
    }

    /// Adds group `group`, which it doesn't have.
    fn insert(&mut self, hash: u64, group: usize) {
        let mut slot = self.slot(hash);
        while self.slots[slot] != 0 {
            slot = (slot + 1) & (self.slots.len() - 1);
        }
        self.slots[slot] = hash & !Self::GROUP | (group as u64 + 1);
    }
}

impl KeyTable {
    /// How many aggregates a table takes ([`RowValues::null_bits`]).
    const MAX_AGGREGATES: usize = 64;

    /// A table for keys of `shape` and aggregates as [`SlotRows::new`] takes them, with room for `groups`.
    pub fn new<'a>(
        functions: impl Iterator<Item = SlotAggregate<'a>>,
        states: &[StateList],
        shape: KeyShape,
        groups: usize,
    ) -> Option<Self> {
        if states.len() > Self::MAX_AGGREGATES {
            return None;
        }
        let slots = Self::slots_for(groups);
        Some(Self {
            rows: SlotRows::with_keys(functions, states, slots, shape.words)?,
            shape,
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
            spare: Vec::new(),
            index: None,
        })
    }

    /// An empty one of the same kind and size, or a small one if the groups are packed: it has slots, whose number is a
    /// power of two, as no other can be searched.
    pub fn empty_like(&self) -> Self {
        let slots = match self.index {
            Some(_) => 2 * BLOCK,
            None => self.rows.slots(),
        };
        Self {
            rows: SlotRows {
                words: vec![0; slots * self.rows.stride],
                stride: self.rows.stride,
                cells: self.rows.cells.clone(),
                values: Vec::new(),
            },
            shape: self.shape.clone(),
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
            spare: Vec::new(),
            index: None,
        }
    }

    /// For a thread that reads rows for tables like this one.
    pub fn row_values(&self) -> RowValues {
        RowValues {
            cells: self.rows.cells.clone(),
            values: self.rows.cells.iter().map(|_| Values::default()).collect(),
        }
    }

    pub fn shape(&self) -> &KeyShape {
        &self.shape
    }

    pub fn bytes(&self) -> usize {
        self.rows.words.len() * std::mem::size_of::<u64>() + self.bytes.capacity()
    }

    /// Makes room for `groups` groups, those it has among them. Packed ones make room as they come.
    pub fn make_room(&mut self, groups: usize) {
        if self.index.is_none() {
            self.reserve(groups.saturating_sub(self.groups));
        }
    }

    /// What it takes with room for `groups` groups, but for their texts.
    pub fn bytes_with(&self, groups: usize) -> usize {
        Self::slots_for(groups) * self.group_bytes()
    }

    fn slots_for(groups: usize) -> usize {
        (groups * 2).next_power_of_two().max(2 * BLOCK)
    }

    /// How many groups it has.
    pub fn len(&self) -> usize {
        self.groups
    }

    /// What the slot of a group takes.
    pub fn group_bytes(&self) -> usize {
        self.rows.stride * std::mem::size_of::<u64>()
    }

    /// How many rows `block` has.
    pub fn rows_of(&self, block: &RowBlock) -> usize {
        block.words.len() / self.row_width(block)
    }

    pub fn takes(&self, lists: &[StateList]) -> bool {
        self.rows.takes(lists)
    }

    /// Adds the rows of `blocks`.
    pub fn add_all(&mut self, blocks: &[RowBlock]) {
        for (at, block) in blocks.iter().enumerate() {
            // the first rows of a block have none before them in it that could ask for their slots
            if let Some(next) = blocks.get(at + 1) {
                let width = self.row_width(next);
                for row in next.words.chunks_exact(width).take(AHEAD) {
                    self.prefetch(self.shape.hash(|word| row[word]));
                }
            }
            self.add(block);
        }
    }

    /// How many blocks are a great many ([`Self::add_many`]).
    pub const MANY_BLOCKS: usize = 160;

    /// [`Self::add_all`] of blocks that may be a great many: the first of them tell how many groups the others bring, for
    /// which the table then grows once.
    pub fn add_many(&mut self, blocks: &[RowBlock]) {
        match blocks.len() < Self::MANY_BLOCKS {
            true => self.add_all(blocks),
            false => self.add_packed(blocks),
        }
    }

    /// [`Self::add_all`] of blocks that bring most of the groups: of a great many, or of the only ones.
    pub fn add_packed(&mut self, blocks: &[RowBlock]) {
        const FIRST: usize = 4;
        let (first, others) = blocks.split_at(FIRST.min(blocks.len()));
        self.pack();
        let before = self.groups;
        self.add_all(first);
        let count = |blocks: &[RowBlock]| -> usize {
            let rows = blocks.iter().map(|block| block.words.len() / self.row_width(block));
            rows.sum()
        };
        let (rows, more) = (count(first), count(others));
        if rows > 0 {
            self.reserve(((self.groups - before) as f64 / rows as f64 * more as f64) as usize);
            if self.shape.texts && self.groups > before {
                self.bytes.reserve(others.iter().map(|block| block.bytes.len()).sum());
            }
        }
        self.add_all(others);
    }

    /// Puts the groups one after another, with an index to find them, so that new ones go to the end: nothing else is
    /// written for a group of one row, and what reads the groups out has no free slots between them.
    fn pack(&mut self) {
        if self.index.is_some() {
            return;
        }
        let stride = self.rows.stride;
        let mut words = std::mem::take(&mut self.spare);
        words.clear();
        words.reserve(self.groups * stride);
        for row in self.rows.words.chunks_exact(stride).filter(|row| row[0] > 0) {
            words.extend_from_slice(row);
        }
        debug_assert_eq!(words.len(), self.groups * stride);
        self.rows.words = words;
        self.index = Some(GroupIndex::default());
        self.reserve(BLOCK);
    }

    /// [`Self::reserve`] of packed groups.
    fn reserve_packed(&mut self, more: usize) {
        let stride = self.rows.stride;
        let Some(index) = &mut self.index else {
            return;
        };
        let words = (self.groups + more) * stride;
        if words > self.rows.words.capacity() {
            self.rows.words.reserve(words - self.rows.words.len());
        }
        if (self.groups + more) * 2 <= index.slots.len() {
            return;
        }
        let slots = ((self.groups + more) * 2).next_power_of_two();
        index.clear(slots);
        for (group, row) in self.rows.words.chunks_exact(stride).enumerate() {
            index.insert(self.shape.hash(|word| row[1 + word]), group);
        }
    }

    /// [`Self::find_numbers`] of packed groups, whose numbers are their slots.
    fn find_packed<const K: usize>(&mut self, rows: &[u64], width: usize) {
        let stride = self.rows.stride;
        let Some(index) = &mut self.index else {
            return;
        };
        // room for all the rows to be new groups, whose states are zeros before their values
        let words = &mut self.rows.words;
        words.resize((self.groups + rows.len() / width) * stride, 0);
        let last = index.slots.len() - 1;
        for (at, row) in rows.chunks_exact(width).enumerate() {
            let ahead = rows.get((at + AHEAD) * width..);
            if let Some((key, _)) = ahead.and_then(|ahead| ahead.split_first_chunk::<K>()) {
                pintaildb_common::prefetch(&index.slots[index.slot(hash_key(key.iter().copied()))]);
            }
            let (key, _) = row.split_first_chunk::<K>().expect("a key and values");
            let hash = hash_key(key.iter().copied());
            let mut slot = index.slot(hash);
            let group = loop {
                let found = index.slots[slot];
                if found == 0 {
                    let group = self.groups;
                    index.slots[slot] = hash & !GroupIndex::GROUP | (group as u64 + 1);
                    words[group * stride + 1..][..K].copy_from_slice(key);
                    self.groups += 1;
                    break group;
                }
                if (found ^ hash) & !GroupIndex::GROUP == 0 {
                    let group = (found & GroupIndex::GROUP) as usize - 1;
                    if words[group * stride + 1..][..K] == key[..] {
                        break group;
                    }
                }
                slot = (slot + 1) & last;
            };
            words[group * stride] += 1;
            self.ids.push(group as u32);
        }
        words.truncate(self.groups * stride);
    }

    /// [`Self::find_packed`] of keys with texts, whose bytes are in `bytes`.
    fn find_packed_texts(&mut self, rows: &[u64], width: usize, bytes: &[u8]) {
        let (stride, key_words) = (self.rows.stride, self.shape.words);
        let Some(index) = &mut self.index else {
            return;
        };
        let words = &mut self.rows.words;
        words.resize((self.groups + rows.len() / width) * stride, 0);
        let last = index.slots.len() - 1;
        for (at, row) in rows.chunks_exact(width).enumerate() {
            // (the first word of such a key is its hash)
            if let Some(&hash) = rows.get((at + AHEAD) * width) {
                pintaildb_common::prefetch(&index.slots[index.slot(hash)]);
            }
            let (key, hash) = (&row[..key_words], row[0]);
            let mut slot = index.slot(hash);
            let group = loop {
                let found = index.slots[slot];
                if found == 0 {
                    let group = self.groups;
                    index.slots[slot] = hash & !GroupIndex::GROUP | (group as u64 + 1);
                    let new = &mut words[group * stride + 1..][..key_words];
                    new.copy_from_slice(key);
                    self.shape.move_texts(new, bytes, &mut self.bytes);
                    self.groups += 1;
                    break group;
                }
                if (found ^ hash) & !GroupIndex::GROUP == 0 {
                    let group = (found & GroupIndex::GROUP) as usize - 1;
                    let there = &words[group * stride + 1..][..key_words];
                    if self.shape.same(there, &self.bytes, key, bytes) {
                        break group;
                    }
                }
                slot = (slot + 1) & last;
            };
            words[group * stride] += 1;
            self.ids.push(group as u32);
        }
        words.truncate(self.groups * stride);
    }

    /// How many rows `blocks` have about, and how many groups, whether or not they are in the table: counted among those
    /// with one of so many hashes.
    pub fn groups_among(&self, blocks: &[RowBlock]) -> (usize, usize) {
        // (the bits next to those that tell the partitions, which the slots of no table are by)
        const ONE_OF: u64 = 64;
        let mut hashes = Vec::new();
        for block in blocks {
            let keys = block.words.chunks_exact(self.row_width(block));
            let hashes_of = keys.map(|row| self.shape.hash(|word| row[word]));
            hashes.extend(hashes_of.filter(|hash| (hash >> 48).is_multiple_of(ONE_OF)));
        }
        let rows = hashes.len();
        hashes.sort_unstable();
        hashes.dedup();
        (rows, hashes.len())
    }

    /// Memory the table may use when it grows, whatever is in it.
    pub fn take_spare(&mut self, words: Vec<u64>) {
        self.spare = words;
    }

    /// Whether it has `groups` groups one after another.
    #[cfg(test)]
    pub fn is_packed(&self) -> bool {
        self.index.is_some() && self.rows.slots() == self.groups
    }

    /// The memory of its words.
    pub fn into_words(self) -> Vec<u64> {
        self.rows.words
    }

    /// Asks for the slot of a key with the hash `hash`.
    #[inline(always)]
    fn prefetch(&self, hash: u64) {
        if let Some(index) = &self.index {
            return pintaildb_common::prefetch(&index.slots[index.slot(hash)]);
        }
        let stride = self.rows.stride;
        let last = self.rows.words.len() / stride - 1;
        pintaildb_common::prefetch(&self.rows.words[(hash as usize >> 8 & last) * stride]);
    }

    /// How many words a row of `block` has.
    fn row_width(&self, block: &RowBlock) -> usize {
        self.shape.words + value_words(&self.rows.cells) + usize::from(block.nulls)
    }

    /// Adds the rows of `block`.
    pub fn add(&mut self, block: &RowBlock) {
        let width = self.row_width(block);
        for rows in block.words.chunks(BLOCK * width) {
            self.reserve(rows.len() / width);
            if block.nulls {
                let bits = rows
                    .iter()
                    .skip(width - 1)
                    .step_by(width)
                    .fold(0, |all, bits| all | bits);
                if bits != 0 {
                    let nullable: Vec<bool> = (0..self.rows.cells.len()).map(|i| bits >> i & 1 == 1).collect();
                    self.rows.make_nullable(&nullable);
                }
            }
            self.ids.clear();
            self.find_rows(rows, width, &block.bytes);
            let stride = self.rows.stride;
            for (i, cell) in self.rows.cells.iter().enumerate() {
                if cell.same.is_some() {
                    continue;
                }
                if matches!(cell.kind, CellKind::Interval(_)) {
                    let (at, flip) = (self.shape.words + cell.column, cell.flip);
                    // (a NULL stays zero)
                    let is_null = |row: &[u64]| block.nulls && row[width - 1] >> i & 1 == 1;
                    let values = rows.chunks_exact(width).map(|row| match is_null(row) {
                        true => [0; 2],
                        false => [row[at] ^ flip, row[at + 1] ^ flip],
                    });
                    add_intervals(
                        &mut self.rows.words,
                        stride,
                        cell.at,
                        self.ids.iter().copied().zip(values),
                    );
                } else if cell.kind != CellKind::Count {
                    let column = rows[self.shape.words + cell.column..].iter().step_by(width);
                    let values = self.ids.iter().copied().zip(column);
                    let (words, flip) = (&mut self.rows.words, cell.flip);
                    if flip == 0 {
                        add_values(words, stride, cell, values.map(|(id, &word)| (id, word)));
                    } else if !block.nulls {
                        add_values(words, stride, cell, values.map(|(id, &word)| (id, word ^ flip)));
                    } else {
                        // (a NULL stays zero)
                        let values = values.zip(rows[width - 1..].iter().step_by(width));
                        let values =
                            values.map(|((id, &word), bits)| (id, (word ^ flip) & (bits >> i & 1).wrapping_sub(1)));
                        add_values(words, stride, cell, values);
                    }
                }
                if let (Some(at), true) = (cell.nulls, block.nulls) {
                    for (&id, bits) in self.ids.iter().zip(rows[width - 1..].iter().step_by(width)) {
                        self.rows.words[id as usize * stride + at] += bits >> i & 1;
                    }
                }
            }
        }
    }

    /// Finds the slot of each of `rows`, of `width` words that start with a key whose texts are in `bytes`, and counts the
    /// row: a free one for a new key, which there is room for ([`Self::reserve`]).
    #[inline]
    fn find_rows(&mut self, rows: &[u64], width: usize, bytes: &[u8]) {
        match (self.index.is_some(), self.shape.texts, self.shape.words) {
            (true, true, _) => self.find_packed_texts(rows, width, bytes),
            (true, false, 1) => self.find_packed::<1>(rows, width),
            (true, false, 2) => self.find_packed::<2>(rows, width),
            (true, false, 3) => self.find_packed::<3>(rows, width),
            (true, false, _) => self.find_packed::<4>(rows, width),
            (false, true, _) => {
                for (at, row) in rows.chunks_exact(width).enumerate() {
                    self.prefetch_texts(rows, at, width);
                    let slot = self.find_texts(&row[..self.shape.words], bytes);
                    self.ids.push(slot);
                }
            }
            (false, false, 1) => self.find_numbers::<1>(rows, width),
            (false, false, 2) => self.find_numbers::<2>(rows, width),
            (false, false, 3) => self.find_numbers::<3>(rows, width),
            (false, false, _) => self.find_numbers::<4>(rows, width),
        }
    }

    /// Finds the slot of each of `rows`, of `width` words that start with a key of `K` numbers, and counts the row.
    fn find_numbers<const K: usize>(&mut self, rows: &[u64], width: usize) {
        let stride = self.rows.stride;
        let last = self.rows.words.len() / stride - 1;
        for (at, row) in rows.chunks_exact(width).enumerate() {
            let ahead = rows.get((at + AHEAD) * width..);
            if let Some((key, _)) = ahead.and_then(|ahead| ahead.split_first_chunk::<K>()) {
                let slot = hash_key(key.iter().copied()) as usize >> 8 & last;
                pintaildb_common::prefetch(&self.rows.words[slot * stride]);
            }
            let (key, _) = row.split_first_chunk::<K>().expect("a key and values");
            let slot = self.rows.find::<K>(key, &mut self.groups);
            self.rows.words[slot * self.rows.stride] += 1;
            self.ids.push(slot as u32);
        }
    }

    /// Has the slots of rows after row `at` of `rows`, of `width` words each, brought into the cache, and then the long
    /// text that is there ([`AHEAD`]).
    #[inline(always)]
    fn prefetch_texts(&self, rows: &[u64], at: usize, width: usize) {
        let stride = self.rows.stride;
        let last = self.rows.words.len() / stride - 1;
        if let Some(hash) = rows.get((at + AHEAD) * width) {
            pintaildb_common::prefetch(&self.rows.words[(*hash as usize >> 8 & last) * stride]);
        }
        if let Some(hash) = rows.get((at + AHEAD / 2) * width) {
            let key = &self.rows.words[(*hash as usize >> 8 & last) * stride + 1..];
            // (of the first text, which is mostly the only one)
            let text = self.shape.kinds.iter().position(|kind| *kind == KeyKind::Text);
            if key[0] == *hash
                && let Some(text) = text
                && let Some(place) = text_place(key[self.shape.starts[text] + 1])
            {
                pintaildb_common::prefetch(&self.bytes[place.start]);
            }
        }
    }

    /// The slot of a key with texts, whose bytes are in `bytes`, with the row counted: a free one for a new key, which
    /// is then there with its bytes.
    #[inline(always)]
    fn find_texts(&mut self, key: &[u64], bytes: &[u8]) -> u32 {
        let stride = self.rows.stride;
        let last = self.rows.words.len() / stride - 1;
        let mut slot = key[0] as usize >> 8 & last;
        loop {
            let row = &mut self.rows.words[slot * stride..][..1 + key.len()];
            if row[0] == 0 {
                row[0] = 1;
                row[1..].copy_from_slice(key);
                self.shape.move_texts(&mut row[1..], bytes, &mut self.bytes);
                self.groups += 1;
                return slot as u32;
            }
            if self.shape.same(&row[1..], &self.bytes, key, bytes) {
                row[0] += 1;
                return slot as u32;
            }
            slot = (slot + 1) & last;
        }
    }

    /// Puts groups in that were looked up elsewhere: those at the places `groups` of `keys` and of `lists`, their
    /// states by aggregate, which have to be of the kinds it [`takes`](Self::takes). `texts` are those of `keys`.
    pub fn absorb(&mut self, keys: &Keys, texts: &[&[u8]], lists: &[StateList], groups: &[u32]) {
        self.reserve(groups.len());
        let width = self.shape.words;
        let mut key = vec![0; width];
        let mut bytes = Vec::new();
        let mut targets = Vec::with_capacity(groups.len());
        self.ids.clear();
        for (at, &group) in groups.iter().enumerate() {
            if let Some(&next) = groups.get(at + AHEAD) {
                self.prefetch(keys.hash(next as usize));
                keys.prefetch_texts(next as usize, texts);
            }
            for (word, column) in key.iter_mut().zip(&keys.words) {
                *word = column[group as usize];
            }
            // counts a row of it until its states are there: the slot is taken for the next key
            if self.shape.texts {
                bytes.clear();
                self.shape.take_texts(&mut key, texts, &mut bytes);
            }
            self.find_rows(&key, width, &bytes);
        }
        targets.extend(self.ids.iter().copied().zip(groups.iter().copied()));
        let taken = self.rows.absorb(&targets, lists);
        debug_assert!(taken, "states of other kinds");
        let stride = self.rows.stride;
        for (slot, _) in targets {
            self.rows.words[slot as usize * stride] -= 1;
        }
    }

    /// Adds the rows `rows` of those with the keys `keys`, whose long texts are `texts`, and the values `values`.
    pub fn add_rows(&mut self, keys: &Keys, texts: &[&[u8]], values: &RowValues, rows: &[u32]) {
        self.reserve(rows.len());
        if values.has_nulls() {
            self.rows.make_nullable(&values.nullable());
        }
        let width = self.shape.words;
        let stride = self.rows.stride;
        let (mut key, mut last) = (vec![0; width], vec![0; width]);
        let mut bytes = Vec::new();
        self.ids.clear();
        for &row in rows {
            for (word, column) in key.iter_mut().zip(&keys.words) {
                *word = column[row as usize];
            }
            // the same words are the same key, as the place of a long text is one of them
            if let Some(&slot) = self.ids.last()
                && key == last
            {
                self.rows.words[slot as usize * stride] += 1;
                self.ids.push(slot);
                continue;
            }
            last.copy_from_slice(&key);
            if self.shape.texts {
                bytes.clear();
                self.shape.take_texts(&mut key, texts, &mut bytes);
            }
            self.find_rows(&key, width, &bytes);
        }
        for (i, cell) in self.rows.cells.iter().enumerate() {
            if cell.same.is_some() {
                continue;
            }
            let ids = self.ids.iter().copied().zip(rows);
            let nulls = &values.of(i).nulls;
            if let Some(at) = cell.nulls
                && !nulls.is_empty()
            {
                for (id, &row) in ids.clone() {
                    self.rows.words[id as usize * stride + at] += nulls[row as usize];
                }
            }
            if matches!(cell.kind, CellKind::Interval(_)) {
                let words = values.words_of(i);
                let rows = ids.map(|(id, &row)| (id, words(row)));
                add_intervals(&mut self.rows.words, stride, cell.at, rows);
            } else if cell.kind != CellKind::Count {
                let word = values.word_of(i);
                let rows = ids.map(|(id, &row)| (id, word(row)));
                add_values(&mut self.rows.words, stride, cell, rows);
            }
        }
    }

    /// Adds the rows `rows` of those with the values `values`, which all have the key `key` with the bytes `bytes`
    /// ([`Keys::key`]): its state is found once, and gets what they come to.
    pub fn add_to_group(&mut self, key: &[u64], bytes: &[u8], values: &RowValues, rows: &[u32]) {
        if rows.is_empty() {
            return;
        }
        self.reserve(1);
        if values.has_nulls() {
            self.rows.make_nullable(&values.nullable());
        }
        // (which counts a row of it)
        self.ids.clear();
        self.find_rows(key, self.shape.words, bytes);
        let stride = self.rows.stride;
        let state = &mut self.rows.words[self.ids[0] as usize * stride..][..stride];
        state[0] += rows.len() as u64 - 1;
        for (i, cell) in self.rows.cells.iter().enumerate() {
            if cell.same.is_some() {
                continue;
            }
            let nulls = &values.of(i).nulls;
            if let Some(at) = cell.nulls
                && !nulls.is_empty()
            {
                state[at] += rows.iter().map(|&row| nulls[row as usize]).sum::<u64>();
            }
            let at = cell.at;
            let word = values.word_of(i);
            let words = rows.iter().map(|&row| word(row));
            match cell.kind {
                CellKind::Count => {}
                CellKind::Narrow => state[at] = words.fold(state[at], u64::wrapping_add),
                CellKind::Wide => {
                    let sum: i128 = words.map(|word| i128::from(word as i64)).sum();
                    add_wide(&mut state[at..at + 2], sum as u128);
                }
                CellKind::Double => {
                    change_sum(&mut state[at..], |sum| {
                        words.for_each(|word| sum.add(f64::from_bits(word)))
                    });
                }
                CellKind::Extreme(_) | CellKind::Boolean(_) => state[at] = words.fold(state[at], u64::max),
                CellKind::Real(_) => words.for_each(|word| keep_greater(&mut state[at], word)),
                CellKind::Interval(_) => {
                    let words = values.words_of(i);
                    for &row in rows {
                        keep_longer(&mut state[at..at + 2], words(row));
                    }
                }
            }
        }
    }

    /// Adds the groups of `other`, a table like this one.
    pub fn merge(&mut self, other: &KeyTable) {
        self.reserve(other.groups);
        let nullable: Vec<bool> = other.rows.nullable().collect();
        self.rows.make_nullable(&nullable);
        // the words of the NULLs may have come in another order
        let cells = self.rows.cells.iter().zip(&other.rows.cells);
        let cells = cells.filter(|(cell, _)| cell.same.is_none());
        let nulls: Vec<(usize, usize)> = cells.filter_map(|(to, from)| to.nulls.zip(from.nulls)).collect();
        let width = self.shape.words;
        for from in other
            .rows
            .words
            .chunks_exact(other.rows.stride)
            .filter(|row| row[0] > 0)
        {
            let key = &from[1..1 + width];
            // (which counts a row of it)
            self.ids.clear();
            self.find_rows(key, width, &other.bytes);
            let stride = self.rows.stride;
            let to = &mut self.rows.words[self.ids[0] as usize * stride..][..stride];
            to[0] += from[0] - 1;
            add_states(to, from, &self.rows.cells);
            for &(to_at, from_at) in &nulls {
                to[to_at] += from[from_at];
            }
        }
    }

    /// Room for `more` groups: at most half of the slots are taken, so that most rows find theirs at once.
    fn reserve(&mut self, more: usize) {
        if self.index.is_some() {
            return self.reserve_packed(more);
        }
        let slots = self.rows.slots();
        if (self.groups + more) * 2 <= slots {
            return;
        }
        let stride = self.rows.stride;
        let slots = ((self.groups + more) * 2).next_power_of_two().max(slots * 2);
        let mut words = std::mem::take(&mut self.spare);
        if words.capacity() < slots * stride {
            // (zeros from the system need not be written)
            words = vec![0; slots * stride];
        } else {
            words.clear();
            words.resize(slots * stride, 0);
        }
        let before = std::mem::replace(&mut self.rows.words, words);
        for row in before.chunks_exact(stride).filter(|row| row[0] > 0) {
            let mut slot = self.shape.hash(|word| row[1 + word]) as usize >> 8 & (slots - 1);
            while self.rows.words[slot * stride] > 0 {
                slot = (slot + 1) & (slots - 1);
            }
            self.rows.words[slot * stride..][..stride].copy_from_slice(row);
        }
    }

    /// The slots that have a group.
    pub fn found(&self) -> Vec<u32> {
        (0..self.rows.slots() as u32)
            .filter(|&slot| self.rows.has_rows(slot as usize))
            .collect()
    }

    /// The states of the groups in `slots`, a list for each aggregate.
    pub fn lists(&self, slots: &[u32]) -> Vec<StateList> {
        self.rows.lists(slots)
    }

    /// The long texts of its keys, for [`Self::key_column`], once no more rows are added.
    pub fn share_texts(&mut self) -> SharedStrs {
        SharedStrs::new(std::mem::take(&mut self.bytes))
    }

    /// The values of column `column` of the keys in `slots`, which is of type `ty`. Its long texts are those of `texts`,
    /// not copies.
    pub fn key_column(&self, column: usize, ty: &LogicalType, slots: &[u32], texts: &SharedStrs) -> Vector {
        let mut vector = Vector::new(ty.clone(), slots.len().max(1));
        let at = 1 + self.shape.starts[column];
        let words = |slot: u32| &self.rows.words[slot as usize * self.rows.stride + at..];
        if self.shape.kinds[column] == KeyKind::Text {
            vector.write_shared_strs(texts, slots.len(), |row| {
                let &[first, second, ..] = words(slots[row]) else {
                    return SharedStr::Null;
                };
                let len = second & NULL_TEXT;
                let start = first.to_le_bytes();
                match text_place(second) {
                    Some(place) => SharedStr::At {
                        start: place.start,
                        len: len as usize,
                        prefix: [start[0], start[1], start[2], start[3]],
                    },
                    None if len == NULL_TEXT => SharedStr::Null,
                    None => {
                        let mut bytes = [0; 12];
                        bytes[..8].copy_from_slice(&start);
                        bytes[8..].copy_from_slice(&((second >> 32) as u32).to_le_bytes());
                        SharedStr::Short(bytes, len as usize)
                    }
                }
            });
            return vector;
        }
        macro_rules! write {
            ($t:ty) => {{
                for (value, &slot) in vector.data_mut::<$t>().iter_mut().zip(slots) {
                    *value = words(slot)[0] as $t;
                }
            }};
        }
        match ty.physical_type() {
            PhysicalType::Int8 => write!(i8),
            PhysicalType::Int16 => write!(i16),
            PhysicalType::Int32 => write!(i32),
            PhysicalType::Int64 => write!(i64),
            PhysicalType::UInt8 => write!(u8),
            PhysicalType::UInt16 => write!(u16),
            PhysicalType::UInt32 => write!(u32),
            _ => write!(u64),
        }
        for (row, &slot) in slots.iter().enumerate() {
            if words(slot)[0] == NULL_KEY {
                vector.validity_mut().set_invalid(row);
            }
        }
        vector
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// States of aggregates that each have an input of their own, from word `at` on.
    fn cells(kinds: Vec<CellKind>, at: usize) -> Vec<Cell> {
        let kinds = kinds.into_iter().map(|kind| (kind, None::<usize>)).collect();
        Cell::side_by_side(kinds, at).0
    }

    /// The words of numbers, booleans and intervals order as they do, and they come back as they were, up to the ends of
    /// their ranges; of equal ones that are not the same, zeros of both signs and a month and 30 days, the first stays,
    /// and a NaN is the greatest number.
    #[test]
    fn values_come_back_from_their_words_in_order() {
        use pintaildb_common::comparison::DuckOrd;
        let doubles = [
            f64::NEG_INFINITY,
            f64::MIN,
            -1.5,
            -f64::MIN_POSITIVE,
            -0.0,
            0.0,
            5e-324,
            1.5,
            f64::MAX,
            f64::INFINITY,
            f64::NAN,
            -f64::NAN,
        ];
        let ends = |least: i64, most: i64| [least, -1, 0, 1, 30, most];
        let mut intervals = Vec::new();
        for months in ends(i32::MIN.into(), i32::MAX.into()) {
            for days in ends(i32::MIN.into(), i32::MAX.into()) {
                for micros in ends(i64::MIN, i64::MAX) {
                    intervals.push(Interval::new(months as i32, days as i32, micros));
                }
            }
        }
        for flip in [0, u64::MAX] {
            let beats = |order: std::cmp::Ordering| if flip == 0 { order.is_gt() } else { order.is_lt() };
            for a in doubles {
                let word = word_of_double(a) ^ flip;
                assert!(word != 0);
                let back = double_of_word(word ^ flip);
                assert!(back.to_bits() == a.to_bits() || back.is_nan() && a.is_nan());
                for b in doubles {
                    let mut most = word_of_double(b) ^ flip;
                    let before = most;
                    keep_greater(&mut most, word);
                    assert_eq!(most, if beats(a.duck_cmp(&b)) { word } else { before }, "{a} and {b}");
                }
            }
            for &a in &intervals {
                let words = words_of_interval(a).map(|word| word ^ flip);
                let back = interval_of_words(words.map(|word| word ^ flip));
                assert_eq!((back.months, back.days, back.micros), (a.months, a.days, a.micros));
                let mut none = [0; 2];
                keep_longer(&mut none, words);
                assert_eq!(none, words, "{a:?}");
                for &b in &intervals {
                    let before = words_of_interval(b).map(|word| word ^ flip);
                    let mut most = before;
                    keep_longer(&mut most, words);
                    assert_eq!(
                        most,
                        if beats(a.compare(b)) { words } else { before },
                        "{a:?} and {b:?}"
                    );
                }
            }
        }
    }

    /// Aggregates of the same column, which are given its values once and share states where those are the same, have
    /// what they have when each is given its own: whatever way the rows come, with NULLs and without.
    #[test]
    fn aggregates_of_a_column_share_its_values() {
        const ROWS: usize = 3000;
        for ty in [
            LogicalType::INTEGER,
            LogicalType::UBIGINT,
            LogicalType::DOUBLE,
            LogicalType::FLOAT,
            LogicalType::BOOLEAN,
            LogicalType::INTERVAL,
        ] {
            let extreme = |least| {
                let of = ExtremeOf { ty: ty.clone(), least };
                match ty.id() {
                    LogicalTypeId::Double | LogicalTypeId::Float => CellKind::Real(of),
                    LogicalTypeId::Boolean => CellKind::Boolean(of),
                    LogicalTypeId::Interval => CellKind::Interval(of),
                    _ => CellKind::Extreme(of),
                }
            };
            // with the column that each is of: the first of a column is a sum, a `min` or a `max`
            let kinds = match ty.id() {
                LogicalTypeId::Integer => vec![
                    (CellKind::Count, None),
                    (CellKind::Wide, Some(0)),
                    (extreme(true), Some(1)),
                    (CellKind::Wide, Some(0)),
                    (extreme(true), Some(0)),
                    (CellKind::Count, Some(1)),
                    (extreme(false), Some(0)),
                    (CellKind::Narrow, Some(1)),
                    (extreme(false), Some(1)),
                    (extreme(true), Some(1)),
                ],
                LogicalTypeId::UBigInt => vec![(extreme(false), Some(0)), (extreme(true), Some(0))],
                // (the sums and the least and greatest have the values in other words)
                LogicalTypeId::Double => vec![
                    (CellKind::Double, Some(0)),
                    (extreme(true), Some(0)),
                    (CellKind::Double, Some(0)),
                    (extreme(false), Some(1)),
                    (extreme(false), Some(0)),
                    (CellKind::Count, Some(1)),
                ],
                _ => vec![
                    (extreme(false), Some(0)),
                    (extreme(true), Some(1)),
                    (CellKind::Count, Some(0)),
                    (extreme(true), Some(0)),
                    (extreme(false), Some(0)),
                    (extreme(false), Some(1)),
                ],
            };
            let shape = KeyShape::new(&[LogicalType::BIGINT]).unwrap();
            let table = |shared: bool| {
                let kinds = kinds.iter().cloned();
                let kinds = kinds.map(|(kind, input)| (kind, input.filter(|_| shared))).collect();
                let (cells, stride) = Cell::side_by_side(kinds, 1 + shape.words);
                KeyTable {
                    rows: SlotRows {
                        words: vec![0; 2 * BLOCK * stride],
                        stride,
                        values: cells.iter().map(|_| Values::default()).collect(),
                        cells,
                    },
                    shape: shape.clone(),
                    groups: 0,
                    bytes: Vec::new(),
                    ids: Vec::new(),
                    spare: Vec::new(),
                    index: None,
                }
            };
            for with_nulls in [false, true] {
                let column = |of: usize| {
                    let number = |i: usize| (i * (of + 7919)) as i64 % 10_007 - if of == 0 { 5000 } else { 0 };
                    let mut column = match ty.id() {
                        LogicalTypeId::Integer => Vector::from_fn::<i32>(ty.clone(), ROWS, |i| number(i) as i32),
                        LogicalTypeId::UBigInt => Vector::from_fn::<u64>(ty.clone(), ROWS, |i| number(i) as u64),
                        LogicalTypeId::Double => Vector::from_fn::<f64>(ty.clone(), ROWS, |i| number(i) as f64 / 8.0),
                        LogicalTypeId::Float => Vector::from_fn::<f32>(ty.clone(), ROWS, |i| number(i) as f32 / 8.0),
                        LogicalTypeId::Boolean => Vector::from_fn::<bool>(ty.clone(), ROWS, |i| number(i) % 3 == 0),
                        _ => Vector::from_fn::<Interval>(ty.clone(), ROWS, |i| {
                            let number = number(i);
                            Interval::new((number % 5) as i32, (number % 200) as i32, number * 1_000_000_007)
                        }),
                    };
                    // some groups have no value at all
                    for i in (0..ROWS).filter(|i| with_nulls && (i % 500 < 20 || i % (of + 3) == 0)) {
                        column.validity_mut().set_invalid(i);
                    }
                    column
                };
                let columns = [column(0), column(1)];
                let inputs = || kinds.iter().map(|(_, input)| input.map(|input| &columns[input]));
                let key = Vector::from_fn::<i64>(LogicalType::BIGINT, ROWS, |i| (i % 500) as i64);
                let filled = |shared: bool| {
                    let mut keys = Keys::new(&shape);
                    assert!(keys.read([&key].into_iter(), ROWS, &mut Vec::new()));
                    let (mut all, mut other) = (table(shared), table(shared));
                    let mut values = all.row_values();
                    assert!(values.read(inputs(), ROWS));
                    assert_eq!(values.has_nulls(), with_nulls);
                    if shared {
                        let mut of_rows: Vec<(bool, usize, usize)> = kinds
                            .iter()
                            .filter(|(kind, _)| *kind != CellKind::Count)
                            .filter_map(|(kind, input)| input.map(|of| (kind.is_real(), of, kind.value_words())))
                            .collect();
                        of_rows.sort_unstable();
                        of_rows.dedup();
                        let words = of_rows.iter().map(|&(_, _, words)| words);
                        assert_eq!(values.width(), words.sum::<usize>());
                    }
                    let mut block = RowBlock {
                        nulls: with_nulls,
                        ..RowBlock::default()
                    };
                    for row in 0..ROWS {
                        block.words.extend(keys.columns().map(|column| column[row]));
                        block.words.extend(values.columns().map(|column| column[row]));
                        if with_nulls {
                            block.words.push(values.null_bits(row));
                        }
                    }
                    all.add(&block);
                    let rows: Vec<u32> = (0..ROWS as u32).filter(|row| row % 3 != 0).collect();
                    other.add_rows(&keys, &[], &values, &rows);
                    let of_group: Vec<u32> = (0..ROWS as u32).filter(|row| row % 500 == 33).collect();
                    other.add_to_group(&[keys.columns().next().unwrap()[33]], &[], &values, &of_group);
                    all.merge(&other);
                    // and as groups looked up elsewhere, whose rows are those that some aggregate had a value of
                    let slots = other.found();
                    let groups = column_of(&other, 0, &LogicalType::BIGINT, &slots);
                    assert!(keys.read([&groups].into_iter(), slots.len(), &mut Vec::new()));
                    let places: Vec<u32> = (0..slots.len() as u32).collect();
                    all.absorb(&keys, &[], &other.lists(&slots), &places);
                    // by slots that are known
                    let ids: Vec<u32> = (0..ROWS as u32).map(|row| row % 64).collect();
                    let mut by_slot = table(shared).rows;
                    assert!(by_slot.add(&ids, inputs()));
                    let halves = [by_slot, {
                        let mut half = table(shared).rows;
                        assert!(half.add(&ids, inputs()));
                        half
                    }];
                    let both = SlotRows::merged(&halves, 0..64);
                    let slots = all.found();
                    assert_eq!(slots.len(), 500);
                    let of_slots: Vec<u32> = (0..64).collect();
                    (all.rows.stride, slots.clone(), all.lists(&slots), both.lists(&of_slots))
                };
                let (shared, apart) = (filled(true), filled(false));
                assert!(shared.0 < apart.0 || ty.id() == LogicalTypeId::UBigInt);
                assert_eq!(shared.1, apart.1);
                assert_eq!(
                    format!("{:?}", shared.2),
                    format!("{:?}", apart.2),
                    "{ty}, NULLs: {with_nulls}"
                );
                assert_eq!(
                    format!("{:?}", shared.3),
                    format!("{:?}", apart.3),
                    "{ty}, NULLs: {with_nulls}"
                );
            }
        }
    }

    /// A key column of a table that may get more rows.
    fn column_of(table: &KeyTable, column: usize, ty: &LogicalType, slots: &[u32]) -> Vector {
        table.key_column(column, ty, slots, &SharedStrs::new(table.bytes.clone()))
    }

    #[test]
    fn keys_come_back_from_their_words_in_order() {
        for least in [true, false] {
            let of = |ty| ExtremeOf { ty, least };
            let signed = of(LogicalType::BIGINT);
            let keys: Vec<u128> = [i64::MIN, -1, 0, 1, i64::MAX]
                .iter()
                .map(|&value| (i128::from(value) as u128) ^ (1 << 127))
                .collect();
            let unsigned = of(LogicalType::UBIGINT);
            for (of, keys) in [(signed, keys), (unsigned, vec![0, 1, u128::from(u64::MAX)])] {
                let words: Vec<u64> = keys.iter().copied().map(words_of_keys(&of)).collect();
                assert!(words.is_sorted_by(|a, b| if least { a > b } else { a < b }));
                let back: Vec<u128> = words.iter().copied().map(keys_of_words(&of)).collect();
                assert_eq!(back, keys);
            }
        }
    }

    /// Groups kept one after another are those of a table of slots, with the same states: groups that were there before,
    /// of one row and of several, more than were expected, and NULLs that come late.
    #[test]
    fn packed_groups_are_those_of_a_table() {
        let least = ExtremeOf {
            ty: LogicalType::BIGINT,
            least: true,
        };
        let table = || KeyTable {
            rows: SlotRows {
                words: vec![0; 2 * BLOCK * 5],
                stride: 5,
                cells: cells(
                    vec![CellKind::Count, CellKind::Wide, CellKind::Extreme(least.clone())],
                    2,
                ),
                values: Vec::new(),
            },
            shape: KeyShape::new(&[LogicalType::BIGINT]).unwrap(),
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
            spare: Vec::new(),
            index: None,
        };
        // blocks of 256 rows: first of few keys, then of one each, some of which come again, the last with NULLs
        let block = |at: u64| {
            let nulls = at >= 190;
            let row = |row: u64| {
                let i = at * 256 + row;
                let key = if at < 6 { i % 100 } else { i - i % 3 % 2 };
                let null = u64::from(nulls && row.is_multiple_of(5));
                let value = if null == 1 {
                    0
                } else {
                    i.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                };
                let mut words = vec![key, value, value ^ !SIGN & (null.wrapping_sub(1))];
                if nulls {
                    words.push(null * 0b110);
                }
                words
            };
            RowBlock {
                words: (0..256).flat_map(row).collect(),
                nulls,
                bytes: Vec::new(),
            }
        };
        let blocks: Vec<RowBlock> = (0..200).map(block).collect();
        let (mut slots, mut packed) = (table(), table());
        slots.add_all(&blocks);
        packed.add_all(&blocks[..2]);
        packed.take_spare(vec![7; 1000]);
        packed.add_many(&blocks[2..]);
        assert!(packed.is_packed() && slots.index.is_none());
        let groups = |table: &KeyTable| {
            let found = table.found();
            let keys = column_of(table, 0, &LogicalType::BIGINT, &found);
            let lists = table.lists(&found);
            let [
                StateList::Counts(counts),
                StateList::IntegerSums(sums),
                StateList::Extremes(least, _),
            ] = &lists[..]
            else {
                panic!("{lists:?}");
            };
            let keys = keys.data::<i64>();
            let mut rows: Vec<_> = (0..found.len())
                .map(|i| (keys[i], counts[i], sums[i].sum, sums[i].count, least[i]))
                .collect();
            rows.sort_unstable();
            rows
        };
        assert!(packed.groups > 30_000);
        assert_eq!(groups(&packed), groups(&slots));
    }

    /// A table whose groups are one after another takes those of another table, and single keys, as any does.
    #[test]
    fn packed_groups_take_others() {
        let table = || KeyTable {
            rows: SlotRows {
                words: vec![0; 2 * BLOCK * 2],
                stride: 2,
                cells: cells(vec![CellKind::Count], 2),
                values: Vec::new(),
            },
            shape: KeyShape::new(&[LogicalType::BIGINT]).unwrap(),
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
            spare: Vec::new(),
            index: None,
        };
        let block = |at: u64| RowBlock {
            words: (at * 256..(at + 1) * 256).collect(),
            nulls: false,
            bytes: Vec::new(),
        };
        let blocks: Vec<RowBlock> = (0..200).map(block).collect();
        let (mut packed, mut other) = (table(), table());
        packed.add_many(&blocks);
        assert!(packed.is_packed());
        // half of its groups are there already
        other.add_all(&(100..300).map(block).collect::<Vec<_>>());
        packed.merge(&other);
        assert_eq!(packed.groups, 300 * 256);
        let mut groups: Vec<(u64, u64)> = packed.rows.words.chunks_exact(2).map(|row| (row[1], row[0])).collect();
        groups.sort_unstable();
        let expected: Vec<(u64, u64)> = (0..300 * 256)
            .map(|key| (key, if (100 * 256..200 * 256).contains(&key) { 2 } else { 1 }))
            .collect();
        assert!(groups == expected);
        // a table like it is any empty one, and not of as many slots as it has groups
        packed.add_all(&[block(1000)]);
        packed.add(&RowBlock {
            words: vec![1 << 40],
            ..RowBlock::default()
        });
        assert!(packed.is_packed() && !packed.groups.is_power_of_two());
        let mut like = packed.empty_like();
        assert!(like.rows.slots().is_power_of_two());
        like.add_all(&blocks);
        assert_eq!(like.groups, 200 * 256);
    }

    /// Rows with sums that leave 64 bits and the values zero stands for, added by two threads of which one had looked
    /// its groups up before and only one had NULLs, give the states the rows give one by one.
    #[test]
    fn states_side_by_side_are_those_of_the_rows() {
        let least = ExtremeOf {
            ty: LogicalType::BIGINT,
            least: true,
        };
        let rows = || SlotRows {
            words: vec![0; 4 * 4],
            stride: 4,
            cells: cells(
                vec![CellKind::Count, CellKind::Wide, CellKind::Extreme(least.clone())],
                1,
            ),
            values: (0..3).map(|_| Values::default()).collect(),
        };
        let values = [i64::MAX, i64::MAX, -5, i64::MIN];
        let ids = [1u32, 1, 2, 3];
        let column = Vector::from_fn::<i64>(LogicalType::BIGINT, 4, |i| values[i]);
        let mut with_nulls = column.clone();
        with_nulls.validity_mut().set_invalid(3);
        let mut first = rows();
        assert!(first.add(&ids, [None, Some(&column), Some(&column)].into_iter()));
        let mut second = rows();
        assert!(second.add(&ids, [None, Some(&with_nulls), Some(&with_nulls)].into_iter()));
        let looked_up = first.lists(&[2, 3]);
        assert!(second.absorb(&[(2, 0), (3, 1)], &looked_up));
        let nullable: Vec<bool> = second.nullable().collect();
        assert_eq!(nullable, [false, true, true]);
        first.make_nullable(&nullable);
        let merged = SlotRows::merged(&[first, second], 0..4);
        let seen: Vec<bool> = (0..4).map(|slot| merged.has_rows(slot)).collect();
        assert_eq!(seen, [false, true, true, true]);
        let key = |value: i64| Some((i128::from(value) as u128) ^ (1 << 127));
        let lists = merged.lists(&[1, 2, 3]);
        assert!(matches!(&lists[0], StateList::Counts(counts) if *counts == [4, 3, 3]));
        let sum = |sum, count| IntegerSum { sum, count };
        let sums = [
            sum(4 * i128::from(i64::MAX), 4),
            sum(-15, 3),
            sum(2 * i128::from(i64::MIN), 2),
        ];
        assert!(matches!(&lists[1], StateList::IntegerSums(list) if *list == sums));
        assert!(matches!(&lists[2], StateList::Extremes(keys, _) if *keys == [key(i64::MAX), key(-5), key(i64::MIN)]));
        // a group with no value at all has none
        let mut none = rows();
        with_nulls.validity_mut().set_invalid(0);
        assert!(none.add(&[1, 2, 2, 1], [None, Some(&with_nulls), Some(&with_nulls)].into_iter()));
        let lists = none.lists(&[1]);
        assert!(matches!(&lists[1], StateList::IntegerSums(list) if *list == [sum(0, 0)]));
        assert!(matches!(&lists[2], StateList::Extremes(keys, _) if *keys == [None]));
    }

    /// Rows with NULLs in keys and values, in blocks and as groups looked up before, through several growths, give the
    /// groups that a map of them has.
    #[test]
    fn a_key_table_has_the_groups_of_its_rows() {
        let of = ExtremeOf {
            ty: LogicalType::INTEGER,
            least: false,
        };
        let shape = KeyShape::new(&[LogicalType::BIGINT, LogicalType::UTINYINT]).unwrap();
        let table = || KeyTable {
            rows: SlotRows {
                words: vec![0; 2 * BLOCK * 5],
                stride: 5,
                cells: cells(vec![CellKind::Narrow, CellKind::Extreme(of.clone())], 3),
                values: Vec::new(),
            },
            shape: shape.clone(),
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
            spare: Vec::new(),
            index: None,
        };
        const ROWS: usize = 20_000;
        let key = |i: usize| ((i * 7919 % 5000) as i64 - 2500, (i % 3) as u8);
        let mut first = Vector::from_fn::<i64>(LogicalType::BIGINT, ROWS, |i| key(i).0);
        let second = Vector::from_fn::<u8>(LogicalType::UTINYINT, ROWS, |i| key(i).1);
        let mut value = Vector::from_fn::<i32>(LogicalType::INTEGER, ROWS, |i| i as i32 - 10_000);
        let sums = Vector::from_fn::<i64>(LogicalType::BIGINT, ROWS, |i| i as i64);
        for i in (0..ROWS).filter(|i| i % 5000 == 2500) {
            first.validity_mut().set_invalid(i);
        }
        for i in (0..ROWS).filter(|i| i % 4 == 1) {
            value.validity_mut().set_invalid(i);
        }
        let mut expected = std::collections::HashMap::<(Option<i64>, u8), (i64, u64, Option<i32>)>::new();
        for i in 0..ROWS {
            let (a, b) = key(i);
            let group = expected.entry(((i % 5000 != 2500).then_some(a), b)).or_default();
            group.0 += i as i64;
            group.1 += 1;
            group.2 = group.2.max((i % 4 != 1).then_some(i as i32 - 10_000));
        }
        let (mut keys, mut words) = (Keys::new(&shape), Vec::new());
        assert!(keys.read([&first, &second].into_iter(), ROWS, &mut Vec::new()));
        let mut table_of_rows = table();
        let mut values = table_of_rows.row_values();
        assert!(values.read([Some(&sums), Some(&value)].into_iter(), ROWS) && values.has_nulls());
        for row in 0..ROWS {
            words.extend(keys.columns().map(|column| column[row]));
            words.extend(values.columns().map(|column| column[row]));
            words.push(values.null_bits(row));
        }
        let half = ROWS / 2 * 5;
        let block = |words: &[u64]| RowBlock {
            words: words.to_vec(),
            nulls: true,
            bytes: Vec::new(),
        };
        table_of_rows.add(&block(&words[..half]));
        // the other half by way of another table, whose groups go over as ones looked up
        let mut other = table();
        other.add(&block(&words[half..]));
        let slots = other.found();
        let columns = [(0, LogicalType::BIGINT), (1, LogicalType::UTINYINT)];
        let mut keys = Keys::new(&shape);
        let vectors: Vec<Vector> = columns
            .iter()
            .map(|(column, ty)| column_of(&other, *column, ty, &slots))
            .collect();
        assert!(keys.read(vectors.iter(), slots.len(), &mut Vec::new()));
        let places: Vec<u32> = (0..slots.len() as u32).collect();
        table_of_rows.absorb(&keys, &[], &other.lists(&slots), &places);
        let slots = table_of_rows.found();
        assert_eq!((slots.len(), table_of_rows.groups), (expected.len(), expected.len()));
        let lists = table_of_rows.lists(&slots);
        let (StateList::NarrowSums(sums), StateList::Extremes(most, _)) = (&lists[0], &lists[1]) else {
            panic!("other lists");
        };
        let [first, second] = columns.map(|(column, ty)| column_of(&table_of_rows, column, &ty, &slots));
        for i in 0..slots.len() {
            let a = first.validity().is_valid(i).then(|| first.data::<i64>()[i]);
            let (sum, count, value) = expected[&(a, second.data::<u8>()[i])];
            assert_eq!(sums[i], IntegerSum { sum, count });
            assert_eq!(most[i], value.map(|value| (i128::from(value) as u128) ^ (1 << 127)));
        }
        // a value that has the word of a NULL is for another way
        let taken = Vector::from_fn::<u64>(LogicalType::UBIGINT, 1, |_| NULL_KEY);
        assert!(!read_key(&taken, 1, &mut Vec::new()));
    }

    /// Texts of every length around those kept in words, that differ in one byte anywhere or only in their length,
    /// with NULLs beside a number: each is one group, and comes back as it was.
    #[test]
    fn a_key_table_tells_texts_apart() {
        let mut texts: Vec<Option<Vec<u8>>> = vec![None];
        for len in 0..40 {
            texts.push(Some(vec![b'a'; len]));
            texts.push(Some(vec![0; len + 1]));
            for at in 0..len {
                let mut text = vec![b'a'; len];
                text[at] = b'b';
                texts.push(Some(text));
            }
        }
        texts.push(Some(vec![b'x'; 5000]));
        let types = [LogicalType::VARCHAR, LogicalType::INTEGER];
        let shape = KeyShape::new(&types).unwrap();
        let rows = texts.len() * 2;
        let mut column = Vector::new(LogicalType::VARCHAR, rows);
        for (row, text) in texts.iter().chain(&texts).enumerate() {
            match text {
                Some(text) => column.set_str(row, text),
                None => column.set_null(row, true),
            }
        }
        let number = Vector::from_fn::<i32>(LogicalType::INTEGER, rows, |row| (row / texts.len()) as i32);
        let mut keys = Keys::new(&shape);
        let mut long = Vec::new();
        assert!(keys.read([&column, &number].into_iter(), rows, &mut long));
        let mut table = KeyTable::new(std::iter::empty(), &[], shape, 0).unwrap();
        let (mut words, mut bytes) = (Vec::new(), Vec::new());
        for row in 0..rows {
            let mut key: Vec<u64> = keys.columns().map(|column| column[row]).collect();
            keys.shape().take_texts(&mut key, &long, &mut bytes);
            words.extend(key);
        }
        let block = RowBlock {
            words,
            nulls: false,
            bytes,
        };
        table.add(&block);
        table.add(&block);
        table.absorb(&keys, &long, &[], &(0..rows as u32).collect::<Vec<_>>());
        let slots = table.found();
        assert_eq!((slots.len(), table.groups), (rows, rows));
        let [column, number] = [0, 1].map(|i| column_of(&table, i, &types[i], &slots));
        let mut found: Vec<(i32, Option<Vec<u8>>)> = (0..rows)
            .map(|row| (number.data::<i32>()[row], column.str_at(row).map(<[u8]>::to_vec)))
            .collect();
        let mut expected: Vec<_> = (0..2)
            .flat_map(|i| texts.iter().map(move |text| (i, text.clone())))
            .collect();
        found.sort();
        expected.sort();
        assert!(found == expected);
    }

    /// Two tables put together have what one has of the rows of both, NULLs that only one of them saw included.
    #[test]
    fn merged_key_tables_have_the_groups_of_both() {
        let types = [LogicalType::VARCHAR, LogicalType::INTEGER];
        let shape = KeyShape::new(&types).unwrap();
        let table = || KeyTable {
            rows: SlotRows {
                words: vec![0; 2 * BLOCK * 8],
                stride: 8,
                cells: cells(vec![CellKind::Count, CellKind::Narrow, CellKind::Wide], 5),
                values: Vec::new(),
            },
            shape: shape.clone(),
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
            spare: Vec::new(),
            index: None,
        };
        // the key's words are its hash, the text's two and the number
        assert_eq!(shape.words(), 4);
        let block = |rows: std::ops::Range<usize>, nulls: bool| {
            let count = rows.len();
            let mut texts = Vector::new(LogicalType::VARCHAR, count);
            for (at, row) in rows.clone().enumerate() {
                let text = format!(
                    "{}{}",
                    if row % 2 == 0 { "a text of some length " } else { "" },
                    row % 700
                );
                texts.set_str(at, text.as_bytes());
            }
            let number = Vector::from_fn::<i32>(LogicalType::INTEGER, count, |at| (rows.start + at) as i32 % 3);
            let mut long = Vec::new();
            let mut keys = Keys::new(&shape);
            assert!(keys.read([&texts, &number].into_iter(), count, &mut long));
            let mut block = RowBlock {
                nulls,
                ..RowBlock::default()
            };
            for (at, row) in rows.enumerate() {
                let mut key: Vec<u64> = keys.columns().map(|column| column[at]).collect();
                keys.shape().take_texts(&mut key, &long, &mut block.bytes);
                block.words.extend(key);
                let null = nulls && row % 5 == 0;
                block
                    .words
                    .extend([if null { 0 } else { row as u64 }, (row as u64).wrapping_neg()]);
                if nulls {
                    block.words.push(u64::from(null) << 1);
                }
            }
            block
        };
        let (first, second) = (block(0..5000, false), block(4000..9000, true));
        let (mut all, mut one, mut other) = (table(), table(), table());
        all.add(&first);
        all.add(&second);
        one.add(&first);
        other.add(&second);
        let groups = |table: &KeyTable| {
            let slots = table.found();
            let [texts, numbers] = [0, 1].map(|i| column_of(table, i, &types[i], &slots));
            let lists = table.lists(&slots);
            let mut groups: Vec<String> = (0..slots.len())
                .map(|row| {
                    let states: Vec<String> = lists
                        .iter()
                        .map(|list| match list {
                            StateList::Counts(counts) => format!("{}", counts[row]),
                            StateList::NarrowSums(sums) => format!("{} {}", sums[row].sum, sums[row].count),
                            StateList::IntegerSums(sums) => format!("{} {}", sums[row].sum, sums[row].count),
                            _ => unreachable!(),
                        })
                        .collect();
                    format!("{:?} {} {states:?}", texts.str_at(row), numbers.data::<i32>()[row])
                })
                .collect();
            groups.sort();
            groups
        };
        let expected = groups(&all);
        let mut turned = table();
        turned.merge(&other);
        turned.merge(&one);
        one.merge(&other);
        assert!(groups(&one) == expected);
        assert!(groups(&turned) == expected);
        // and so do tables whose groups are one after another, from the start or after some rows
        let blocks: Vec<RowBlock> = (0..10).map(|at| block(at * 500..(at + 1) * 500, false)).collect();
        let later: Vec<RowBlock> = (8..18).map(|at| block(at * 500..(at + 1) * 500, true)).collect();
        let (mut packed, mut both) = (table(), table());
        packed.add_packed(&blocks);
        assert!(packed.is_packed());
        packed.merge(&other);
        assert!(groups(&packed) == expected);
        both.add_all(&blocks);
        both.add_packed(&later);
        assert!(both.is_packed() && groups(&both) == expected);
        let mut into = table();
        into.merge(&both);
        assert!(groups(&into) == expected);
    }
}
