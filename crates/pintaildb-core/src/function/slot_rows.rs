//! The states of several aggregates by slot, side by side: a row of 64-bit words for each slot, with the rows the slot
//! had first and then the state of every aggregate, as the row layout of `TupleDataCollection` has them. With many
//! slots nearly every row of the input is a cache miss for each place its states are in, so one place is as fast for
//! five aggregates as for one, where a [`StateList`] each is five misses.
//!
//! The states are kept so that zero is a group before its first value, and a value that isn't there (NULL) changes
//! nothing as zero: sums as they are, a least value as the complement of its key, of which the greatest is kept. What
//! tells a NULL from a value are the rows less the NULLs, whose word an aggregate gets with its first NULL.

use super::aggregates::{AggregateFunction, AggregateKind, DoubleSum, ExtremeOf, IntegerSum, StateList};
use pintaildb_common::types::{LogicalType, PhysicalType};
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
}

impl CellKind {
    fn words(&self) -> usize {
        match self {
            Self::Count => 0,
            Self::Narrow | Self::Double | Self::Extreme(_) => 1,
            Self::Wide => 2,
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
            _ => None,
        }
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
    /// 1 for a row without a value, else 0; empty if every row has one
    nulls: Vec<u64>,
}

impl Values {
    /// Those of the first `count` rows of `input`; false if it isn't of a type `kind` reads.
    fn read(&mut self, kind: &CellKind, input: Option<&Vector>, count: usize) -> bool {
        self.words.clear();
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
        }
        // what a NULL has for a value is no value: zero changes nothing
        for (word, null) in self.words.iter_mut().zip(&self.nulls) {
            *word &= null.wrapping_sub(1);
        }
        true
    }
}

/// See the module.
#[derive(Debug)]
pub(crate) struct SlotRows {
    /// `stride` words a slot, the rows it had first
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
        let mut stride = 1;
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
            let at = cell.at;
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
            let rows = ids.iter().zip(&values.words[start..start + ids.len()]);
            match cell.kind {
                CellKind::Count => {}
                CellKind::Narrow => {
                    for (&id, &value) in rows {
                        let sum = &mut words[id as usize * stride + at];
                        *sum = sum.wrapping_add(value);
                    }
                }
                CellKind::Wide => {
                    for (&id, &value) in rows {
                        let at = id as usize * stride + at;
                        add_wide(&mut words[at..at + 2], value as i64 as i128 as u128);
                    }
                }
                CellKind::Double => {
                    for (&id, &value) in rows {
                        let sum = &mut words[id as usize * stride + at];
                        *sum = (f64::from_bits(*sum) + f64::from_bits(value)).to_bits();
                    }
                }
                CellKind::Extreme(_) => {
                    for (&id, &value) in rows {
                        let most = &mut words[id as usize * stride + at];
                        *most = (*most).max(value);
                    }
                }
            }
        }
    }

    /// Puts the states of groups that were looked up into the slots `ids`, a group each, with a list for each
    /// aggregate. False, with nothing done, for lists of other kinds than those they were in.
    pub fn absorb(&mut self, ids: &[u32], lists: &[StateList]) -> bool {
        let known = self.cells.iter().zip(lists).all(|(cell, list)| {
            matches!(
                (&cell.kind, list),
                (CellKind::Count, StateList::Counts(_))
                    | (CellKind::Narrow, StateList::NarrowSums(_))
                    | (CellKind::Wide, StateList::IntegerSums(_))
                    | (CellKind::Double, StateList::DoubleSums(_))
                    | (CellKind::Extreme(_), StateList::Extremes(..))
            )
        });
        if !known {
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
        let rows: Vec<u64> = (0..ids.len())
            .map(|i| {
                let most = lists.iter().filter_map(|list| counted(list, i)).max();
                most.unwrap_or(1).max(1)
            })
            .collect();
        let missing = |list: &StateList, i: usize| match list {
            StateList::Extremes(keys, _) if keys[i].is_some() => 0,
            list => rows[i] - counted(list, i).unwrap_or(0),
        };
        let nullable: Vec<bool> = lists
            .iter()
            .map(|list| (0..ids.len()).any(|i| missing(list, i) > 0))
            .collect();
        self.make_nullable(&nullable);
        let stride = self.stride;
        for (i, &id) in ids.iter().enumerate() {
            let row = &mut self.words[id as usize * stride..][..stride];
            row[0] += rows[i];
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
                    _ => {}
                }
                if let Some(nulls) = cell.nulls {
                    row[nulls] += missing(list, i);
                }
            }
        }
        true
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
                for cell in &first.cells {
                    let at = cell.at;
                    match cell.kind {
                        CellKind::Count => {}
                        CellKind::Narrow => to[at] = to[at].wrapping_add(from[at]),
                        CellKind::Wide => add_wide(&mut to[at..at + 2], wide(&from[at..at + 2])),
                        CellKind::Double => {
                            to[at] = (f64::from_bits(to[at]) + f64::from_bits(from[at])).to_bits();
                        }
                        CellKind::Extreme(_) => to[at] = to[at].max(from[at]),
                    }
                }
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
                }
            })
            .collect()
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
        assert!(second.absorb(&[2, 3], &looked_up));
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
}
