//! The states of several aggregates by slot, side by side: a row of 64-bit words for each slot, with the rows the slot
//! had first and then the state of every aggregate, as the row layout of `TupleDataCollection` has them. With many
//! slots nearly every row of the input is a cache miss for each place its states are in, so one place is as fast for
//! five aggregates as for one, where a [`StateList`] each is five misses.
//!
//! The states are kept so that zero is a group before its first value, and a value that isn't there (NULL) changes
//! nothing as zero: sums as they are, a least value as the complement of its key, of which the greatest is kept. What
//! tells a NULL from a value are the rows less the NULLs, whose word an aggregate gets with its first NULL.

use super::aggregates::{AggregateFunction, AggregateKind, DoubleSum, ExtremeOf, IntegerSum, StateList, ValueList};
use pintaildb_common::types::{Interval, LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::vector::{SelectionVector, Vector};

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
}

#[derive(Debug, Clone, PartialEq)]
enum CellKind {
    /// a count: the rows less the NULLs, and no word of its own
    Count,
    /// a sum in 64 bits
    Narrow,
    /// a sum of 64-bit values in 128 bits, the low word first
    Wide,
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
            Self::Narrow | Self::Double | Self::Extreme(_) | Self::Real(_) | Self::Boolean(_) => 1,
            Self::Wide | Self::Interval(_) => 2,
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

/// What the words of a least value are those of a greatest with: their complement, of which the greatest is kept.
fn flip(of: &ExtremeOf) -> u64 {
    if of.least { u64::MAX } else { 0 }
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
fn is_signed(ty: &LogicalType) -> Option<bool> {
    use PhysicalType::*;
    match ty.physical_type() {
        Int8 | Int16 | Int32 | Int64 => Some(true),
        UInt8 | UInt16 | UInt32 | UInt64 => Some(false),
        _ => None,
    }
}

/// The word of a least or greatest value from its key in a [`StateList::Extremes`], and back.
fn word_of_key(of: &ExtremeOf, key: u128) -> u64 {
    let word = match is_signed(&of.ty) {
        Some(true) => (key ^ (1 << 127)) as u64 ^ SIGN,
        _ => key as u64,
    };
    if of.least { !word } else { word }
}

fn key_of_word(of: &ExtremeOf, word: u64) -> u128 {
    let word = if of.least { !word } else { word };
    match is_signed(&of.ty) {
        Some(true) => ((word ^ SIGN) as i64 as i128 as u128) ^ (1 << 127),
        _ => u128::from(word),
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
            CellKind::Real(of) => {
                let flip = flip(of);
                match input.physical_type() {
                    PhysicalType::Float => read!(f32, |value: f32| word_of_double(f64::from(value)) ^ flip),
                    PhysicalType::Double => read!(f64, |value: f64| word_of_double(value) ^ flip),
                    _ => return false,
                }
            }
            CellKind::Boolean(of) => {
                let flip = flip(of);
                match input.physical_type() {
                    PhysicalType::Bool => read!(bool, |value: bool| u64::from(value) ^ flip),
                    _ => return false,
                }
            }
            CellKind::Interval(of) => {
                if input.physical_type() != PhysicalType::Interval {
                    return false;
                }
                let flip = flip(of);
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
        functions: impl Iterator<Item = (&'a AggregateFunction, Option<&'a LogicalType>)>,
        states: &[StateList],
        slots: usize,
    ) -> Option<Self> {
        Self::with_keys(functions, states, slots, 0)
    }

    /// [`Self::new`] with room for a key of `keys` words in each slot.
    fn with_keys<'a>(
        functions: impl Iterator<Item = (&'a AggregateFunction, Option<&'a LogicalType>)>,
        states: &[StateList],
        slots: usize,
        keys: usize,
    ) -> Option<Self> {
        let mut stride = 1 + keys;
        let mut cells = Vec::with_capacity(states.len());
        for ((function, argument), states) in functions.zip(states) {
            let kind = CellKind::of(function, argument, states)?;
            let at = stride;
            stride += kind.words();
            cells.push(Cell { kind, at, nulls: None });
        }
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
        for (cell, &nullable) in self.cells.iter_mut().zip(nullable) {
            if nullable && cell.nulls.is_none() {
                cell.nulls = Some(self.stride);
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
            .all(|((values, cell), input)| values.read(&cell.kind, input, ids.len()));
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
                let at = cell.at;
                match (&cell.kind, list) {
                    (CellKind::Narrow, StateList::NarrowSums(sums)) => {
                        row[at] = row[at].wrapping_add(sums[i].sum as u64);
                    }
                    (CellKind::Wide, StateList::IntegerSums(sums)) => {
                        add_wide(&mut row[at..at + 2], sums[i].sum as u128);
                    }
                    (CellKind::Double, StateList::DoubleSums(sums)) => {
                        row[at] = (f64::from_bits(row[at]) + sums[i].sum).to_bits();
                    }
                    (CellKind::Extreme(of), StateList::Extremes(keys, _)) => {
                        if let Some(key) = keys[i] {
                            row[at] = row[at].max(word_of_key(of, key));
                        }
                    }
                    (CellKind::Real(of), StateList::Values(ValueList::Floats(values), _)) => {
                        if let Some(value) = values[i] {
                            keep_greater(&mut row[at], word_of_double(f64::from(value)) ^ flip(of));
                        }
                    }
                    (CellKind::Real(of), StateList::Values(ValueList::Doubles(values), _)) => {
                        if let Some(value) = values[i] {
                            keep_greater(&mut row[at], word_of_double(value) ^ flip(of));
                        }
                    }
                    (CellKind::Boolean(of), StateList::Values(ValueList::Booleans(values), _)) => {
                        if let Some(value) = values[i] {
                            row[at] = row[at].max(u64::from(value) ^ flip(of));
                        }
                    }
                    (CellKind::Interval(of), StateList::Values(ValueList::Intervals(values), _)) => {
                        if let Some(value) = values[i] {
                            let words = words_of_interval(value).map(|word| word ^ flip(of));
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
                            sum: f64::from_bits(row[at]),
                            count: count(row),
                        })
                        .collect(),
                    ),
                    CellKind::Extreme(of) => StateList::Extremes(
                        rows.map(|row| (count(row) > 0).then(|| key_of_word(of, row[at])))
                            .collect(),
                        of.clone(),
                    ),
                    CellKind::Real(of) => {
                        let values = rows.map(|row| (count(row) > 0).then(|| double_of_word(row[at] ^ flip(of))));
                        let list = match of.ty.physical_type() {
                            PhysicalType::Float => {
                                ValueList::Floats(values.map(|value| value.map(|value| value as f32)).collect())
                            }
                            _ => ValueList::Doubles(values.collect()),
                        };
                        StateList::Values(list, of.clone())
                    }
                    CellKind::Boolean(of) => {
                        let values = rows.map(|row| (count(row) > 0).then(|| row[at] ^ flip(of) == 1));
                        StateList::Values(ValueList::Booleans(values.collect()), of.clone())
                    }
                    CellKind::Interval(of) => {
                        let value = |row: &[u64]| interval_of_words([row[at] ^ flip(of), row[at + 1] ^ flip(of)]);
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
    for cell in cells {
        let at = cell.at;
        match cell.kind {
            CellKind::Count => {}
            CellKind::Narrow => to[at] = to[at].wrapping_add(from[at]),
            CellKind::Wide => add_wide(&mut to[at..at + 2], wide(&from[at..at + 2])),
            CellKind::Double => to[at] = (f64::from_bits(to[at]) + f64::from_bits(from[at])).to_bits(),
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
                let sum = &mut words[id as usize * stride + at];
                *sum = (f64::from_bits(*sum) + f64::from_bits(value)).to_bits();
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
                                    && a_bytes[place] == b_bytes[other]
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

    #[inline(always)]
    pub fn hash(&self, row: usize) -> u64 {
        self.shape.hash(|word| self.words[word][row])
    }

    /// By word, that of each row.
    pub fn columns(&self) -> impl Iterator<Item = &[u64]> {
        self.words.iter().map(Vec::as_slice)
    }

    pub fn shape(&self) -> &KeyShape {
        &self.shape
    }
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

/// The values of a chunk as the rows of a [`RowBlock`]: the states' values by aggregate, and whether any is NULL.
#[derive(Debug)]
pub(crate) struct RowValues {
    kinds: Vec<CellKind>,
    values: Vec<Values>,
}

impl RowValues {
    /// Those of `inputs` by aggregate, of `count` rows; false for an input of another type than its aggregate's.
    pub fn read<'a>(&mut self, inputs: impl Iterator<Item = Option<&'a Vector>>, count: usize) -> bool {
        self.values
            .iter_mut()
            .zip(&self.kinds)
            .zip(inputs)
            .all(|((values, kind), input)| values.read(kind, input, count))
    }

    pub fn has_nulls(&self) -> bool {
        self.values.iter().any(|values| !values.nulls.is_empty())
    }

    /// The words of each aggregate that has some, the second ones of values of two after the first.
    pub fn columns(&self) -> impl Iterator<Item = &[u64]> {
        self.kinds.iter().zip(&self.values).flat_map(|(kind, values)| {
            let words = [values.words.as_slice(), values.second.as_slice()];
            words.into_iter().take(kind.value_words())
        })
    }

    /// How many columns a row has.
    pub fn width(&self) -> usize {
        self.kinds.iter().map(CellKind::value_words).sum()
    }

    /// The aggregates that have no value in `row`, a bit each.
    pub fn null_bits(&self, row: usize) -> u64 {
        let bits = self.values.iter().enumerate();
        bits.fold(0, |bits, (i, values)| {
            bits | values.nulls.get(row).copied().unwrap_or(0) << i
        })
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
}

impl KeyTable {
    /// How many aggregates a table takes ([`RowValues::null_bits`]).
    const MAX_AGGREGATES: usize = 64;

    /// A table for keys of `shape` and aggregates as [`SlotRows::new`] takes them, with room for `groups`.
    pub fn new<'a>(
        functions: impl Iterator<Item = (&'a AggregateFunction, Option<&'a LogicalType>)>,
        states: &[StateList],
        shape: KeyShape,
        groups: usize,
    ) -> Option<Self> {
        if states.len() > Self::MAX_AGGREGATES {
            return None;
        }
        let slots = (groups * 2).next_power_of_two().max(2 * BLOCK);
        Some(Self {
            rows: SlotRows::with_keys(functions, states, slots, shape.words)?,
            shape,
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
        })
    }

    /// An empty one of the same kind and size.
    pub fn empty_like(&self) -> Self {
        Self {
            rows: SlotRows {
                words: vec![0; self.rows.words.len()],
                stride: self.rows.stride,
                cells: self.rows.cells.clone(),
                values: Vec::new(),
            },
            shape: self.shape.clone(),
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
        }
    }

    /// For a thread that reads rows for tables like this one.
    pub fn row_values(&self) -> RowValues {
        RowValues {
            kinds: self.rows.cells.iter().map(|cell| cell.kind.clone()).collect(),
            values: self.rows.cells.iter().map(|_| Values::default()).collect(),
        }
    }

    pub fn shape(&self) -> &KeyShape {
        &self.shape
    }

    pub fn bytes(&self) -> usize {
        self.rows.words.len() * std::mem::size_of::<u64>() + self.bytes.capacity()
    }

    pub fn takes(&self, lists: &[StateList]) -> bool {
        self.rows.takes(lists)
    }

    /// Adds the rows of `block`.
    pub fn add(&mut self, block: &RowBlock) {
        let values = self.rows.cells.iter().map(|cell| cell.kind.value_words());
        let width = self.shape.words + values.sum::<usize>() + usize::from(block.nulls);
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
            match (self.shape.texts, self.shape.words) {
                (true, _) => {
                    for row in rows.chunks_exact(width) {
                        let slot = self.find_texts(&row[..self.shape.words], &block.bytes);
                        self.ids.push(slot);
                    }
                }
                (false, 1) => self.find_numbers::<1>(rows, width),
                (false, 2) => self.find_numbers::<2>(rows, width),
                (false, 3) => self.find_numbers::<3>(rows, width),
                (false, _) => self.find_numbers::<4>(rows, width),
            }
            let stride = self.rows.stride;
            let mut from = self.shape.words;
            for (i, cell) in self.rows.cells.iter().enumerate() {
                let (ids, words) = (self.ids.iter().copied(), &mut self.rows.words);
                match cell.kind.value_words() {
                    0 => {}
                    1 => {
                        let column = rows[from..].iter().step_by(width).copied();
                        add_values(words, stride, cell, ids.zip(column));
                    }
                    _ => {
                        let values = rows.chunks_exact(width).map(|row| [row[from], row[from + 1]]);
                        add_intervals(words, stride, cell.at, ids.zip(values));
                    }
                }
                from += cell.kind.value_words();
                if let (Some(at), true) = (cell.nulls, block.nulls) {
                    for (&id, bits) in self.ids.iter().zip(rows[width - 1..].iter().step_by(width)) {
                        self.rows.words[id as usize * stride + at] += bits >> i & 1;
                    }
                }
            }
        }
    }

    /// Finds the slot of each of `rows`, of `width` words that start with a key of `K` numbers, and counts the row.
    fn find_numbers<const K: usize>(&mut self, rows: &[u64], width: usize) {
        for row in rows.chunks_exact(width) {
            let (key, _) = row.split_first_chunk::<K>().expect("a key and values");
            let slot = self.rows.find::<K>(key, &mut self.groups);
            self.rows.words[slot * self.rows.stride] += 1;
            self.ids.push(slot as u32);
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
        for &group in groups {
            for (word, column) in key.iter_mut().zip(&keys.words) {
                *word = column[group as usize];
            }
            // counts a row of it until its states are there: the slot is taken for the next key
            match (self.shape.texts, width) {
                (true, _) => {
                    bytes.clear();
                    self.shape.take_texts(&mut key, texts, &mut bytes);
                    let slot = self.find_texts(&key, &bytes);
                    self.ids.push(slot);
                }
                (false, 1) => self.find_numbers::<1>(&key, width),
                (false, 2) => self.find_numbers::<2>(&key, width),
                (false, 3) => self.find_numbers::<3>(&key, width),
                (false, _) => self.find_numbers::<4>(&key, width),
            }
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
            let nullable: Vec<bool> = values.values.iter().map(|values| !values.nulls.is_empty()).collect();
            self.rows.make_nullable(&nullable);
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
            match (self.shape.texts, width) {
                (true, _) => {
                    bytes.clear();
                    self.shape.take_texts(&mut key, texts, &mut bytes);
                    let slot = self.find_texts(&key, &bytes);
                    self.ids.push(slot);
                }
                (false, 1) => self.find_numbers::<1>(&key, width),
                (false, 2) => self.find_numbers::<2>(&key, width),
                (false, 3) => self.find_numbers::<3>(&key, width),
                (false, _) => self.find_numbers::<4>(&key, width),
            }
        }
        for (cell, values) in self.rows.cells.iter().zip(&values.values) {
            let ids = self.ids.iter().copied().zip(rows);
            if let Some(at) = cell.nulls
                && !values.nulls.is_empty()
            {
                for (id, &row) in ids.clone() {
                    self.rows.words[id as usize * stride + at] += values.nulls[row as usize];
                }
            }
            match cell.kind.value_words() {
                0 => {}
                1 => {
                    let rows = ids.map(|(id, &row)| (id, values.words[row as usize]));
                    add_values(&mut self.rows.words, stride, cell, rows);
                }
                _ => {
                    let value = |row: u32| [values.words[row as usize], values.second[row as usize]];
                    add_intervals(
                        &mut self.rows.words,
                        stride,
                        cell.at,
                        ids.map(|(id, &row)| (id, value(row))),
                    );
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
            match (self.shape.texts, width) {
                (true, _) => {
                    let slot = self.find_texts(key, &other.bytes);
                    self.ids.push(slot);
                }
                (false, 1) => self.find_numbers::<1>(key, width),
                (false, 2) => self.find_numbers::<2>(key, width),
                (false, 3) => self.find_numbers::<3>(key, width),
                (false, _) => self.find_numbers::<4>(key, width),
            }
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
        let slots = self.rows.slots();
        if (self.groups + more) * 2 <= slots {
            return;
        }
        let stride = self.rows.stride;
        let slots = ((self.groups + more) * 2).next_power_of_two().max(slots * 2);
        let before = std::mem::replace(&mut self.rows.words, vec![0; slots * stride]);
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

    /// The values of column `column` of the keys in `slots`, which is of type `ty`.
    pub fn key_column(&self, column: usize, ty: &LogicalType, slots: &[u32]) -> Vector {
        let mut vector = Vector::new(ty.clone(), slots.len().max(1));
        let at = 1 + self.shape.starts[column];
        let words = |slot: u32| &self.rows.words[slot as usize * self.rows.stride + at..];
        if self.shape.kinds[column] == KeyKind::Text {
            vector.write_strs(slots.len(), |row, text| {
                let &[first, second, ..] = words(slots[row]) else {
                    return false;
                };
                let len = second & NULL_TEXT;
                match text_place(second) {
                    Some(place) => text.extend_from_slice(&self.bytes[place]),
                    None if len == NULL_TEXT => return false,
                    None => {
                        text.extend_from_slice(&first.to_le_bytes());
                        text.extend_from_slice(&(second >> 32).to_le_bytes());
                    }
                }
                text.truncate(len as usize);
                true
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
                let words: Vec<u64> = keys.iter().map(|&key| word_of_key(&of, key)).collect();
                assert!(words.is_sorted_by(|a, b| if least { a > b } else { a < b }));
                let back: Vec<u128> = words.iter().map(|&word| key_of_word(&of, word)).collect();
                assert_eq!(back, keys);
            }
        }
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

    /// Rows with sums that leave 64 bits and the values zero stands for, added by two threads of which one had looked
    /// its groups up before and only one had NULLs, give the states the rows give one by one.
    #[test]
    fn states_side_by_side_are_those_of_the_rows() {
        let least = ExtremeOf {
            ty: LogicalType::BIGINT,
            least: true,
        };
        let cell = |kind, at| Cell { kind, at, nulls: None };
        let rows = || SlotRows {
            words: vec![0; 4 * 4],
            stride: 4,
            cells: vec![
                cell(CellKind::Count, 1),
                cell(CellKind::Wide, 1),
                cell(CellKind::Extreme(least.clone()), 3),
            ],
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
        let cell = |kind, at| Cell { kind, at, nulls: None };
        let shape = KeyShape::new(&[LogicalType::BIGINT, LogicalType::UTINYINT]).unwrap();
        let table = || KeyTable {
            rows: SlotRows {
                words: vec![0; 2 * BLOCK * 5],
                stride: 5,
                cells: vec![cell(CellKind::Narrow, 3), cell(CellKind::Extreme(of.clone()), 4)],
                values: Vec::new(),
            },
            shape: shape.clone(),
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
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
            .map(|(column, ty)| other.key_column(*column, ty, &slots))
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
        let [first, second] = columns.map(|(column, ty)| table_of_rows.key_column(column, &ty, &slots));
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
        let [column, number] = [0, 1].map(|i| table.key_column(i, &types[i], &slots));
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
        let cells = || {
            let cell = |kind, at| Cell { kind, at, nulls: None };
            vec![
                cell(CellKind::Count, 5),
                cell(CellKind::Narrow, 5),
                cell(CellKind::Wide, 6),
            ]
        };
        let table = || KeyTable {
            rows: SlotRows {
                words: vec![0; 2 * BLOCK * 8],
                stride: 8,
                cells: cells(),
                values: Vec::new(),
            },
            shape: shape.clone(),
            groups: 0,
            bytes: Vec::new(),
            ids: Vec::new(),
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
            let [texts, numbers] = [0, 1].map(|i| table.key_column(i, &types[i], &slots));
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
    }
}
