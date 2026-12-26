//! The states of groups that wait for the end of an aggregate and get no more rows: those of a run of rows in the order
//! of their group. A [`StateList`] keeps them ready for any more value, a sum of integers in 128 bits with a count in
//! 64, 32 bytes a group. Groups of a row or a few need a fraction of that, and what is not written needs no memory from
//! the system either.

use super::aggregates::{DoubleSum, ExtremeOf, IntegerSum, StateList};
use super::exact_sum::ExactSum;
use super::slot_rows::{is_signed, keys_of_words, words_of_keys};
use std::ops::Range;

/// The states of one aggregate for the groups of a run.
#[derive(Debug)]
pub(crate) enum RunStates {
    Packed(PackedStates),
    /// as they were, where they are of another kind or one of them doesn't fit
    List(StateList),
}

impl RunStates {
    /// All states as a list again.
    pub fn into_list(self) -> StateList {
        match self {
            Self::Packed(states) => states.range(0..states.len()),
            Self::List(list) => list,
        }
    }

    /// What they take, of a list that says so.
    pub fn bytes(&self) -> usize {
        match self {
            Self::Packed(states) => states.bytes(),
            Self::List(list) => list.listed_bytes().unwrap_or(0),
        }
    }
}

/// States without the bits that are the same for all of them.
#[derive(Debug)]
pub(crate) struct PackedStates {
    counts: Counts,
    values: Values,
    len: usize,
}

/// How many values each group had.
#[derive(Debug)]
enum Counts {
    Same(u64),
    Each(Vec<u32>),
}

#[derive(Debug)]
enum Values {
    /// a count has no more than that
    Nothing,
    Integers(Vec<i64>),
    Narrow(Vec<i64>),
    Doubles(Vec<ExactSum>),
    /// the least or greatest values of groups that all have one, as words ([`words_of_keys`])
    Extremes(Vec<u64>, ExtremeOf),
}

impl PackedStates {
    /// States `range` of `list`, if all of them fit.
    pub fn of(list: &StateList, range: Range<usize>) -> Option<Self> {
        let len = range.len();
        let (counts, values) = match list {
            StateList::Counts(counts) => {
                let counts = &counts[range];
                // (a count is never below zero, and one that is doesn't fit)
                (Counts::of(len, || counts.iter().map(|&n| n as u64))?, Values::Nothing)
            }
            StateList::IntegerSums(sums) => {
                let sums = &sums[range];
                let mut fit = true;
                let values = sums
                    .iter()
                    .map(|state| {
                        fit &= i128::from(state.sum as i64) == state.sum;
                        state.sum as i64
                    })
                    .collect();
                if !fit {
                    return None;
                }
                (
                    Counts::of(len, || sums.iter().map(|state| state.count))?,
                    Values::Integers(values),
                )
            }
            StateList::NarrowSums(sums) => {
                let sums = &sums[range];
                (
                    Counts::of(len, || sums.iter().map(|state| state.count))?,
                    Values::Narrow(sums.iter().map(|state| state.sum).collect()),
                )
            }
            StateList::DoubleSums(sums) => {
                let sums = &sums[range];
                (
                    Counts::of(len, || sums.iter().map(|state| state.count))?,
                    Values::Doubles(sums.iter().map(|state| state.sum).collect()),
                )
            }
            StateList::Extremes(keys, of) if is_signed(&of.ty).is_some() => {
                let word = words_of_keys(of);
                let words: Option<Vec<u64>> = keys[range].iter().map(|key| key.map(word)).collect();
                (Counts::Same(1), Values::Extremes(words?, of.clone()))
            }
            _ => return None,
        };
        Some(Self { counts, values, len })
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn bytes(&self) -> usize {
        let counts = match &self.counts {
            Counts::Same(_) => 0,
            Counts::Each(counts) => counts.capacity() * std::mem::size_of::<u32>(),
        };
        let values = match &self.values {
            Values::Nothing => 0,
            Values::Integers(values) | Values::Narrow(values) => values.capacity(),
            Values::Doubles(values) => values.capacity() * 4,
            Values::Extremes(words, _) => words.capacity(),
        };
        counts + values * std::mem::size_of::<u64>()
    }

    /// States `range` as a list.
    pub fn range(&self, range: Range<usize>) -> StateList {
        /// `make` of each value and its count
        fn with_counts<V: Copy, S>(
            counts: &Counts,
            values: &[V],
            range: Range<usize>,
            make: impl Fn(V, u64) -> S,
        ) -> Vec<S> {
            let values = values[range.clone()].iter();
            match counts {
                Counts::Same(count) => values.map(|&value| make(value, *count)).collect(),
                Counts::Each(counts) => values
                    .zip(&counts[range])
                    .map(|(&value, &count)| make(value, u64::from(count)))
                    .collect(),
            }
        }
        let counts = &self.counts;
        match &self.values {
            Values::Nothing => StateList::Counts(match counts {
                Counts::Same(count) => vec![*count as i64; range.len()],
                Counts::Each(counts) => counts[range].iter().map(|&count| i64::from(count)).collect(),
            }),
            Values::Integers(sums) => StateList::IntegerSums(with_counts(counts, sums, range, |sum, count| {
                let sum = i128::from(sum);
                IntegerSum { sum, count }
            })),
            Values::Narrow(sums) => {
                StateList::NarrowSums(with_counts(counts, sums, range, |sum, count| IntegerSum { sum, count }))
            }
            Values::Doubles(sums) => {
                StateList::DoubleSums(with_counts(counts, sums, range, |sum, count| DoubleSum { sum, count }))
            }
            Values::Extremes(words, of) => {
                let key = keys_of_words(of);
                let keys = words[range].iter().map(|&word| Some(key(word)));
                StateList::Extremes(keys.collect(), of.clone())
            }
        }
    }
}

impl Counts {
    /// The `len` counts `counts` gives, if they fit.
    fn of<I: Iterator<Item = u64>>(len: usize, counts: impl Fn() -> I) -> Option<Self> {
        let first = counts().next().unwrap_or(0);
        if counts().all(|count| count == first) {
            return Some(Self::Same(first));
        }
        let mut all = 0;
        let mut each = Vec::with_capacity(len);
        each.extend(counts().map(|count| {
            all |= count;
            count as u32
        }));
        (all <= u64::from(u32::MAX)).then_some(Self::Each(each))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::types::LogicalType;

    /// Packed states are the same states again, of a part as of all; those that don't fit are not packed.
    #[test]
    fn packed_states_are_those_of_the_list() {
        fn same(list: &StateList, bytes: usize) {
            for range in [0..4, 1..3, 2..2] {
                let packed = PackedStates::of(list, range.clone()).expect("they fit");
                assert_eq!(packed.len(), range.len());
                assert_eq!(
                    format!("{:?}", packed.range(0..range.len())),
                    format!("{:?}", list.range(range))
                );
            }
            let packed = PackedStates::of(list, 0..4).expect("they fit");
            assert_eq!(packed.bytes(), bytes);
            assert_eq!(format!("{:?}", packed.range(1..3)), format!("{:?}", list.range(1..3)));
            assert_eq!(
                format!("{:?}", RunStates::Packed(packed).into_list()),
                format!("{list:?}")
            );
        }
        let sums = |sums: [i128; 4], counts: [u64; 4]| {
            let states = sums.into_iter().zip(counts);
            StateList::IntegerSums(states.map(|(sum, count)| IntegerSum { sum, count }).collect())
        };
        let ends = [i128::from(i64::MIN), i128::from(i64::MAX), 0, -1];
        same(&StateList::Counts(vec![1; 4]), 0);
        same(&StateList::Counts(vec![1, 2, 0, 9]), 16);
        same(&sums(ends, [1; 4]), 32);
        same(&sums(ends, [1, 0, 3, u64::from(u32::MAX)]), 48);
        same(
            &StateList::NarrowSums(
                [(i64::MIN, 2), (0, 2), (i64::MAX, 2), (5, 2)]
                    .map(|(sum, count)| IntegerSum { sum, count })
                    .to_vec(),
            ),
            32,
        );
        same(
            &StateList::DoubleSums(
                [(0.5, 1), (-0.0, 1), (f64::INFINITY, 1), (1e300, 7)]
                    .map(|(sum, count)| DoubleSum {
                        sum: ExactSum::of(sum),
                        count,
                    })
                    .to_vec(),
            ),
            144,
        );
        for least in [false, true] {
            let words = |ty: LogicalType, words: [u64; 4]| {
                let of = ExtremeOf { ty, least };
                StateList::Extremes(words.iter().map(|&word| Some(keys_of_words(&of)(word))).collect(), of)
            };
            same(&words(LogicalType::BIGINT, [0, 1, u64::MAX, 1 << 63]), 32);
            same(&words(LogicalType::UBIGINT, [0, 1, u64::MAX, 1 << 63]), 32);
        }
        for list in [
            sums([0, i128::from(i64::MAX) + 1, 0, 0], [1; 4]),
            sums([0; 4], [1, 1 << 32, 1, 1]),
            StateList::Counts(vec![0, -1, 0, 0]),
            StateList::Extremes(
                vec![Some(1), None, Some(2), Some(3)],
                ExtremeOf {
                    ty: LogicalType::BIGINT,
                    least: true,
                },
            ),
        ] {
            assert!(PackedStates::of(&list, 0..4).is_none(), "{list:?}");
        }
    }
}
