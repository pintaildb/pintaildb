// Ported from `InternalApproxTopKState` and `ApproxTopKOperation` of
// cpp-baseline/extension/core_functions/aggregate/holistic/approx_top_k.cpp @ rust-port-baseline
//
//! The state `approx_top_k` exports: up to three times as many values as it is asked for, each with its count, and a
//! filter that counts the values it does not keep, by their hashes ("A parallel space saving algorithm for frequent
//! items and the Hurwitz zeta distribution", with the filter of "Estimating Top-k Destinations in Data Streams"). An
//! aggregate that does not export its state counts all its values instead, and is exact.

use super::aggregates::value_keys;
use pintaildb_common::hash::hash_bytes;
use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::Vector;
use pintaildb_common::{Error, ErrorKind, Result};
use std::collections::HashMap;
use std::sync::Arc;

const MAX_K: u64 = 1_000_000;
const MONITORED_VALUES_RATIO: usize = 3;
const FILTER_RATIO: usize = 8;

/// `ApproxTopKValue`
#[derive(Debug, Clone)]
struct Counted {
    value: Value,
    key: Arc<[u8]>,
    hash: u64,
    count: u64,
    /// where it is in [`TopK::order`]
    rank: usize,
}

#[derive(Debug, Clone)]
pub struct TopK {
    k: usize,
    values: Vec<Counted>,
    /// the positions of the values, the one with the highest count first
    order: Vec<usize>,
    positions: HashMap<Arc<[u8]>, usize>,
    filter: Vec<u64>,
}

fn invalid(message: &str) -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        format!("Invalid approx_top_k state - {message}"),
    )
}

fn overflow() -> Error {
    Error::new(ErrorKind::OutOfRange, "Overflow in aggregate state combine")
}

/// What the values are told apart by, and hashed: the bytes of a text, the sort key of any other value.
fn keys_of(values: &[Value], ty: &LogicalType) -> Result<Vec<Vec<u8>>> {
    if ty.id() == LogicalTypeId::Varchar {
        return values
            .iter()
            .map(|value| match value.data() {
                ValueData::Bytes(text) => Ok(text.clone()),
                _ => Ok(value.try_to_string()?.into_bytes()),
            })
            .collect();
    }
    let mut vector = Vector::new(ty.clone(), values.len().max(1));
    for (row, value) in values.iter().enumerate() {
        vector.set_value(row, value)?;
    }
    value_keys(&vector, values.len())
}

fn unsigned(value: &Value) -> Result<u64> {
    value
        .as_i128()
        .and_then(|value| u64::try_from(value).ok())
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "Invalid aggregate state"))
}

impl TopK {
    pub fn new(k: u64) -> Result<Self> {
        if k > MAX_K {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Requested 'k' ({k}) is bigger than accepted max ({MAX_K})"),
            ));
        }
        let k = k as usize;
        Ok(Self {
            k,
            values: Vec::new(),
            order: Vec::new(),
            positions: HashMap::new(),
            filter: vec![0; (k * MONITORED_VALUES_RATIO * FILTER_RATIO).next_power_of_two()],
        })
    }

    fn capacity(&self) -> usize {
        self.k * MONITORED_VALUES_RATIO
    }

    fn slot(&self, hash: u64) -> usize {
        hash as usize & (self.filter.len() - 1)
    }

    /// The count every value that is not kept has at most.
    fn least(&self) -> u64 {
        match self.order.last() {
            Some(&last) if self.values.len() >= self.capacity() => self.values[last].count,
            _ => 0,
        }
    }

    /// `ApproxTopKOperation::Operation` for each of `values`, which are not NULL and of one type.
    pub fn add(&mut self, values: &[Value]) -> Result<()> {
        let Some(first) = values.first() else {
            return Ok(());
        };
        for (value, key) in values.iter().zip(keys_of(values, first.logical_type())?) {
            match self.positions.get(key.as_slice()) {
                Some(&at) => self.increment(at, 1)?,
                None => self.insert_or_replace(value, key.as_slice(), hash_bytes(&key), 1)?,
            }
        }
        Ok(())
    }

    /// `InsertOrReplaceEntry`
    fn insert_or_replace(&mut self, value: &Value, key: &[u8], hash: u64, increment: u64) -> Result<()> {
        let key: Arc<[u8]> = key.into();
        if self.values.len() < self.capacity() {
            let at = self.values.len();
            self.values.push(Counted {
                value: value.clone(),
                key: key.clone(),
                hash,
                count: 0,
                rank: self.order.len(),
            });
            self.order.push(at);
            self.positions.insert(key, at);
            return self.increment(at, increment);
        }
        let Some(&at) = self.order.last() else {
            return Ok(());
        };
        // the filter counts the value until it may have more than the one kept with the fewest
        let count = self.values[at].count;
        let slot = self.slot(hash);
        let filtered = self.filter[slot].checked_add(increment).ok_or_else(overflow)?;
        if filtered < count {
            self.filter[slot] = filtered;
            return Ok(());
        }
        let replaced = self.slot(self.values[at].hash);
        self.filter[replaced] = count;
        let entry = &mut self.values[at];
        self.positions.remove(&entry.key);
        (entry.value, entry.key, entry.hash) = (value.clone(), key.clone(), hash);
        self.positions.insert(key, at);
        self.increment(at, increment)
    }

    /// `IncrementCount`
    fn increment(&mut self, at: usize, increment: u64) -> Result<()> {
        let count = self.values[at].count.checked_add(increment).ok_or_else(overflow)?;
        self.values[at].count = count;
        let mut rank = self.values[at].rank;
        while rank > 0 && count > self.values[self.order[rank - 1]].count {
            let passed = self.order[rank - 1];
            self.values[passed].rank = rank;
            self.order[rank] = passed;
            rank -= 1;
        }
        self.order[rank] = at;
        self.values[at].rank = rank;
        Ok(())
    }

    /// `ApproxTopKOperation::Combine`
    pub fn combine(&mut self, source: &TopK) -> Result<()> {
        if source.values.is_empty() {
            return Ok(());
        }
        if self.values.is_empty() {
            *self = Self::new(source.k as u64)?;
        } else if self.k != source.k {
            return Err(Error::not_implemented(
                "Approx Top K - cannot combine approx_top_K with different k values. K values must be the same for all \
                 entries within the same group",
            ));
        }
        let (least_source, least) = (source.least(), self.least());
        for rank in 0..self.order.len() {
            let at = self.order[rank];
            let increment = match source.positions.get(&self.values[at].key) {
                Some(&other) => source.values[other].count,
                None => least_source,
            };
            if increment > 0 {
                self.increment(at, increment)?;
            }
        }
        for &other in &source.order {
            let entry = &source.values[other];
            if self.positions.contains_key(&entry.key) {
                continue;
            }
            let count = entry.count.checked_add(least).ok_or_else(overflow)?;
            let increment = if self.values.len() >= self.capacity() {
                let current = self.least();
                if count <= current {
                    continue;
                }
                count - current
            } else {
                count
            };
            self.insert_or_replace(&entry.value, &entry.key, entry.hash, increment)?;
        }
        for (count, other) in self.filter.iter_mut().zip(&source.filter) {
            *count = count.checked_add(*other).ok_or_else(overflow)?;
        }
        Ok(())
    }

    /// `ApproxTopKFinalize`: the values with the highest counts; `None` before the first.
    pub fn top(&self) -> Option<Vec<Value>> {
        let top = self.order.iter().take(self.k);
        (!self.values.is_empty()).then(|| top.map(|&at| self.values[at].value.clone()).collect())
    }

    /// About what it takes in memory.
    pub fn bytes_of(k: usize) -> usize {
        let values = k * MONITORED_VALUES_RATIO;
        values * (std::mem::size_of::<Counted>() + 96)
            + (values * FILTER_RATIO).next_power_of_two() * std::mem::size_of::<u64>()
    }

    /// `ApproxTopKGetStateType`
    pub fn layout(value: &LogicalType) -> LogicalType {
        let entry = LogicalType::struct_type(vec![
            ("value".into(), value.clone()),
            ("count".into(), LogicalType::UBIGINT),
        ]);
        LogicalType::struct_type(vec![
            ("k".into(), LogicalType::UBIGINT),
            ("values".into(), LogicalType::list(entry)),
            ("filter".into(), LogicalType::list(LogicalType::UBIGINT)),
        ])
    }

    /// `ApproxTopKExportState`, as a value of the layout `ty`; NULL without values.
    pub fn write(&self, ty: &LogicalType) -> Result<Value> {
        if self.values.is_empty() {
            return Ok(Value::null(ty.clone()));
        }
        let layout = ty.state_layout();
        let [_, (_, values), (_, filter)] = layout.struct_children() else {
            return Err(Error::new(ErrorKind::InvalidInput, "Invalid aggregate state"));
        };
        let entry = values.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
        let entries = self
            .order
            .iter()
            .map(|&at| {
                let counted = &self.values[at];
                let fields = vec![counted.value.clone(), Value::ubigint(counted.count)];
                Value::new(entry.clone(), ValueData::Struct(fields))
            })
            .collect::<Result<Vec<_>>>()?;
        let counts = self.filter.iter().map(|&count| Value::ubigint(count)).collect();
        let fields = vec![
            Value::ubigint(self.k as u64),
            Value::new(values.clone(), ValueData::List(entries))?,
            Value::new(filter.clone(), ValueData::List(counts))?,
        ];
        Value::new(ty.clone(), ValueData::Struct(fields))
    }

    /// `ApproxTopKImportState`: the state a value of the layout that is not NULL holds.
    pub fn read(state: &Value) -> Result<Self> {
        let ValueData::Struct(fields) = state.data() else {
            return Err(invalid("the k, values and filter cannot be NULL"));
        };
        let [k, values, filter] = fields.as_slice() else {
            return Err(invalid("the k, values and filter cannot be NULL"));
        };
        let (ValueData::List(entries), ValueData::List(counts), false) = (values.data(), filter.data(), k.is_null())
        else {
            return Err(invalid("the k, values and filter cannot be NULL"));
        };
        let mut state = Self::new(unsigned(k)?)?;
        if entries.len() > state.capacity() || counts.len() != state.filter.len() {
            return Err(invalid("the values/filter sizes do not match the k value"));
        }
        let mut read = Vec::with_capacity(entries.len());
        for entry in entries {
            let ValueData::Struct(fields) = entry.data() else {
                return Err(invalid("the state values cannot be NULL"));
            };
            let [value, count] = fields.as_slice() else {
                return Err(invalid("the state values cannot be NULL"));
            };
            if value.is_null() {
                return Err(invalid("the state values cannot be NULL"));
            }
            read.push((value, count));
        }
        let values: Vec<Value> = read.iter().map(|(value, _)| (*value).clone()).collect();
        let keys = match values.first() {
            Some(first) => keys_of(&values, first.logical_type())?,
            None => Vec::new(),
        };
        for (at, (value, key)) in values.into_iter().zip(keys).enumerate() {
            let hash = hash_bytes(&key);
            let key: Arc<[u8]> = key.into();
            if state.positions.insert(key.clone(), at).is_some() {
                return Err(invalid("the state values must be unique"));
            }
            if read[at].1.is_null() {
                return Err(invalid("the state counts cannot be NULL"));
            }
            let count = unsigned(read[at].1)?;
            if count == 0 {
                return Err(invalid("the state values must have a count > 0"));
            }
            if state.values.last().is_some_and(|last| count > last.count) {
                return Err(invalid("the state values must be ordered by descending count"));
            }
            state.order.push(at);
            state.values.push(Counted {
                value,
                key,
                hash,
                count,
                rank: at,
            });
        }
        let full = state.values.len() >= state.capacity();
        for (slot, count) in state.filter.iter_mut().zip(counts) {
            if count.is_null() {
                return Err(invalid("the filter values cannot be NULL"));
            }
            *slot = unsigned(count)?;
            if *slot != 0 && !full {
                return Err(invalid("the filter must be empty unless the state holds 3 * k values"));
            }
        }
        Ok(state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn state(k: u64, values: &[i64]) -> TopK {
        let mut state = TopK::new(k).unwrap();
        state
            .add(&values.iter().map(|&value| Value::bigint(value)).collect::<Vec<_>>())
            .unwrap();
        state
    }

    fn top(state: &TopK) -> Vec<i128> {
        let top = state.top().unwrap_or_default();
        top.iter().map(|value| value.as_i128().unwrap()).collect()
    }

    /// Many values that come once do not push out those that come often, and a state read back is the same.
    #[test]
    fn frequent_values_stay() {
        let mut values = Vec::new();
        for i in 0..5000 {
            values.push(1000 + i);
            if i % 3 == 0 {
                values.push(1);
            }
            if i % 5 == 0 {
                values.push(2);
            }
        }
        let state = state(2, &values);
        assert_eq!(top(&state), [1, 2]);
        assert_eq!(state.values.len(), 6);
        assert!(state.filter.iter().any(|&count| count > 0));
        let layout = TopK::layout(&LogicalType::BIGINT);
        let written = state.write(&layout).unwrap();
        assert_eq!(TopK::read(&written).unwrap().write(&layout).unwrap(), written);
    }

    #[test]
    fn combined() {
        let mut left = state(2, &[1, 1, 2]);
        left.combine(&state(2, &[3, 3, 3, 1])).unwrap();
        assert_eq!(top(&left), [1, 3]);
        let mut empty = TopK::new(0).unwrap();
        empty.combine(&left).unwrap();
        assert_eq!(top(&empty), [1, 3]);
        assert!(left.combine(&state(3, &[1])).is_err());
    }
}
