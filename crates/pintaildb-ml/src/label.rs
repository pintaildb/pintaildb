//! Labels of classes: texts, whole numbers or BOOLEANs.

use std::borrow::Cow;
use std::collections::BTreeMap;

use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::vector::{UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};

use crate::rows::{add_list, invalid};
use crate::sample::mix;

/// The most classes of a model: more is most likely an id given as the label.
const MAX_CLASSES: usize = 1000;

/// The label of a row, or a class. In the order of `ORDER BY`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Label<'a> {
    Boolean(bool),
    Number(i64),
    Text(Cow<'a, [u8]>),
}

impl<'a> Label<'a> {
    /// The label of `row`, which is not NULL.
    pub fn read(labels: &'a UnifiedFormat, ty: &LogicalType, row: usize) -> Self {
        let at = labels.sel.get(row);
        match ty.id() {
            LogicalTypeId::Boolean => Self::Boolean(labels.data::<bool>()[at]),
            LogicalTypeId::BigInt => Self::Number(labels.data::<i64>()[at]),
            _ => Self::Text(Cow::Borrowed(labels.str_at(row))),
        }
    }

    pub fn write(&self, labels: &mut Vector, row: usize) {
        match self {
            Self::Boolean(value) => labels.data_mut::<bool>()[row] = *value,
            Self::Number(value) => labels.data_mut::<i64>()[row] = *value,
            Self::Text(value) => labels.set_str(row, value),
        }
    }

    pub fn into_owned(self) -> Label<'static> {
        match self {
            Self::Boolean(value) => Label::Boolean(value),
            Self::Number(value) => Label::Number(value),
            Self::Text(value) => Label::Text(Cow::Owned(value.into_owned())),
        }
    }

    /// A hash of 52 bits, which a DOUBLE holds as a whole number.
    pub fn hash(&self) -> u64 {
        let hash = match self {
            Self::Boolean(value) => mix(u64::from(*value) + 1),
            Self::Number(value) => mix(*value as u64),
            Self::Text(value) => value.chunks(8).fold(mix(value.len() as u64), |hash, part| {
                let mut bytes = [0; 8];
                bytes[..part.len()].copy_from_slice(part);
                mix(hash.wrapping_mul(3) ^ u64::from_le_bytes(bytes))
            }),
        };
        hash >> 12
    }

    pub fn bytes(&self) -> usize {
        match self {
            Self::Text(value) => value.len(),
            _ => 0,
        }
    }
}

/// The classes of a state's rows, by the hash that stands for each in the rows.
#[derive(Default)]
pub struct Classes {
    by_hash: BTreeMap<u64, Label<'static>>,
    bytes: usize,
}

impl Classes {
    /// The number that stands for `label`. `function` is for errors.
    pub fn add(&mut self, function: &str, label: Label<'_>) -> Result<f64> {
        let hash = label.hash();
        match self.by_hash.get(&hash) {
            Some(have) if *have == label => {}
            // (one chance in billions even with the most classes)
            Some(_) => {
                return Err(invalid(format!(
                    "{function}: two of the labels have the same hash; write one of them differently"
                )));
            }
            None if self.by_hash.len() == MAX_CLASSES => {
                return Err(invalid(format!(
                    "{function}: a model can have {MAX_CLASSES} classes at most; is the label an id?"
                )));
            }
            None => {
                let label = label.into_owned();
                self.bytes += label.bytes() + 2 * size_of::<(u64, Label<'static>)>();
                self.by_hash.insert(hash, label);
            }
        }
        Ok(hash as f64)
    }

    pub fn combine(&mut self, function: &str, other: &Self) -> Result<()> {
        for label in other.by_hash.values() {
            self.add(function, label.clone())?;
        }
        Ok(())
    }

    /// The labels in order, each with the number that stands for it.
    pub fn sorted(&self) -> Vec<(&Label<'static>, f64)> {
        let mut sorted: Vec<_> = self.by_hash.iter().map(|(hash, label)| (label, *hash as f64)).collect();
        sorted.sort_by_key(|(label, _)| *label);
        sorted
    }

    /// Makes the labels in order the list of `row`, a row of `lists` not set before.
    pub fn write(&self, lists: &mut Vector, row: usize) {
        let from = add_list(lists, row, self.by_hash.len());
        for (at, (label, _)) in self.sorted().into_iter().enumerate() {
            label.write(lists.list_child_mut(), from + at);
        }
    }

    /// What it takes on the heap.
    pub fn bytes(&self) -> usize {
        self.bytes
    }
}

/// Writes the entries of maps from labels to probabilities, of which `result` has the places already: for each entry, where
/// its label is in `labels`, and the probability.
pub fn write_maps(
    result: &mut Vector,
    labels: &UnifiedFormat,
    ty: &LogicalType,
    values: &[(usize, f64)],
) -> Result<()> {
    result.set_list_size(values.len());
    let [keys, probabilities] = result.list_child_mut().struct_children_mut() else {
        return Err(Error::new(ErrorKind::Internal, "a map has keys and values"));
    };
    for (at, (label, _)) in values.iter().enumerate() {
        Label::read(labels, ty, *label).write(keys, at);
    }
    for (slot, (_, probability)) in probabilities.data_mut::<f64>().iter_mut().zip(values) {
        *slot = *probability;
    }
    Ok(())
}
