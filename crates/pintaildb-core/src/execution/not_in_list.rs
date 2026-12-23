//! `x NOT IN (c1, c2, ...)` of constants as a filter of a scan ([`BoundExprKind::NotInList`]): the constants are put
//! into a lookup once, when the scan is made, and each row looks its value up, however long the list is.

use crate::planner::expression::{BoundExpr, BoundExprKind, BoundOperator};
use hashbrown::HashSet;
use pintaildb_common::executor;
use pintaildb_common::types::{LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{SelectionVector, Vector, VectorType};
use std::sync::Arc;

/// The widest range of values with a bit each, whatever the number of constants: 32 KiB of bits.
const MAX_BITS: u64 = 1 << 18;

/// The constants of a NOT IN list.
#[derive(Debug)]
pub struct NotInList {
    /// the type of the input and of the constants
    ty: LogicalType,
    /// the constants as the query has them, for its text
    values: Vec<BoundExpr>,
    /// written `NOT (x IN (...))`, not `x NOT IN (...)`
    not_of_in: bool,
    /// a NULL among the constants: no row passes
    has_null: bool,
    lookup: Lookup,
}

/// The constants that are not NULL. Numbers are looked up by a key ([`Key`]) that is the same for equal values.
#[derive(Debug)]
enum Lookup {
    /// a bit for each value from `min` on, and a last word without any for the values outside
    Bits {
        min: u64,
        words: Vec<u64>,
    },
    Keys(Table<u64>),
    WideKeys(Table<u128>),
    Strings {
        /// a bit for each length of a constant, the last for all longer ones
        lengths: u64,
        strings: HashSet<Vec<u8>>,
    },
}

/// A hash table of distinct keys with linear probing, at most half full.
#[derive(Debug)]
struct Table<K> {
    /// at most half of them in use, and few for a short list, so that most rows end at a free slot at once
    slots: Vec<K>,
    /// what a free slot holds: a key that is not in the table
    empty: K,
}

trait TableKey: Copy + Eq + std::hash::Hash {
    fn from_index(index: usize) -> Self;
    fn hash(self) -> u64;
}

impl TableKey for u64 {
    fn from_index(index: usize) -> Self {
        index as u64
    }
    #[inline]
    fn hash(self) -> u64 {
        let h = (self ^ (self >> 32)).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        h ^ (h >> 32)
    }
}

impl TableKey for u128 {
    fn from_index(index: usize) -> Self {
        index as u128
    }
    #[inline]
    fn hash(self) -> u64 {
        ((self as u64) ^ ((self >> 64) as u64).wrapping_mul(0xc4ce_b9fe_1a85_ec53)).hash()
    }
}

impl<K: TableKey> Table<K> {
    const MIN_SLOTS: usize = 1024;

    fn new(keys: &HashSet<K>) -> Self {
        let empty = (0..=keys.len())
            .map(K::from_index)
            .find(|key| !keys.contains(key))
            .expect("one more candidate than keys");
        let mut slots = vec![empty; (keys.len() * 2).max(Self::MIN_SLOTS).next_power_of_two()];
        let mask = slots.len() - 1;
        for &key in keys {
            let mut at = key.hash() as usize & mask;
            while slots[at] != empty {
                at = (at + 1) & mask;
            }
            slots[at] = key;
        }
        Self { slots, empty }
    }

    #[inline]
    fn contains(&self, key: K) -> bool {
        let mask = self.slots.len() - 1;
        let mut at = key.hash() as usize & mask;
        loop {
            let slot = self.slots[at];
            if slot == self.empty {
                return false;
            }
            if slot == key {
                return true;
            }
            at = (at + 1) & mask;
        }
    }
}

/// A number as the key it is looked up by: equal values, as `=` has them, have the same key.
trait Key: NativeType {
    type Key: TableKey;
    fn key(self) -> Self::Key;
}

macro_rules! integer_keys {
    ($($t:ty => $key:ty),*) => {$(
        impl Key for $t {
            type Key = $key;
            // sign-extended, so that the keys of neighbours are neighbours
            #[inline]
            fn key(self) -> $key {
                self as $key
            }
        }
    )*};
}
integer_keys!(i8 => u64, i16 => u64, i32 => u64, i64 => u64, u8 => u64, u16 => u64, u32 => u64, u64 => u64);
integer_keys!(i128 => u128, u128 => u128);

macro_rules! float_keys {
    ($($t:ty),*) => {$(
        impl Key for $t {
            type Key = u64;
            /// -0 and 0 are equal, and so are all NaNs.
            #[inline]
            fn key(self) -> u64 {
                let value = if self.is_nan() { <$t>::NAN } else { self + 0.0 };
                u64::from(value.to_bits())
            }
        }
    )*};
}
float_keys!(f32, f64);

/// Runs `$body` with `$t` as the type that values of the physical type are stored as, or `$other`.
macro_rules! with_key_type {
    ($physical:expr, $t:ident => $body:expr, $other:expr) => {
        match $physical {
            PhysicalType::Int8 => {
                type $t = i8;
                $body
            }
            PhysicalType::Int16 => {
                type $t = i16;
                $body
            }
            PhysicalType::Int32 => {
                type $t = i32;
                $body
            }
            PhysicalType::Int64 => {
                type $t = i64;
                $body
            }
            PhysicalType::UInt8 => {
                type $t = u8;
                $body
            }
            PhysicalType::UInt16 => {
                type $t = u16;
                $body
            }
            PhysicalType::UInt32 => {
                type $t = u32;
                $body
            }
            PhysicalType::UInt64 => {
                type $t = u64;
                $body
            }
            PhysicalType::Float => {
                type $t = f32;
                $body
            }
            PhysicalType::Double => {
                type $t = f64;
                $body
            }
            _ => $other,
        }
    };
}

fn keys_of<T: Key>(constants: &[&Value]) -> HashSet<T::Key> {
    constants
        .iter()
        .map(|value| Vector::constant(value).data::<T>()[0].key())
        .collect()
}

impl Lookup {
    fn new(ty: &LogicalType, constants: &[&Value]) -> Option<Self> {
        // BIT and VARIANT compare by what they hold, not by their bytes
        if matches!(ty.id(), LogicalTypeId::Bit | LogicalTypeId::Variant) {
            return None;
        }
        let physical = ty.physical_type();
        with_key_type!(
            physical,
            T => return Some(Self::of_keys(&keys_of::<T>(constants))),
            {}
        );
        match physical {
            PhysicalType::Int128 => Some(Lookup::WideKeys(Table::new(&keys_of::<i128>(constants)))),
            PhysicalType::UInt128 => Some(Lookup::WideKeys(Table::new(&keys_of::<u128>(constants)))),
            PhysicalType::Varchar => {
                let strings = constants
                    .iter()
                    .map(|value| Vector::constant(value).str_at(0).map(<[u8]>::to_vec))
                    .collect::<Option<HashSet<_>>>()?;
                let lengths = strings.iter().fold(0, |bits, s| bits | length_bit(s));
                Some(Lookup::Strings { lengths, strings })
            }
            _ => None,
        }
    }

    fn of_keys(keys: &HashSet<u64>) -> Self {
        // as signed numbers, where the keys of -1 and 0 are neighbours
        let min = keys.iter().map(|&key| key as i64).min().unwrap_or(0);
        let max = keys.iter().map(|&key| key as i64).max().unwrap_or(0);
        let span = max.wrapping_sub(min) as u64;
        if span >= MAX_BITS.max(keys.len() as u64 * 64) {
            return Lookup::Keys(Table::new(keys));
        }
        let min = min as u64;
        let mut words = vec![0; (span / 64) as usize + 2];
        for key in keys {
            let at = key.wrapping_sub(min);
            words[(at / 64) as usize] |= 1 << (at % 64);
        }
        Lookup::Bits { min, words }
    }
}

fn length_bit(string: &[u8]) -> u64 {
    1 << string.len().min(63)
}

#[inline]
fn has_bit(min: u64, words: &[u64], key: u64) -> bool {
    let at = key.wrapping_sub(min);
    // the last word has no bits
    let word = words[((at / 64) as usize).min(words.len() - 1)];
    (word >> (at % 64)) & 1 == 1
}

/// `filter` with a lookup where it is a NOT IN of constants, whose types have one; as it is otherwise.
pub(crate) fn with_lookup(filter: BoundExpr) -> BoundExpr {
    let Some((child, list)) = NotInList::of(&filter) else {
        return filter;
    };
    BoundExpr {
        kind: BoundExprKind::NotInList {
            child: Box::new(child),
            list: Arc::new(list),
        },
        ..filter
    }
}

impl NotInList {
    /// The input and the list of `expr`, if it is `x NOT IN (...)` or `NOT (x IN (...))` of constants of its type.
    fn of(expr: &BoundExpr) -> Option<(BoundExpr, Self)> {
        let (operands, not_of_in) = match &expr.kind {
            BoundExprKind::Operator {
                op: BoundOperator::NotIn,
                children,
            } => (children, false),
            BoundExprKind::Operator {
                op: BoundOperator::Not,
                children,
            } => match &children.first()?.kind {
                BoundExprKind::Operator {
                    op: BoundOperator::In,
                    children,
                } => (children, true),
                _ => return None,
            },
            _ => return None,
        };
        let (input, values) = operands.split_first()?;
        if values.is_empty() || input.is_volatile() {
            return None;
        }
        let ty = &input.return_type;
        let mut has_null = false;
        let mut constants = Vec::with_capacity(values.len());
        for value in values {
            let BoundExprKind::Constant(constant) = &value.kind else {
                return None;
            };
            if constant.is_null() {
                has_null = true;
            } else if constant.logical_type() == ty {
                constants.push(constant);
            } else {
                return None;
            }
        }
        let list = Self {
            ty: ty.clone(),
            lookup: Lookup::new(ty, &constants)?,
            values: values.to_vec(),
            not_of_in,
            has_null,
        };
        Some((input.clone(), list))
    }

    /// The filter as it was, on `child`.
    pub fn expression(&self, child: &BoundExpr) -> BoundExpr {
        let mut children = Vec::with_capacity(self.values.len() + 1);
        children.push(child.clone());
        children.extend_from_slice(&self.values);
        let operator = |op, children| BoundExpr::new(BoundExprKind::Operator { op, children }, LogicalType::BOOLEAN);
        if self.not_of_in {
            operator(BoundOperator::Not, vec![operator(BoundOperator::In, children)])
        } else {
            operator(BoundOperator::NotIn, children)
        }
    }

    pub(crate) fn has_null(&self) -> bool {
        self.has_null
    }

    /// Whether each of the integers from `min` to `max` is in the list.
    pub(crate) fn has_all(&self, min: i128, max: i128) -> bool {
        // a range wider than an `i128` is wider than any list
        let narrow = max
            .checked_sub(min)
            .is_some_and(|width| (0..self.values.len() as i128).contains(&width));
        narrow
            && (min..=max).all(|value| match &self.lookup {
                // the bounds are values of the type, which a key has the low 64 bits of
                Lookup::Bits { min, words } => has_bit(*min, words, value as u64),
                Lookup::Keys(table) => table.contains(value as u64),
                Lookup::WideKeys(table) => table.contains(value as u128),
                Lookup::Strings { .. } => false,
            })
    }

    /// The rows of `values[0..count]` that pass: none whose value is NULL, and none at all if the list has a NULL.
    pub(crate) fn select(&self, values: &Vector, count: usize) -> (SelectionVector, usize) {
        if self.has_null {
            return (SelectionVector::from_vec(Vec::new()), 0);
        }
        self.select_absent(values, count)
    }

    /// The rows of `values[0..count]` whose value is neither NULL nor one of the constants.
    fn select_absent(&self, values: &Vector, count: usize) -> (SelectionVector, usize) {
        debug_assert_eq!(values.physical_type(), self.ty.physical_type());
        match &self.lookup {
            Lookup::Bits { min, words } => with_key_type!(
                values.physical_type(),
                T => executor::select::<T>(values, count, |v| !has_bit(*min, words, v.key())),
                unreachable!("a type with 64-bit keys")
            ),
            Lookup::Keys(table) => with_key_type!(
                values.physical_type(),
                T => executor::select::<T>(values, count, |v| !table.contains(v.key())),
                unreachable!("a type with 64-bit keys")
            ),
            Lookup::WideKeys(table) => match values.physical_type() {
                PhysicalType::Int128 => executor::select::<i128>(values, count, |v| !table.contains(v.key())),
                _ => executor::select::<u128>(values, count, |v| !table.contains(v.key())),
            },
            Lookup::Strings { lengths, strings } => {
                select_strings(values, count, |s| lengths & length_bit(s) == 0 || !strings.contains(s))
            }
        }
    }

    /// The filter as a BOOLEAN for each row: NULL for a NULL, and for a value that is not in a list with a NULL.
    pub(crate) fn execute(&self, values: &Vector, count: usize) -> Vector {
        let mut result = Vector::new(LogicalType::BOOLEAN, count.max(1));
        let (absent, kept) = self.select_absent(values, count);
        let nulls = values.to_unified(count);
        let absent = (0..kept).map(|at| absent.get(at));
        if self.has_null {
            absent.for_each(|row| result.set_null(row, true));
        } else {
            let passes = result.data_mut::<bool>();
            absent.for_each(|row| passes[row] = true);
        }
        for row in 0..count {
            if !nulls.is_valid(row) {
                result.set_null(row, true);
            }
        }
        result
    }
}

/// The rows whose string passes `keep`, which runs once per entry of a dictionary with no more entries than rows.
fn select_strings(values: &Vector, count: usize, keep: impl Fn(&[u8]) -> bool) -> (SelectionVector, usize) {
    let mut kept = Vec::with_capacity(count);
    if let Some((dictionary, child)) = values.dictionary()
        && child.vector_type() == VectorType::Flat
        && let Some(indices) = dictionary.indices()
        && indices.len() >= count
    {
        let entries = indices[..count].iter().max().map_or(0, |&last| last as usize + 1);
        if entries <= count {
            let passes: Vec<bool> = (0..entries).map(|at| child.str_at(at).is_some_and(&keep)).collect();
            kept.extend((0..count as u32).filter(|&row| passes[indices[row as usize] as usize]));
            let count = kept.len();
            return (SelectionVector::from_vec(kept), count);
        }
    }
    let strings = values.to_unified(count);
    kept.extend((0..count as u32).filter(|&row| strings.is_valid(row as usize) && keep(strings.str_at(row as usize))));
    let count = kept.len();
    (SelectionVector::from_vec(kept), count)
}
