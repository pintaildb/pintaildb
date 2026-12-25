//! Reading the rows of a chunk: DOUBLEs and lists of them, and which rows go to which state.

use std::ops::Range;

use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::kept_rows::KeptRows;
use pintaildb_core::execution::temporary::{Held, current};
use pintaildb_core::function::udf::UdfState;

use crate::moments::MAX_INPUTS;

/// The type of a list of inputs.
pub fn inputs_type() -> LogicalType {
    LogicalType::list(LogicalType::DOUBLE)
}

/// A row that counts.
pub struct Taken {
    /// the state it goes to
    pub of: usize,
    pub row: usize,
    /// where the values of its list are
    pub values: Range<usize>,
}

/// The rows of each state together.
pub fn by_state(taken: &mut [Taken]) -> impl Iterator<Item = &[Taken]> {
    if !taken.is_sorted_by_key(|taken| taken.of) {
        taken.sort_by_key(|taken| taken.of);
    }
    taken.chunk_by(|a, b| a.of == b.of)
}

/// The state of an aggregate, as what it is.
pub fn state_mut<T: 'static>(state: &mut UdfState) -> Result<&mut T> {
    state
        .downcast_mut()
        .ok_or_else(|| Error::new(ErrorKind::Internal, "a state of another aggregate"))
}

/// Counts `bytes` towards `memory_limit` until what it gives is dropped: for what a fit needs beside its states.
pub fn working_memory(bytes: usize) -> Result<Held> {
    let mut held = current().held(MemoryTag::HashTable);
    held.set(bytes, || {
        format!("could not allocate {bytes} bytes for the sums of a model")
    })?;
    Ok(held)
}

/// Takes the rows of a state for a fit, which uses them up; none if there are none. `used` is whether an earlier fit took
/// some: a window whose frame grows from row to row finishes one state again and again, and would get models of the newest
/// rows only.
pub fn take_rows(function: &str, rows: &mut KeptRows, used: &mut bool) -> Result<Option<KeptRows>> {
    if *used {
        return Err(invalid(format!(
            "{function}: a window whose frame grows from row to row would need a new fit for each row; leave out its ORDER BY, \
             or use GROUP BY"
        )));
    }
    if rows.rows() == 0 {
        return Ok(None);
    }
    *used = true;
    Ok(Some(std::mem::take(rows)))
}

/// Makes `values` the list of `row`, a row of `lists` not set before.
pub fn set_list(lists: &mut Vector, row: usize, values: &[f64]) {
    let from = lists.list_size();
    lists.set_list_size(from + values.len());
    lists.list_child_mut().data_mut::<f64>()[from..from + values.len()].copy_from_slice(values);
    lists.data_mut::<ListEntry>()[row] = ListEntry::new(from as u64, values.len() as u64);
}

/// Makes the list of `row`, not set before, one of `count` values, which are still to be set. Gives the place of the first.
pub fn add_list(lists: &mut Vector, row: usize, count: usize) -> usize {
    let from = lists.list_size();
    lists.set_list_size(from + count);
    lists.data_mut::<ListEntry>()[row] = ListEntry::new(from as u64, count as u64);
    from
}

/// The error of a value that is NaN or infinite: of an input, or of y.
pub fn not_finite(function: &str, input: Option<usize>, value: f64) -> Error {
    let what = input.map_or("y".to_string(), |input| format!("input {}", input + 1));
    invalid(format!(
        "{function}: {what} is {value}; leave such rows out, for example with FILTER (WHERE isfinite(...))"
    ))
}

pub fn different_lengths(function: &str, have: usize, got: usize) -> Error {
    invalid(format!(
        "{function}: the lists of inputs must all have the same length, got {have} and {got}"
    ))
}

pub fn invalid(message: String) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// The lists of DOUBLEs of a vector, by row.
pub struct Lists {
    entries: UnifiedFormat,
    values: UnifiedFormat,
    /// whether no value of any list is NULL
    all_valid: bool,
}

impl Lists {
    pub fn new(vector: &Vector, count: usize) -> Self {
        let mut vector = vector.clone();
        vector.flatten(count);
        let size = vector.list_size();
        let values = vector.list_child().to_unified(size);
        let all_valid = (0..size).all(|at| values.is_valid(at));
        Self {
            entries: vector.to_unified(count),
            values,
            all_valid,
        }
    }

    /// Where the values of the list of `row` are; `None` where it is NULL.
    pub fn entry(&self, row: usize) -> Option<Range<usize>> {
        if !self.entries.is_valid(row) {
            return None;
        }
        let entry = self.entries.data::<ListEntry>()[self.entries.sel.get(row)];
        Some(entry.offset as usize..(entry.offset + entry.length) as usize)
    }

    /// [`Self::entry`], and `None` too where the list has a NULL.
    pub fn range(&self, row: usize) -> Option<Range<usize>> {
        self.entry(row)
            .filter(|range| self.all_valid || range.clone().all(|at| self.values.is_valid(at)))
    }

    /// The values of the lists of `group` into `values`, by place in the list. Gives the length of the lists; `function` is
    /// for errors: for lists of different lengths, empty ones, and values that are not finite.
    pub fn columns(&self, function: &str, group: &[Taken], values: &mut Vec<f64>) -> Result<usize> {
        let inputs = group[0].values.len();
        match inputs {
            0 => return Err(invalid(format!("{function}: the list of inputs is empty"))),
            1..=MAX_INPUTS => {}
            _ => {
                return Err(invalid(format!(
                    "{function}: a list can have {MAX_INPUTS} inputs at most, got {inputs}"
                )));
            }
        }
        values.clear();
        values.resize(inputs * group.len(), 0.0);
        for (at, taken) in group.iter().enumerate() {
            if taken.values.len() != inputs {
                return Err(different_lengths(function, inputs, taken.values.len()));
            }
            for (input, from) in taken.values.clone().enumerate() {
                let value = self.value(from);
                if !value.is_finite() {
                    return Err(not_finite(function, Some(input), value));
                }
                values[input * group.len() + at] = value;
            }
        }
        Ok(inputs)
    }

    /// The value at a place of [`Self::entry`], `None` where it is NULL.
    pub fn double(&self, at: usize) -> Option<f64> {
        double(&self.values, at)
    }

    pub fn value(&self, at: usize) -> f64 {
        self.values.data::<f64>()[self.values.sel.get(at)]
    }
}

/// The DOUBLE of `row`, `None` where it is NULL.
pub fn double(values: &UnifiedFormat, row: usize) -> Option<f64> {
    values.is_valid(row).then(|| values.data::<f64>()[values.sel.get(row)])
}
