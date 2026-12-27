//! `combine_aggr` of the exported states that buffer what their rows gave, which combine by putting one after the
//! other: the lists of `list`, `lttb`, of the quantiles and of aggregates with ORDER BY, and the text of `string_agg`. Each
//! state goes behind those its group has, so that the time is that of the values in them, not of all combined so far.

use super::aggregates::{AggregateKind, AggregateState, MAX_REPEATED_ROWS, state_failure, state_function};
use super::holistic::Holistic;
use super::kept::{Joined, KeptColumn, KeptData};
use pintaildb_common::types::{ListEntry, LogicalType, PhysicalType};
use pintaildb_common::vector::{SelectionVector, StringCopy, Vector};
use pintaildb_common::{Error, ErrorKind, Result};

/// How many values of nested types are copied at once at most.
const COPIED: usize = 1 << 16;

/// The states that combine one after the other.
pub(super) enum BufferedStates {
    Lists {
        /// the NULLs of a quantile's list are an error (`reject_null_elements`)
        nulls: bool,
        /// a list without values stays one, rather than the empty state (NULL)
        empty: bool,
    },
    /// of `string_agg`, with this separator
    Texts(Vec<u8>),
}

/// The values of nested types that the states of a group had.
#[derive(Debug, Clone)]
pub struct NestedValues {
    values: Vector,
    len: usize,
}

impl NestedValues {
    fn new(ty: &LogicalType) -> Self {
        Self {
            values: Vector::new(ty.clone(), 0),
            len: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    fn add(&mut self, source: &Vector, rows: Vec<u32>) {
        let count = rows.len();
        let rows = SelectionVector::from_vec(rows);
        self.values.copy_from(source, &rows, count, self.len, StringCopy::Deep);
        self.len += count;
    }

    pub fn append(&mut self, other: &Self) {
        self.values
            .copy_range_from(&other.values, 0, other.len, self.len, StringCopy::Reference);
        self.len += other.len;
    }

    /// The values into `child`, from its row `at` on, which has room for them.
    pub fn write(&self, child: &mut Vector, at: usize) {
        child.copy_range_from(&self.values, 0, self.len, at, StringCopy::Reference);
    }
}

impl BufferedStates {
    /// Those of type `ty`; `None` for the states that combine in another way.
    pub fn of(ty: &LogicalType) -> Result<Option<Self>> {
        use Holistic::*;
        if !ty.is_aggregate_state() {
            return Ok(None);
        }
        let states = if !ty.aggregate_state_orders().is_empty() {
            Self::Lists {
                nulls: true,
                empty: true,
            }
        } else {
            match state_function(ty)?.kind {
                AggregateKind::List | AggregateKind::Holistic(Lttb) => Self::Lists {
                    nulls: true,
                    empty: false,
                },
                AggregateKind::Holistic(QuantileCont | QuantileDisc | Median | Mad) => Self::Lists {
                    nulls: false,
                    empty: false,
                },
                AggregateKind::Holistic(StringAgg) => {
                    Self::Texts(super::holistic_states::separator_of(ty.aggregate_state_constants())?.into_bytes())
                }
                _ => return Ok(None),
            }
        };
        let physical = match states {
            Self::Lists { .. } => PhysicalType::List,
            Self::Texts(_) => PhysicalType::Varchar,
        };
        Ok((ty.physical_type() == physical).then_some(states))
    }

    /// Puts the first `count` states of `input` that `rows` names, as a row, its group and how often it counts, behind
    /// those of their groups.
    pub fn add(
        &self,
        input: &Vector,
        count: usize,
        rows: &[(usize, usize, u64)],
        states: &mut [AggregateState],
    ) -> Result<()> {
        match self {
            Self::Texts(separator) => add_texts(separator, input, count, rows, states),
            Self::Lists { nulls, empty } => add_lists(*nulls, *empty, input, count, rows, states),
        }
    }
}

fn overflow() -> Error {
    Error::new(ErrorKind::OutOfRange, "Overflow in aggregate state combine")
}

fn add_texts(
    separator: &[u8],
    input: &Vector,
    count: usize,
    rows: &[(usize, usize, u64)],
    states: &mut [AggregateState],
) -> Result<()> {
    let texts = input.to_unified(count);
    for &(row, group, times) in rows {
        if !texts.is_valid(row) || times == 0 {
            continue;
        }
        let text = texts.str_at(row);
        let mut left = times - 1;
        let joined = match &mut states[group] {
            AggregateState::Joined(joined) => {
                joined.push(separator, text);
                joined
            }
            state => {
                *state = AggregateState::Joined(Joined::new(separator, text));
                let AggregateState::Joined(joined) = state else {
                    return Err(state_failure());
                };
                joined
            }
        };
        let width = separator.len() + text.len();
        if width == 0 {
            continue;
        }
        // (a text is no longer than what 32 bits count)
        if left.saturating_mul(width as u64) > u64::from(u32::MAX) {
            return Err(overflow());
        }
        while left > 0 {
            joined.push(separator, text);
            left -= 1;
        }
    }
    Ok(())
}

fn add_lists(
    nulls: bool,
    empty: bool,
    input: &Vector,
    count: usize,
    rows: &[(usize, usize, u64)],
    states: &mut [AggregateState],
) -> Result<()> {
    if rows.is_empty() {
        return Ok(());
    }
    let mut lists = input.clone();
    lists.flatten(count);
    let entries = lists.data::<ListEntry>();
    let child = lists.list_child();
    let values = child.to_unified(lists.list_size());
    let all_valid = values.validity.all_valid();
    let taken = |row: usize, times: u64| -> Result<Option<std::ops::Range<usize>>> {
        if times == 0 || !lists.validity().is_valid(row) {
            return Ok(None);
        }
        let entry = entries[row];
        let range = entry.offset as usize..(entry.offset + entry.length) as usize;
        if !nulls && !all_valid && range.clone().any(|at| !values.is_valid(at)) {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Invalid aggregate state - the list cannot contain NULL values",
            ));
        }
        if times > 1 && u128::from(entry.length) * u128::from(times) > MAX_REPEATED_ROWS {
            return Err(overflow());
        }
        Ok((empty || !range.is_empty()).then_some(range))
    };
    let physical = child.physical_type();
    if KeptData::keeps(physical) {
        for &(row, group, times) in rows {
            let Some(range) = taken(row, times)? else { continue };
            let state = &mut states[group];
            if let AggregateState::Rows(_) = state {
                let column = KeptColumn::new(child.logical_type()).ok_or_else(state_failure)?;
                *state = AggregateState::Listed(Box::new(column));
            }
            let AggregateState::Listed(column) = state else {
                return Err(state_failure());
            };
            // (many times no value are none)
            let times = if range.is_empty() { 0 } else { times };
            for _ in 0..times {
                column.extend(&values, range.clone());
            }
        }
        return Ok(());
    }
    // nested values are copied for all states of a group at once, in the order they came
    let mut order: Vec<usize> = (0..rows.len()).collect();
    order.sort_by_key(|&at| rows[at].1);
    for of_group in order.chunk_by(|&a, &b| rows[a].1 == rows[b].1) {
        let state = &mut states[rows[of_group[0]].1];
        let mut copied = Vec::new();
        for &at in of_group {
            let (row, _, times) = rows[at];
            let Some(range) = taken(row, times)? else { continue };
            if let AggregateState::Rows(_) = state {
                *state = AggregateState::Nested(Box::new(NestedValues::new(child.logical_type())));
            }
            let AggregateState::Nested(nested) = state else {
                return Err(state_failure());
            };
            let times = if range.is_empty() { 0 } else { times };
            for _ in 0..times {
                copied.extend(range.clone().map(|at| at as u32));
                if copied.len() >= COPIED {
                    nested.add(child, std::mem::take(&mut copied));
                }
            }
        }
        if let AggregateState::Nested(nested) = state
            && !copied.is_empty()
        {
            nested.add(child, copied);
        }
    }
    Ok(())
}
