//! `x NOT IN (c1, c2, ...)` of constants as a filter of a scan, and `x = c1 OR x = c2 ...` as one above it
//! ([`BoundExprKind::InList`]), also within an OR with other parts: the constants are put into a lookup once, when the
//! operator is made, and each row looks its value up, however long the list is.

use super::conjunction::{AsSelection, Keep, is_equal_to_constant};
use crate::optimizer::can_throw;
use crate::planner::expression::{BoundExpr, BoundExprKind, BoundOperator, in_as_comparisons};
use crate::stack;
use hashbrown::HashSet;
use pintaildb_common::types::{LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::Value;
use pintaildb_common::vector::{SelectionVector, Vector, VectorType};
use pintaildb_parser::ast::ComparisonOp;
use std::sync::Arc;

/// The widest range of values with a bit each, whatever the number of constants: 32 KiB of bits.
const MAX_BITS: u64 = 1 << 18;

/// The constants of an IN or NOT IN list.
#[derive(Debug)]
pub struct InList {
    /// the type of the input and of the constants
    ty: LogicalType,
    /// the constants as the query has them, for its text
    values: Vec<BoundExpr>,
    form: Form,
    /// a NULL among the constants: no row passes a NOT IN
    has_null: bool,
    lookup: Lookup,
}

/// How the query has the list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// `x NOT IN (...)`
    NotIn,
    /// `NOT (x IN (...))`
    NotOfIn,
    /// `x = c1 OR x = c2 ...`, which is what a short `x IN (...)` is planned as
    Equals,
}

/// The constants that are not NULL. Numbers are looked up by a key ([`Key`]) that is the same for equal values.
#[derive(Debug)]
enum Lookup {
    Keys(KeyLookup),
    WideKeys(Table<u128>),
    Strings {
        /// a bit for each length of a constant, the last for all longer ones
        lengths: u64,
        strings: HashSet<Vec<u8>>,
    },
}

/// Keys of 64 bits.
#[derive(Debug)]
pub(super) enum KeyLookup {
    /// a bit for each key from `min` on, and a last word without any for the keys outside
    Bits {
        min: u64,
        words: Vec<u64>,
    },
    Table(Table<u64>),
}

/// A hash table of distinct keys with linear probing, at most half full.
#[derive(Debug)]
pub(super) struct Table<K> {
    /// at most half of them in use, and few for a short list, so that most rows end at a free slot at once
    slots: Vec<K>,
    /// what a free slot holds: a key that is not in the table
    empty: K,
}

pub(super) trait TableKey: Copy + Eq + std::hash::Hash {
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
    /// The slots for each key where they still fit [`Self::ROOMY_SLOTS`]: most rows then end at the first slot they
    /// look at, which the processor predicts.
    const ROOMY_SLOTS_PER_KEY: usize = 16;
    /// 256 KiB of keys of 64 bits, which stay in the caches.
    const ROOMY_SLOTS: usize = 1 << 15;

    fn new(keys: &HashSet<K>) -> Self {
        let empty = (0..=keys.len())
            .map(K::from_index)
            .find(|key| !keys.contains(key))
            .expect("one more candidate than keys");
        let roomy = (keys.len() * Self::ROOMY_SLOTS_PER_KEY).min(Self::ROOMY_SLOTS);
        let mut slots = vec![empty; (keys.len() * 2).max(roomy).max(Self::MIN_SLOTS).next_power_of_two()];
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
    pub(super) fn contains(&self, key: K) -> bool {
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
            T => return Some(Lookup::Keys(KeyLookup::new(&keys_of::<T>(constants)))),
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
}

impl KeyLookup {
    pub(super) fn new(keys: &HashSet<u64>) -> Self {
        // as signed numbers, where the keys of -1 and 0 are neighbours
        let min = keys.iter().map(|&key| key as i64).min().unwrap_or(0);
        let max = keys.iter().map(|&key| key as i64).max().unwrap_or(0);
        let span = max.wrapping_sub(min) as u64;
        if span >= MAX_BITS.max(keys.len() as u64 * 64) {
            return KeyLookup::Table(Table::new(keys));
        }
        let min = min as u64;
        let mut words = vec![0; (span / 64) as usize + 2];
        for key in keys {
            let at = key.wrapping_sub(min);
            words[(at / 64) as usize] |= 1 << (at % 64);
        }
        KeyLookup::Bits { min, words }
    }

    /// Whether `key` is one of the keys. A loop over many keys tells the two kinds apart outside of it.
    #[inline]
    pub(super) fn contains(&self, key: u64) -> bool {
        match self {
            KeyLookup::Bits { min, words } => has_bit(*min, words, key),
            KeyLookup::Table(table) => table.contains(key),
        }
    }
}

fn length_bit(string: &[u8]) -> u64 {
    1 << string.len().min(63)
}

/// Whether `key` is in the [`KeyLookup::Bits`] of `min` and `words`.
#[inline]
pub(super) fn has_bit(min: u64, words: &[u64], key: u64) -> bool {
    let at = key.wrapping_sub(min);
    // the last word has no bits
    let word = words[((at / 64) as usize).min(words.len() - 1)];
    (word >> (at % 64)) & 1 == 1
}

/// `filter` of a scan with a lookup where it is a NOT IN of constants, whose types have one; as it is otherwise.
pub(crate) fn with_lookup(filter: BoundExpr) -> BoundExpr {
    let list = InList::of_not_in(&filter);
    with_list(filter, list)
}

/// `filter` above a scan with a lookup where it is an OR of `x = constant`, or has several of them in an OR with
/// others; as it is otherwise.
pub(crate) fn equals_with_lookup(filter: BoundExpr) -> BoundExpr {
    let list = InList::of_equals(&filter);
    if list.is_some() {
        return with_list(filter, list);
    }
    let BoundExprKind::Conjunction { and, children } = filter.kind else {
        return filter;
    };
    let children = stack::ensure(|| children.into_iter().map(equals_with_lookup).collect());
    let children = if and { children } else { join_equals(children) };
    BoundExpr {
        kind: BoundExprKind::Conjunction { and, children },
        ..filter
    }
}

/// The parts of an OR, with those that compare the same input with a constant as one lookup in the place of the first
/// of them. None moves past a part that can fail, as that part sees only the rows that those before it did not take.
fn join_equals(parts: Vec<BoundExpr>) -> Vec<BoundExpr> {
    let mut joined: Vec<Vec<BoundExpr>> = Vec::with_capacity(parts.len());
    // the inputs that a later comparison can still join, and where in `joined` theirs are
    let mut inputs: Vec<(String, usize)> = Vec::new();
    for part in parts {
        let volatile = part.is_volatile();
        let input = match &part.kind {
            BoundExprKind::Comparison { left, .. } if !volatile && is_equal_to_constant(&part) => {
                Some(format!("{left:?}"))
            }
            _ => None,
        };
        // an input that can fail joins too: the first comparison evaluates it for all the rows that a later one sees
        if let Some((_, at)) = inputs.iter().find(|(text, _)| Some(text) == input.as_ref()) {
            joined[*at].push(part);
            continue;
        }
        if volatile || can_throw(&part) {
            inputs.clear();
        }
        if let Some(input) = input {
            inputs.push((input, joined.len()));
        }
        joined.push(vec![part]);
    }
    let mut parts = Vec::with_capacity(joined.len());
    for mut equals in joined {
        if equals.len() == 1 {
            parts.append(&mut equals);
            continue;
        }
        let kind = BoundExprKind::Conjunction {
            and: false,
            children: equals,
        };
        let or = BoundExpr::new(kind, LogicalType::BOOLEAN);
        let list = InList::of_equals(&or);
        match (list, or.kind) {
            (Some((child, list)), _) => parts.push(BoundExpr::new(
                BoundExprKind::InList {
                    child: Box::new(child),
                    list: Arc::new(list),
                },
                LogicalType::BOOLEAN,
            )),
            // constants of another type or without a lookup: compared one by one
            (None, BoundExprKind::Conjunction { children, .. }) => parts.extend(children),
            (None, _) => unreachable!("an OR"),
        }
    }
    parts
}

fn with_list(filter: BoundExpr, list: Option<(BoundExpr, InList)>) -> BoundExpr {
    let Some((child, list)) = list else {
        return filter;
    };
    BoundExpr {
        kind: BoundExprKind::InList {
            child: Box::new(child),
            list: Arc::new(list),
        },
        ..filter
    }
}

impl InList {
    /// The input and the list of `expr`, if it is `x NOT IN (...)` or `NOT (x IN (...))` of constants of its type.
    fn of_not_in(expr: &BoundExpr) -> Option<(BoundExpr, Self)> {
        let (operands, form) = match &expr.kind {
            BoundExprKind::Operator {
                op: BoundOperator::NotIn,
                children,
            } => (children, Form::NotIn),
            BoundExprKind::Operator {
                op: BoundOperator::Not,
                children,
            } => match &children.first()?.kind {
                BoundExprKind::Operator {
                    op: BoundOperator::In,
                    children,
                } => (children, Form::NotOfIn),
                _ => return None,
            },
            _ => return None,
        };
        let (input, values) = operands.split_first()?;
        Some((input.clone(), Self::new(input, values.to_vec(), form)?))
    }

    /// The input and the list of `expr`, if it is an OR of `x = constant` with the same `x` and constants of its type.
    fn of_equals(expr: &BoundExpr) -> Option<(BoundExpr, Self)> {
        let BoundExprKind::Conjunction { and: false, children } = &expr.kind else {
            return None;
        };
        let mut input: Option<(&BoundExpr, String)> = None;
        let mut values = Vec::with_capacity(children.len());
        for child in children {
            let BoundExprKind::Comparison {
                op: ComparisonOp::Equal,
                left,
                right,
            } = &child.kind
            else {
                return None;
            };
            match &input {
                None => input = Some((left, format!("{left:?}"))),
                Some((first, text)) => {
                    let same = match (&first.kind, &left.kind) {
                        (BoundExprKind::Reference(first), BoundExprKind::Reference(other)) => first == other,
                        _ => *text == format!("{left:?}"),
                    };
                    if !same {
                        return None;
                    }
                }
            }
            values.push(right.as_ref().clone());
        }
        let (input, _) = input?;
        Some((input.clone(), Self::new(input, values, Form::Equals)?))
    }

    /// The list of `values`, if they are constants of the type of `input`, which has a lookup.
    fn new(input: &BoundExpr, values: Vec<BoundExpr>, form: Form) -> Option<Self> {
        if values.is_empty() || input.is_volatile() {
            return None;
        }
        let ty = &input.return_type;
        let mut has_null = false;
        let mut constants = Vec::with_capacity(values.len());
        for value in &values {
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
        let lookup = Lookup::new(ty, &constants)?;
        Some(Self {
            ty: ty.clone(),
            lookup,
            values,
            form,
            has_null,
        })
    }

    /// The filter as it was, on `child`.
    pub fn expression(&self, child: &BoundExpr) -> BoundExpr {
        let mut children = Vec::with_capacity(self.values.len() + 1);
        children.push(child.clone());
        children.extend_from_slice(&self.values);
        let operator = |op, children| BoundExpr::new(BoundExprKind::Operator { op, children }, LogicalType::BOOLEAN);
        match self.form {
            Form::NotIn => operator(BoundOperator::NotIn, children),
            Form::NotOfIn => operator(BoundOperator::Not, vec![operator(BoundOperator::In, children)]),
            Form::Equals => in_as_comparisons(false, &children),
        }
    }

    /// Whether the rows that pass are those whose value is not in the list.
    pub(crate) fn is_negated(&self) -> bool {
        self.form != Form::Equals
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
                Lookup::Keys(keys) => keys.contains(value as u64),
                Lookup::WideKeys(table) => table.contains(value as u128),
                Lookup::Strings { .. } => false,
            })
    }

    /// The rows of `values[0..count]` that pass: none whose value is NULL, and none at all of a NOT IN if the list has
    /// a NULL.
    pub(crate) fn select(&self, values: &Vector, count: usize) -> (SelectionVector, usize) {
        if !self.is_negated() {
            return self.select_values::<true>(values, count);
        }
        if self.has_null {
            return (SelectionVector::from_vec(Vec::new()), 0);
        }
        self.select_values::<false>(values, count)
    }

    /// The rows of `values[0..count]` that pass, as `keep` gives them; `None` if the constants are strings.
    pub(super) fn keep<K: Keep>(&self, values: &Vector, count: usize, keep: K) -> Option<K::Kept> {
        match (self.is_negated(), self.has_null) {
            (false, _) => self.keep_numbers::<true, K>(values, count, keep),
            (true, false) => self.keep_numbers::<false, K>(values, count, keep),
            // no row passes a NOT IN with a NULL, which `select` knows
            (true, true) => None,
        }
    }

    /// The rows of `values[0..count]` whose value is not NULL and is one of the constants (`FOUND`) or none of them.
    fn select_values<const FOUND: bool>(&self, values: &Vector, count: usize) -> (SelectionVector, usize) {
        if let Lookup::Strings { lengths, strings } = &self.lookup {
            return select_strings(values, count, |s| {
                (lengths & length_bit(s) != 0 && strings.contains(s)) == FOUND
            });
        }
        self.keep_numbers::<FOUND, _>(values, count, AsSelection)
            .expect("constants that are not strings")
    }

    /// [`Self::select_values`] of constants that are not strings.
    fn keep_numbers<const FOUND: bool, K: Keep>(&self, values: &Vector, count: usize, keep: K) -> Option<K::Kept> {
        debug_assert_eq!(values.physical_type(), self.ty.physical_type());
        Some(match &self.lookup {
            Lookup::Keys(KeyLookup::Bits { min, words }) => with_key_type!(
                values.physical_type(),
                T => keep.keep::<T>(values, count, |v| has_bit(*min, words, v.key()) == FOUND),
                unreachable!("a type with 64-bit keys")
            ),
            Lookup::Keys(KeyLookup::Table(table)) => with_key_type!(
                values.physical_type(),
                T => keep.keep::<T>(values, count, |v| table.contains(v.key()) == FOUND),
                unreachable!("a type with 64-bit keys")
            ),
            Lookup::WideKeys(table) => match values.physical_type() {
                PhysicalType::Int128 => keep.keep::<i128>(values, count, |v| table.contains(v.key()) == FOUND),
                _ => keep.keep::<u128>(values, count, |v| table.contains(v.key()) == FOUND),
            },
            Lookup::Strings { .. } => return None,
        })
    }

    /// The filter as a BOOLEAN for each row: NULL for a NULL, and for a value that is not in a list with a NULL.
    pub(crate) fn execute(&self, values: &Vector, count: usize) -> Vector {
        let mut result = Vector::new(LogicalType::BOOLEAN, count.max(1));
        let nulls = values.to_unified(count);
        if self.has_null {
            // it may be equal to the NULL
            let (absent, kept) = self.select_values::<false>(values, count);
            (0..kept).for_each(|at| result.set_null(absent.get(at), true));
        }
        if !(self.has_null && self.is_negated()) {
            let (rows, kept) = self.select(values, count);
            let passes = result.data_mut::<bool>();
            (0..kept).for_each(|at| passes[rows.get(at)] = true);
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
