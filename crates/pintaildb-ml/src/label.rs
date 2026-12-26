//! Labels of classes: texts, whole numbers or BOOLEANs.

use std::borrow::Cow;

use pintaildb_common::types::{LogicalType, LogicalTypeId};
use pintaildb_common::vector::{UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};

use crate::sample::mix;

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
