//! What the aggregates that keep the values of their rows keep them as: numbers of the type's own width and texts end
//! to end, rather than a [`Value`] per row, which takes many times that.

use super::holistic::{Holistic, Quantile};
use super::ranks::{Ranks, Run};
use pintaildb_common::types::{Interval, ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{SelectionVector, UnifiedFormat, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};
use std::cmp::Ordering;
use std::sync::Arc;

/// A quantile of more fractions than this puts its values in order once, rather than looking for each place, unless they
/// are so many that threads look for all places at once ([`Ranks::look_for`]).
const SELECTED_FRACTIONS: usize = 2;

/// A type of fixed width whose values are kept as they are.
pub trait KeptNumber: NativeType + Copy + Default {
    const BYTES: usize;
    /// Whether values that compare as equal are the same value, so that it does not matter which of them is taken.
    const EXACT: bool = true;

    /// What orders as the values do, and is quick to compare.
    type Key: Copy + Ord + Send + Sync;

    fn key(self) -> Self::Key;
    fn order(&self, other: &Self) -> Ordering;
    fn data(self) -> ValueData;
    fn put(self, out: &mut Vec<u8>);
    /// The value [`Self::put`] wrote as `bytes`, which are [`Self::BYTES`].
    fn take(bytes: &[u8]) -> Self;
}

macro_rules! kept_number {
    ($t:ty, $variant:ident, $order:expr, $key:ty, $to_key:expr) => {
        impl KeptNumber for $t {
            const BYTES: usize = std::mem::size_of::<$t>();
            type Key = $key;

            #[inline]
            fn key(self) -> $key {
                let key: fn($t) -> $key = $to_key;
                key(self)
            }

            fn order(&self, other: &Self) -> Ordering {
                let order: fn(&$t, &$t) -> Ordering = $order;
                order(self, other)
            }
            fn data(self) -> ValueData {
                ValueData::$variant(self)
            }
            fn put(self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            fn take(bytes: &[u8]) -> Self {
                Self::from_le_bytes(bytes.try_into().expect("the bytes of a value"))
            }
        }
    };
}

kept_number!(i8, Int8, Ord::cmp, i8, |v| v);
kept_number!(i16, Int16, Ord::cmp, i16, |v| v);
kept_number!(i32, Int32, Ord::cmp, i32, |v| v);
kept_number!(i64, Int64, Ord::cmp, i64, |v| v);
kept_number!(i128, Int128, Ord::cmp, i128, |v| v);
kept_number!(u8, UInt8, Ord::cmp, u8, |v| v);
kept_number!(u16, UInt16, Ord::cmp, u16, |v| v);
kept_number!(u32, UInt32, Ord::cmp, u32, |v| v);
kept_number!(u64, UInt64, Ord::cmp, u64, |v| v);
kept_number!(u128, UInt128, Ord::cmp, u128, |v| v);
// as their sort keys order, with NaN the greatest; of the zeros, which are equal, -0.0 comes first, so that which of
// them a quantile gives follows from the values and not from the order they came in
// (the bits of numbers of one sign order as the numbers or against them, as `f64::total_cmp` has it)
kept_number!(
    f32,
    Float,
    |a, b| a
        .partial_cmp(b)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
        .then_with(|| match *a == 0.0 {
            true => b.is_sign_negative().cmp(&a.is_sign_negative()),
            false => Ordering::Equal,
        }),
    i32,
    |v| {
        let bits = v.to_bits() as i32;
        if v.is_nan() {
            i32::MAX
        } else {
            bits ^ (((bits >> 31) as u32) >> 1) as i32
        }
    }
);
kept_number!(
    f64,
    Double,
    |a, b| a
        .partial_cmp(b)
        .unwrap_or_else(|| a.is_nan().cmp(&b.is_nan()))
        .then_with(|| match *a == 0.0 {
            true => b.is_sign_negative().cmp(&a.is_sign_negative()),
            false => Ordering::Equal,
        }),
    i64,
    |v| {
        let bits = v.to_bits() as i64;
        if v.is_nan() {
            i64::MAX
        } else {
            bits ^ (((bits >> 63) as u64) >> 1) as i64
        }
    }
);

impl KeptNumber for bool {
    const BYTES: usize = 1;
    type Key = bool;

    fn key(self) -> bool {
        self
    }

    fn order(&self, other: &Self) -> Ordering {
        self.cmp(other)
    }
    fn data(self) -> ValueData {
        ValueData::Bool(self)
    }
    fn put(self, out: &mut Vec<u8>) {
        out.push(u8::from(self));
    }
    fn take(bytes: &[u8]) -> Self {
        bytes[0] != 0
    }
}

impl KeptNumber for Interval {
    const BYTES: usize = 16;
    // a month and 30 days are equal, and not the same
    const EXACT: bool = false;
    type Key = Self;

    fn key(self) -> Self {
        self
    }

    fn order(&self, other: &Self) -> Ordering {
        self.cmp(other)
    }
    fn data(self) -> ValueData {
        ValueData::Interval(self)
    }
    fn put(self, out: &mut Vec<u8>) {
        self.months.put(out);
        self.days.put(out);
        self.micros.put(out);
    }
    fn take(bytes: &[u8]) -> Self {
        Self::new(
            i32::take(&bytes[..4]),
            i32::take(&bytes[4..8]),
            i64::take(&bytes[8..16]),
        )
    }
}

/// Texts end to end, and where each ends.
#[derive(Debug, Clone, Default)]
pub struct Texts {
    bytes: Vec<u8>,
    ends: Vec<usize>,
}

impl Texts {
    fn push(&mut self, text: &[u8]) {
        self.bytes.extend_from_slice(text);
        self.ends.push(self.bytes.len());
    }

    fn get(&self, at: usize) -> &[u8] {
        let start = if at == 0 { 0 } else { self.ends[at - 1] };
        &self.bytes[start..self.ends[at]]
    }
}

/// The values, by the type they are stored as.
#[derive(Debug, Clone)]
pub enum KeptData {
    Bool(Vec<bool>),
    Int8(Vec<i8>),
    Int16(Vec<i16>),
    Int32(Vec<i32>),
    Int64(Vec<i64>),
    Int128(Vec<i128>),
    UInt8(Vec<u8>),
    UInt16(Vec<u16>),
    UInt32(Vec<u32>),
    UInt64(Vec<u64>),
    UInt128(Vec<u128>),
    Float(Vec<f32>),
    Double(Vec<f64>),
    Interval(Vec<Interval>),
    Text(Texts),
}

macro_rules! each_kept {
    ($data:expr, $values:ident => $number:expr, $texts:ident => $text:expr) => {
        match $data {
            KeptData::Bool($values) => $number,
            KeptData::Int8($values) => $number,
            KeptData::Int16($values) => $number,
            KeptData::Int32($values) => $number,
            KeptData::Int64($values) => $number,
            KeptData::Int128($values) => $number,
            KeptData::UInt8($values) => $number,
            KeptData::UInt16($values) => $number,
            KeptData::UInt32($values) => $number,
            KeptData::UInt64($values) => $number,
            KeptData::UInt128($values) => $number,
            KeptData::Float($values) => $number,
            KeptData::Double($values) => $number,
            KeptData::Interval($values) => $number,
            KeptData::Text($texts) => $text,
        }
    };
}

fn failure() -> Error {
    Error::new(ErrorKind::Internal, "Invalid kept values of an aggregate")
}

/// The `N` bytes at the start of `bytes`, which go on after them.
fn next<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N]> {
    let (head, rest) = bytes.split_first_chunk::<N>().ok_or_else(failure)?;
    *bytes = rest;
    Ok(*head)
}

fn next_len(bytes: &mut &[u8]) -> Result<usize> {
    Ok(u64::from_le_bytes(next(bytes)?) as usize)
}

fn put_len(len: usize, out: &mut Vec<u8>) {
    out.extend_from_slice(&(len as u64).to_le_bytes());
}

impl KeptData {
    /// Of values stored as `physical`; `None` for nested ones.
    fn new(physical: PhysicalType) -> Option<Self> {
        Some(match physical {
            PhysicalType::Bool => Self::Bool(Vec::new()),
            PhysicalType::Int8 => Self::Int8(Vec::new()),
            PhysicalType::Int16 => Self::Int16(Vec::new()),
            PhysicalType::Int32 => Self::Int32(Vec::new()),
            PhysicalType::Int64 => Self::Int64(Vec::new()),
            PhysicalType::Int128 => Self::Int128(Vec::new()),
            PhysicalType::UInt8 => Self::UInt8(Vec::new()),
            PhysicalType::UInt16 => Self::UInt16(Vec::new()),
            PhysicalType::UInt32 => Self::UInt32(Vec::new()),
            PhysicalType::UInt64 => Self::UInt64(Vec::new()),
            PhysicalType::UInt128 => Self::UInt128(Vec::new()),
            PhysicalType::Float => Self::Float(Vec::new()),
            PhysicalType::Double => Self::Double(Vec::new()),
            PhysicalType::Interval => Self::Interval(Vec::new()),
            PhysicalType::Varchar => Self::Text(Texts::default()),
            _ => return None,
        })
    }

    /// Whether values stored as `physical` can be kept.
    pub fn keeps(physical: PhysicalType) -> bool {
        Self::new(physical).is_some()
    }

    pub fn len(&self) -> usize {
        each_kept!(self, values => values.len(), texts => texts.ends.len())
    }

    /// Whether these are numbers of which those that order as equal are the same ([`KeptNumber::EXACT`]).
    fn exact_numbers(&self) -> bool {
        !matches!(self, Self::Interval(_) | Self::Text(_))
    }

    fn append(&mut self, other: Self) -> Result<()> {
        macro_rules! both {
            ($($variant:ident)*) => {
                match (self, other) {
                    $((Self::$variant(values), Self::$variant(others)) => values.extend(others),)*
                    (Self::Text(texts), Self::Text(others)) => {
                        let start = texts.bytes.len();
                        texts.bytes.extend_from_slice(&others.bytes);
                        texts.ends.extend(others.ends.iter().map(|end| start + end));
                    }
                    _ => return Err(failure()),
                }
            };
        }
        both!(Bool Int8 Int16 Int32 Int64 Int128 UInt8 UInt16 UInt32 UInt64 UInt128 Float Double Interval);
        Ok(())
    }

    /// Value `at` of the first `at + 1` in order, as a value of `ty`. The values change places.
    fn select(&mut self, at: usize, ty: &LogicalType) -> Result<Value> {
        fn number<T: KeptNumber>(values: &mut [T], at: usize) -> ValueData {
            if T::EXACT {
                values.select_nth_unstable_by(at, T::order).1.data()
            } else {
                // of equal values the one that came first, as a sort by keys has it
                values.sort_by(T::order);
                values[at].data()
            }
        }
        let data = each_kept!(self, values => number(values, at), texts => {
            let mut order: Vec<usize> = (0..texts.ends.len()).collect();
            let nth = *order.select_nth_unstable_by(at, |&a, &b| texts.get(a).cmp(texts.get(b))).1;
            ValueData::Bytes(texts.get(nth).to_vec())
        });
        Value::new(ty.clone(), data)
    }

    /// What [`Self::sort`] takes for numbers beside them: room for half of them, or for all if they are few.
    fn sort_bytes(&self) -> usize {
        fn half<T>(values: &[T]) -> usize {
            size_of_val(values).min((size_of_val(values) / 2).max(8_000_000))
        }
        each_kept!(self, values => half(values), texts => texts.bytes.len())
    }

    /// Puts all values in order.
    fn sort(&mut self) {
        each_kept!(self, values => values.sort_by(KeptNumber::order), texts => {
            let mut order: Vec<usize> = (0..texts.ends.len()).collect();
            order.sort_by(|&a, &b| texts.get(a).cmp(texts.get(b)));
            let mut sorted = Texts {
                bytes: Vec::with_capacity(texts.bytes.len()),
                ends: Vec::with_capacity(texts.ends.len()),
            };
            order.iter().for_each(|&at| sorted.push(texts.get(at)));
            *texts = sorted;
        });
    }

    fn value(&self, at: usize, ty: &LogicalType) -> Result<Value> {
        let data = each_kept!(self, values => values[at].data(), texts => ValueData::Bytes(texts.get(at).to_vec()));
        Value::new(ty.clone(), data)
    }

    /// Writes values `range`.
    fn put(&self, range: std::ops::Range<usize>, out: &mut Vec<u8>) {
        put_len(range.len(), out);
        each_kept!(self, values => values[range].iter().for_each(|value| value.put(out)), texts => {
            for at in range {
                let text = texts.get(at);
                put_len(text.len(), out);
                out.extend_from_slice(text);
            }
        });
    }

    fn take(&mut self, bytes: &mut &[u8]) -> Result<()> {
        fn numbers<T: KeptNumber>(values: &mut Vec<T>, count: usize, bytes: &mut &[u8]) -> Result<()> {
            let (taken, rest) = count
                .checked_mul(T::BYTES)
                .and_then(|len| bytes.split_at_checked(len))
                .ok_or_else(failure)?;
            values.extend(taken.chunks_exact(T::BYTES).map(T::take));
            *bytes = rest;
            Ok(())
        }
        let count = next_len(bytes)?;
        each_kept!(self, values => numbers(values, count, bytes)?, texts => {
            for _ in 0..count {
                let len = next_len(bytes)?;
                let (text, rest) = bytes.split_at_checked(len).ok_or_else(failure)?;
                texts.push(text);
                *bytes = rest;
            }
        });
        Ok(())
    }

    /// The values of `parts`, one part after another, into `child` from its row `at` on, which has room for them.
    fn write_parts(parts: Vec<Self>, child: &mut Vector, at: usize, run: Run) -> Result<()> {
        fn numbers<T: KeptNumber>(parts: Vec<Vec<T>>, child: &mut Vector, at: usize, run: Run) -> Result<()> {
            let count = parts.iter().map(Vec::len).sum();
            let tasks = split(parts, &mut child.data_mut::<T>()[at..][..count], Vec::len);
            run_parts(count, tasks.len(), run, &|task| {
                // (its values go when they are copied)
                if let Some((values, slots)) = tasks[task].lock().take() {
                    slots.copy_from_slice(&values);
                }
            })
        }
        macro_rules! write {
            ($($variant:ident)*) => {
                match parts.first() {
                    None => Ok(()),
                    $(Some(Self::$variant(_)) => {
                        let lists = parts.into_iter().map(|part| match part {
                            Self::$variant(values) => Ok(values),
                            _ => Err(failure()),
                        });
                        numbers(lists.collect::<Result<Vec<_>>>()?, child, at, run)
                    })*
                    Some(Self::Text(_)) => {
                        let runs = parts.into_iter().map(|part| match part {
                            Self::Text(texts) => Ok((texts.bytes, texts.ends)),
                            _ => Err(failure()),
                        });
                        let runs = runs.collect::<Result<Vec<_>>>()?;
                        let count = runs.iter().map(|(_, ends)| ends.len()).sum();
                        child.write_text_runs(at, runs, |tasks, task| run_parts(count, tasks, run, task))
                    }
                }
            };
        }
        write!(Bool Int8 Int16 Int32 Int64 Int128 UInt8 UInt16 UInt32 UInt64 UInt128 Float Double Interval)
    }

    /// How many of the values from `from` on go together into a piece of about [`PIECE_BYTES`], at least one.
    fn piece(&self, from: usize) -> usize {
        fn numbers<T: KeptNumber>(values: &[T], from: usize) -> usize {
            (values.len() - from).min(PIECE_BYTES / T::BYTES)
        }
        each_kept!(self, values => numbers(values, from), texts => {
            let start = if from == 0 { 0 } else { texts.ends[from - 1] };
            texts.ends[from..].partition_point(|&end| end - start <= PIECE_BYTES).max(1).min(texts.ends.len() - from)
        })
    }
}

/// What a task takes, until it does.
type Taken<'a, P, T> = parking_lot::Mutex<Option<(P, &'a mut [T])>>;

/// Each of `parts` with its slots among `slots`, as many as `len` says of it.
fn split<P, T>(parts: Vec<P>, mut slots: &mut [T], len: impl Fn(&P) -> usize) -> Vec<Taken<'_, P, T>> {
    let mut taken = Vec::with_capacity(parts.len());
    for part in parts {
        let (own, rest) = slots.split_at_mut(len(&part));
        slots = rest;
        taken.push(parking_lot::Mutex::new(Some((part, own))));
    }
    taken
}

/// Does `parts` tasks for `values` values in all, on threads if there are enough of them.
fn run_parts(values: usize, parts: usize, run: Run, task: &(dyn Fn(usize) + Sync)) -> Result<()> {
    const FEW_VALUES: usize = 1 << 16;
    if values < FEW_VALUES {
        (0..parts).for_each(task);
        return Ok(());
    }
    run.run(parts, &|part| {
        task(part);
        Ok(())
    })
}

/// About how much of a state goes into one row of a spill file ([`super::aggregates::SpilledStates`]).
pub const PIECE_BYTES: usize = 256 * 1024;

/// What a list keeps: the values of its rows, NULLs included.
#[derive(Debug, Clone)]
pub struct KeptColumn {
    data: ColumnData,
    /// the places of the NULLs, in order
    nulls: Vec<usize>,
}

/// The values of a list: those of nested types as columns of what is in them, as vectors have them.
#[derive(Debug, Clone)]
enum ColumnData {
    Flat(KeptData),
    /// a NULL has a NULL in each field
    Struct {
        len: usize,
        fields: Vec<KeptColumn>,
    },
    /// the elements of all lists, and where those of each end
    List {
        ends: Vec<usize>,
        elements: Box<KeptColumn>,
    },
    /// `size` elements for each array, NULLs for a NULL
    Array {
        len: usize,
        size: usize,
        elements: Box<KeptColumn>,
    },
}

/// Values of nested types for [`KeptColumn`], and what is in them: a vector with its children, each to be read by row.
pub struct KeptRows {
    values: UnifiedFormat,
    /// the fields of a struct, the elements of a list or an array
    children: Vec<KeptRows>,
    /// how many elements an array has
    array_size: usize,
}

impl KeptRows {
    /// Of the first `count` rows of `vector`.
    pub fn new(vector: &Vector, count: usize) -> Self {
        if !vector.logical_type().is_nested() {
            return Self {
                values: vector.to_unified(count),
                children: Vec::new(),
                array_size: 0,
            };
        }
        let flat;
        let vector = if vector.vector_type() == VectorType::Flat {
            vector
        } else {
            let mut rows = vector.clone();
            rows.flatten(count);
            flat = rows;
            &flat
        };
        let array_size = vector.logical_type().array_size().map_or(0, |size| size as usize);
        let children = match vector.physical_type() {
            PhysicalType::Struct => {
                let fields = vector.struct_children().iter();
                fields.map(|field| Self::new(field, count)).collect()
            }
            PhysicalType::List => vec![Self::new(vector.list_child(), vector.list_size())],
            _ => vec![Self::new(vector.array_child(), count * array_size)],
        };
        Self {
            values: vector.to_unified(count),
            children,
            array_size,
        }
    }

    /// [`Self::bytes`] of the rows `range`.
    pub fn bytes_of_range(&self, range: std::ops::Range<usize>) -> usize {
        let width = |bytes: usize| range.len() * (bytes + bytes / 2);
        match self.values.physical_type() {
            PhysicalType::Struct => {
                let fields = self.children.iter();
                fields.map(|field| field.bytes_of_range(range.clone())).sum()
            }
            PhysicalType::List => {
                let elements: usize = self
                    .element_ranges(range.clone())
                    .into_iter()
                    .map(|elements| self.children[0].bytes_of_range(elements))
                    .sum();
                width(size_of::<usize>()) + elements
            }
            PhysicalType::Array => {
                let size = self.array_size;
                self.children[0].bytes_of_range(range.start * size..range.end * size)
            }
            PhysicalType::Varchar => {
                let valid = range.clone().filter(|&row| self.values.is_valid(row));
                let texts: usize = valid.map(|row| self.values.str_at(row).len()).sum();
                width(size_of::<usize>()) + texts * 3 / 2
            }
            physical => width(physical.size().max(1)),
        }
    }

    /// Where the elements of the lists `range` are, in order: those of lists that lie one after another as one range.
    fn element_ranges(&self, range: std::ops::Range<usize>) -> Vec<std::ops::Range<usize>> {
        let entries = self.values.data::<ListEntry>();
        let mut ranges: Vec<std::ops::Range<usize>> = Vec::new();
        for row in range {
            let index = self.values.sel.get(row);
            if !self.values.validity.is_valid(index) || entries[index].length == 0 {
                continue;
            }
            let elements = element_range(&entries[index]);
            match ranges.last_mut() {
                Some(last) if last.end == elements.start => last.end = elements.end,
                _ => ranges.push(elements),
            }
        }
        ranges
    }

    /// Whether [`Self::new`] of `vector` takes the same time whatever its rows.
    pub fn lies_ready(vector: &Vector) -> bool {
        vector.vector_type() == VectorType::Flat
            && match vector.physical_type() {
                PhysicalType::Struct => vector.struct_children().iter().all(Self::lies_ready),
                PhysicalType::List => Self::lies_ready(vector.list_child()),
                PhysicalType::Array => Self::lies_ready(vector.array_child()),
                _ => true,
            }
    }

    /// About what `rows` take in columns, room to grow included.
    pub fn bytes(&self, rows: &[usize]) -> usize {
        let width = |bytes: usize| rows.len() * (bytes + bytes / 2);
        match self.values.physical_type() {
            PhysicalType::Struct => self.children.iter().map(|field| field.bytes(rows)).sum(),
            PhysicalType::List => {
                let entries = self.values.data::<ListEntry>();
                let valid = rows.iter().filter(|&&row| self.values.is_valid(row));
                let ranges = valid.map(|&row| element_range(&entries[self.values.sel.get(row)]));
                let elements: Vec<usize> = ranges.flatten().collect();
                width(size_of::<usize>()) + self.children[0].bytes(&elements)
            }
            PhysicalType::Array => {
                let size = self.array_size;
                let elements: Vec<usize> = rows.iter().flat_map(|row| row * size..(row + 1) * size).collect();
                self.children[0].bytes(&elements)
            }
            PhysicalType::Varchar => {
                let valid = rows.iter().filter(|&&row| self.values.is_valid(row));
                let texts: usize = valid.map(|&row| self.values.str_at(row).len()).sum();
                width(size_of::<usize>()) + texts * 3 / 2
            }
            physical => width(physical.size().max(1)),
        }
    }
}

fn element_range(entry: &ListEntry) -> std::ops::Range<usize> {
    entry.offset as usize..(entry.offset + entry.length) as usize
}

impl KeptColumn {
    /// Of values of `ty`; `None` for a type whose values are not kept as columns.
    pub fn new(ty: &LogicalType) -> Option<Self> {
        let elements = || Some(Box::new(Self::new(ty.child_type()?)?));
        let data = match ty.physical_type() {
            PhysicalType::Struct => ColumnData::Struct {
                len: 0,
                fields: ty
                    .struct_children()
                    .iter()
                    .map(|(_, field)| Self::new(field))
                    .collect::<Option<_>>()?,
            },
            PhysicalType::List => ColumnData::List {
                ends: Vec::new(),
                elements: elements()?,
            },
            PhysicalType::Array => ColumnData::Array {
                len: 0,
                size: ty.array_size()? as usize,
                elements: elements()?,
            },
            physical => ColumnData::Flat(KeptData::new(physical)?),
        };
        Some(Self {
            data,
            nulls: Vec::new(),
        })
    }

    /// Whether values of `ty` can be kept.
    pub fn keeps(ty: &LogicalType) -> bool {
        match ty.physical_type() {
            PhysicalType::Struct => ty.struct_children().iter().all(|(_, field)| Self::keeps(field)),
            PhysicalType::List | PhysicalType::Array => ty.child_type().is_some_and(Self::keeps),
            physical => KeptData::keeps(physical),
        }
    }

    /// What a column of the nested `ty` takes before the first value, with the columns of what is in it; 0 for other
    /// types.
    pub fn empty_bytes(ty: &LogicalType) -> usize {
        fn columns(ty: &LogicalType) -> usize {
            let children: usize = ty.struct_children().iter().map(|(_, field)| columns(field)).sum();
            1 + children + ty.child_type().map_or(0, columns)
        }
        match ty.is_nested() {
            // (and what the allocator adds for the values of each)
            true => columns(ty) * (size_of::<Self>() + 16),
            false => 0,
        }
    }

    pub fn len(&self) -> usize {
        match &self.data {
            ColumnData::Flat(data) => data.len(),
            ColumnData::Struct { len, .. } | ColumnData::Array { len, .. } => *len,
            ColumnData::List { ends, .. } => ends.len(),
        }
    }

    pub fn append(&mut self, other: Self) -> Result<()> {
        let start = self.len();
        self.nulls.extend(other.nulls.iter().map(|at| start + at));
        match (&mut self.data, other.data) {
            (ColumnData::Flat(data), ColumnData::Flat(others)) => data.append(others),
            (
                ColumnData::Struct { len, fields },
                ColumnData::Struct {
                    len: more,
                    fields: others,
                },
            ) => {
                *len += more;
                fields
                    .iter_mut()
                    .zip(others)
                    .try_for_each(|(field, other)| field.append(other))
            }
            (
                ColumnData::List { ends, elements },
                ColumnData::List {
                    ends: more,
                    elements: others,
                },
            ) => {
                let start = elements.len();
                ends.extend(more.iter().map(|end| start + end));
                elements.append(*others)
            }
            (
                ColumnData::Array { len, elements, .. },
                ColumnData::Array {
                    len: more,
                    elements: others,
                    ..
                },
            ) => {
                *len += more;
                elements.append(*others)
            }
            _ => Err(failure()),
        }
    }

    /// The values `range` of `values`, which are not nested, NULLs included.
    pub fn extend(&mut self, values: &UnifiedFormat, range: std::ops::Range<usize>) {
        fn numbers<T: KeptNumber>(kept: &mut Vec<T>, values: &UnifiedFormat, range: std::ops::Range<usize>) {
            let data = values.data::<T>();
            match &values.sel {
                SelectionVector::Identity => kept.extend_from_slice(&data[range]),
                sel => kept.extend(range.map(|at| data[sel.get(at)])),
            }
        }
        let start = self.len();
        let ColumnData::Flat(data) = &mut self.data else {
            unreachable!("values of a type that is not nested");
        };
        let all_valid = values.validity.all_valid();
        if !all_valid {
            let nulls = range.clone().enumerate().filter(|&(_, at)| !values.is_valid(at));
            self.nulls.extend(nulls.map(|(place, _)| start + place));
        }
        each_kept!(data, kept => numbers(kept, values, range), texts => {
            for at in range {
                // (what a NULL row holds may point nowhere)
                texts.push(if all_valid || values.is_valid(at) { values.str_at(at) } else { &[] });
            }
        });
    }

    /// Row `row` of `rows`.
    fn push(&mut self, rows: &KeptRows, row: usize) {
        let index = rows.values.sel.get(row);
        if !rows.values.validity.is_valid(index) {
            return self.push_null();
        }
        match &mut self.data {
            ColumnData::Flat(data) => push(data, &rows.values, row, index),
            ColumnData::Struct { len, fields } => {
                *len += 1;
                for (field, values) in fields.iter_mut().zip(&rows.children) {
                    field.push(values, row);
                }
            }
            ColumnData::List { ends, elements } => {
                let range = element_range(&rows.values.data::<ListEntry>()[index]);
                elements.push_range(&rows.children[0], range);
                ends.push(elements.len());
            }
            ColumnData::Array { len, size, elements } => {
                *len += 1;
                elements.push_range(&rows.children[0], row * *size..(row + 1) * *size);
            }
        }
    }

    /// The rows `range` of `rows`, column by column.
    pub fn extend_rows(&mut self, rows: &KeptRows, range: std::ops::Range<usize>) {
        if matches!(self.data, ColumnData::Flat(_)) {
            return self.extend(&rows.values, range);
        }
        if rows.values.validity.all_valid() {
            return self.extend_valid(rows, range);
        }
        // the rows between two NULLs together
        let mut start = range.start;
        for row in range.clone().filter(|&row| !rows.values.is_valid(row)) {
            self.extend_valid(rows, start..row);
            self.push_null();
            start = row + 1;
        }
        self.extend_valid(rows, start..range.end);
    }

    /// [`Self::extend_rows`] of values of a nested type, none of them NULL.
    fn extend_valid(&mut self, rows: &KeptRows, range: std::ops::Range<usize>) {
        if range.is_empty() {
            return;
        }
        match &mut self.data {
            ColumnData::Flat(_) => self.extend(&rows.values, range),
            ColumnData::Struct { len, fields } => {
                *len += range.len();
                for (field, values) in fields.iter_mut().zip(&rows.children) {
                    field.extend_rows(values, range.clone());
                }
            }
            ColumnData::List { ends, elements } => {
                let entries = rows.values.data::<ListEntry>();
                let mut end = elements.len();
                ends.extend(range.clone().map(|row| {
                    end += entries[rows.values.sel.get(row)].length as usize;
                    end
                }));
                for elements_of in rows.element_ranges(range) {
                    elements.extend_rows(&rows.children[0], elements_of);
                }
            }
            ColumnData::Array { len, size, elements } => {
                *len += range.len();
                elements.extend_rows(&rows.children[0], range.start * *size..range.end * *size);
            }
        }
    }

    fn push_range(&mut self, rows: &KeptRows, range: std::ops::Range<usize>) {
        match self.data {
            ColumnData::Flat(_) => self.extend(&rows.values, range),
            _ => range.for_each(|row| self.push(rows, row)),
        }
    }

    fn push_null(&mut self) {
        self.nulls.push(self.len());
        match &mut self.data {
            ColumnData::Flat(data) => {
                each_kept!(data, values => values.push(Default::default()), texts => texts.push(&[]));
            }
            ColumnData::Struct { len, fields } => {
                *len += 1;
                fields.iter_mut().for_each(Self::push_null);
            }
            ColumnData::List { ends, elements } => ends.push(elements.len()),
            ColumnData::Array { len, size, elements } => {
                *len += 1;
                (0..*size).for_each(|_| elements.push_null());
            }
        }
    }

    /// The values into `child`, from its row `at` on, which has room for them.
    pub fn write(&self, child: &mut Vector, at: usize) {
        fn numbers<T: KeptNumber>(values: &[T], child: &mut Vector, at: usize) {
            child.data_mut::<T>()[at..at + values.len()].copy_from_slice(values);
        }
        match &self.data {
            ColumnData::Flat(data) => each_kept!(data, values => numbers(values, child, at), texts => {
                for text in 0..texts.ends.len() {
                    child.set_str(at + text, texts.get(text));
                }
            }),
            ColumnData::Struct { fields, .. } => {
                for (field, column) in fields.iter().zip(child.struct_children_mut()) {
                    field.write(column, at);
                }
            }
            ColumnData::List { ends, elements } => {
                let first = child.list_size();
                child.set_list_size(first + elements.len());
                elements.write(child.list_child_mut(), first);
                let mut start = 0;
                for (entry, &end) in child.data_mut::<ListEntry>()[at..].iter_mut().zip(ends) {
                    *entry = ListEntry::new((first + start) as u64, (end - start) as u64);
                    start = end;
                }
            }
            ColumnData::Array { size, elements, .. } => elements.write(child.array_child_mut(), at * size),
        }
        for &null in &self.nulls {
            child.set_null(at + null, true);
        }
    }

    /// The values of `parts`, columns of one type, one part after another into `child`, from its row `at` on, which has
    /// room for them and only valid rows from there. `run` puts the parts on threads. Texts are taken over rather than
    /// copied, so this is for many values.
    pub(crate) fn write_parts(parts: Vec<Self>, child: &mut Vector, at: usize, run: Run) -> Result<()> {
        let mut starts = Vec::with_capacity(parts.len());
        let mut next = at;
        for part in &parts {
            starts.push(next);
            next += part.len();
        }
        let (data, nulls): (Vec<ColumnData>, Vec<Vec<usize>>) =
            parts.into_iter().map(|part| (part.data, part.nulls)).unzip();
        match data.first() {
            None => return Ok(()),
            Some(ColumnData::Flat(_)) => {
                let parts = data.into_iter().map(|part| match part {
                    ColumnData::Flat(values) => Ok(values),
                    _ => Err(failure()),
                });
                KeptData::write_parts(parts.collect::<Result<_>>()?, child, at, run)?;
            }
            Some(ColumnData::Struct { .. }) => {
                let mut columns: Vec<Vec<Self>> = child.struct_children().iter().map(|_| Vec::new()).collect();
                for part in data {
                    let ColumnData::Struct { fields, .. } = part else {
                        return Err(failure());
                    };
                    for (column, field) in columns.iter_mut().zip(fields) {
                        column.push(field);
                    }
                }
                for (field, parts) in child.struct_children_mut().iter_mut().zip(columns) {
                    Self::write_parts(parts, field, at, run)?;
                }
            }
            Some(ColumnData::List { .. }) => {
                let first = child.list_size();
                let mut total = first;
                let (mut lists, mut columns) = (Vec::new(), Vec::new());
                for part in data {
                    let ColumnData::List { ends, elements } = part else {
                        return Err(failure());
                    };
                    lists.push((total, ends));
                    total += elements.len();
                    columns.push(*elements);
                }
                child.set_list_size(total);
                Self::write_parts(columns, child.list_child_mut(), first, run)?;
                let slots = &mut child.data_mut::<ListEntry>()[at..next];
                let tasks = split(lists, slots, |(_, ends)| ends.len());
                run_parts(next - at, tasks.len(), run, &|task| {
                    let Some(((first, ends), entries)) = tasks[task].lock().take() else {
                        return;
                    };
                    let mut start = 0;
                    for (entry, end) in entries.iter_mut().zip(ends) {
                        *entry = ListEntry::new((first + start) as u64, (end - start) as u64);
                        start = end;
                    }
                })?;
            }
            Some(&ColumnData::Array { size, .. }) => {
                let parts = data.into_iter().map(|part| match part {
                    ColumnData::Array { elements, .. } => Ok(*elements),
                    _ => Err(failure()),
                });
                Self::write_parts(parts.collect::<Result<_>>()?, child.array_child_mut(), at * size, run)?;
            }
        }
        // (what is in a NULL is NULL in its own column)
        for (start, nulls) in starts.into_iter().zip(nulls) {
            nulls
                .into_iter()
                .for_each(|null| child.validity_mut().set_invalid(start + null));
        }
        Ok(())
    }

    /// Writes a piece of the values, from `from` on, and says how many they are.
    pub fn put(&self, out: &mut Vec<u8>, from: usize) -> usize {
        let count = self.piece(from);
        self.put_range(from..from + count, out);
        count
    }

    /// [`KeptData::piece`]
    fn piece(&self, from: usize) -> usize {
        /// how many values without anything in them go together
        const EMPTY: usize = PIECE_BYTES / 8;
        let left = self.len() - from;
        let count = match &self.data {
            ColumnData::Flat(data) => return data.piece(from),
            ColumnData::Struct { fields, .. } => {
                let pieces = fields.iter().map(|field| field.piece(from));
                pieces.min().unwrap_or(EMPTY) / fields.len().max(1)
            }
            ColumnData::List { ends, elements } => {
                let start = if from == 0 { 0 } else { ends[from - 1] };
                let last = match start < elements.len() {
                    true => start + elements.piece(start),
                    false => start,
                };
                ends[from..].partition_point(|&end| end <= last).min(EMPTY)
            }
            ColumnData::Array { size, elements, .. } if left > 0 => elements.piece(from * size) / size,
            ColumnData::Array { .. } => 0,
        };
        count.max(1).min(left)
    }

    fn put_range(&self, range: std::ops::Range<usize>, out: &mut Vec<u8>) {
        match &self.data {
            ColumnData::Flat(data) => data.put(range.clone(), out),
            ColumnData::Struct { fields, .. } => {
                put_len(range.len(), out);
                fields.iter().for_each(|field| field.put_range(range.clone(), out));
            }
            ColumnData::List { ends, elements } => {
                put_len(range.len(), out);
                let first = if range.start == 0 { 0 } else { ends[range.start - 1] };
                let ends = &ends[range.clone()];
                ends.iter().for_each(|end| put_len(end - first, out));
                elements.put_range(first..ends.last().copied().unwrap_or(first), out);
            }
            ColumnData::Array { size, elements, .. } => {
                put_len(range.len(), out);
                elements.put_range(range.start * size..range.end * size, out);
            }
        }
        let first = self.nulls.partition_point(|&at| at < range.start);
        let last = self.nulls.partition_point(|&at| at < range.end);
        put_len(last - first, out);
        self.nulls[first..last]
            .iter()
            .for_each(|at| put_len(at - range.start, out));
    }

    /// The values of `ty` that [`Self::put`] wrote.
    pub fn take(ty: &LogicalType, bytes: &mut &[u8]) -> Result<Self> {
        let mut column = Self::new(ty).ok_or_else(failure)?;
        column.fill(bytes)?;
        Ok(column)
    }

    /// [`Self::take`] into a column without values.
    fn fill(&mut self, bytes: &mut &[u8]) -> Result<()> {
        match &mut self.data {
            ColumnData::Flat(data) => data.take(bytes)?,
            ColumnData::Struct { len, fields } => {
                *len = next_len(bytes)?;
                fields.iter_mut().try_for_each(|field| field.fill(bytes))?;
            }
            ColumnData::List { ends, elements } => {
                for _ in 0..next_len(bytes)? {
                    ends.push(next_len(bytes)?);
                }
                elements.fill(bytes)?;
            }
            ColumnData::Array { len, elements, .. } => {
                *len = next_len(bytes)?;
                elements.fill(bytes)?;
            }
        }
        for _ in 0..next_len(bytes)? {
            self.nulls.push(next_len(bytes)?);
        }
        Ok(())
    }
}

/// What the rows of a quantile have in common.
#[derive(Debug)]
pub struct QuantileArguments {
    /// of the values
    ty: LogicalType,
    /// a row with the fractions, and NULL for its value
    row: Value,
}

impl QuantileArguments {
    /// Of values of type `ty` with the arguments of `row`, a row of the aggregate; of a median without one.
    pub fn new(ty: LogicalType, row: Option<&Value>) -> Self {
        let mut fields = vec![("a0".to_string(), Value::null(ty.clone()))];
        if let Some(ValueData::Struct(values)) = row.map(Value::data) {
            fields.extend(
                values
                    .iter()
                    .enumerate()
                    .skip(1)
                    .map(|(at, value)| (format!("a{at}"), value.clone())),
            );
        }
        Self {
            ty,
            row: Value::struct_value(fields),
        }
    }

    pub fn ty(&self) -> &LogicalType {
        &self.ty
    }

    pub fn row(&self) -> &Value {
        &self.row
    }
}

/// How many values of another state stay in a list of their own rather than be copied.
const APART_VALUES: usize = 1 << 15;
/// From how many values on a quantile looks for them in a pass over all ([`super::ranks`]) rather than move them about.
const RANKED_VALUES: usize = 1 << 17;

/// The state of `median`, `quantile_cont`, `quantile_disc` and `mad`: the values that are not NULL.
#[derive(Debug, Clone)]
pub struct KeptQuantile {
    data: KeptData,
    /// The values of other states, where they are so many that they stay as they are ([`super::ranks`]).
    apart: Vec<KeptData>,
    arguments: Arc<QuantileArguments>,
}

impl KeptQuantile {
    /// Whether the values of `ty` order as [`KeptNumber::order`] and the bytes of texts do, as their sort keys do.
    pub fn orders(ty: &LogicalType) -> bool {
        super::aggregates::ordered_as_stored(ty)
            || matches!(
                ty.id(),
                LogicalTypeId::Float
                    | LogicalTypeId::Double
                    | LogicalTypeId::Interval
                    | LogicalTypeId::Varchar
                    | LogicalTypeId::Blob
            )
    }

    /// Whether values of `ty` that order as equal are the same value ([`KeptNumber::EXACT`]).
    pub fn orders_exactly(ty: &LogicalType) -> bool {
        Self::orders(ty) && ty.id() != LogicalTypeId::Interval
    }

    pub fn new(arguments: Arc<QuantileArguments>) -> Result<Self> {
        Ok(Self {
            data: KeptData::new(arguments.ty.physical_type()).ok_or_else(failure)?,
            apart: Vec::new(),
            arguments,
        })
    }

    pub fn len(&self) -> usize {
        self.data.len() + self.apart.iter().map(KeptData::len).sum::<usize>()
    }

    pub fn arguments(&self) -> &Arc<QuantileArguments> {
        &self.arguments
    }

    pub fn append(&mut self, other: Self) -> Result<()> {
        for data in std::iter::once(other.data).chain(other.apart) {
            if data.len() >= APART_VALUES && data.exact_numbers() {
                self.apart.push(data);
            } else {
                self.data.append(data)?;
            }
        }
        Ok(())
    }

    /// Writes a piece of the values from `from` on, and says how many it has.
    pub fn put(&self, out: &mut Vec<u8>, mut from: usize) -> usize {
        let mut data = &self.data;
        for next in &self.apart {
            if from < data.len() {
                break;
            }
            from -= data.len();
            data = next;
        }
        let count = data.piece(from);
        data.put(from..from + count, out);
        count
    }

    /// Puts all values into one list.
    fn join(&mut self) -> Result<()> {
        std::mem::take(&mut self.apart)
            .into_iter()
            .try_for_each(|data| self.data.append(data))
    }

    pub fn take(&mut self, bytes: &mut &[u8]) -> Result<()> {
        self.data.take(bytes)
    }

    /// The result where it is a DOUBLE of numbers, without a [`Value`] in between: `Some(None)` is NULL.
    pub(crate) fn double(&mut self, kind: Holistic, ty: &LogicalType, run: Run) -> Result<Option<Option<f64>>> {
        if *ty != LogicalType::DOUBLE {
            return Ok(None);
        }
        let count = self.len();
        if kind == Holistic::Mad {
            self.join()?;
            let KeptData::Double(values) = &mut self.data else {
                return Err(failure());
            };
            return Ok(Some((count > 0).then(|| mad(values))));
        }
        let Some(quantile) = Quantile::new(kind, self.arguments.row.clone(), ty)? else {
            return Err(failure());
        };
        if !quantile.is_double(ty) {
            return Ok(None);
        }
        if count == 0 {
            return Ok(Some(None));
        }
        macro_rules! doubles {
            ($variant:ident, $values:expr, $number:expr) => {{
                if count >= RANKED_VALUES {
                    let mut lists = vec![$values.as_slice()];
                    for data in &self.apart {
                        let KeptData::$variant(values) = data else {
                            return Err(failure());
                        };
                        lists.push(values);
                    }
                    let ranks = std::cell::RefCell::new(Ranks::new(lists, run));
                    let failed = std::cell::RefCell::new(None);
                    let result = quantile.double(count, |at| match ranks.borrow_mut().value(at) {
                        Ok(value) => $number(value),
                        Err(error) => {
                            *failed.borrow_mut() = Some(error);
                            0.0
                        }
                    });
                    return failed.into_inner().map_or(Ok(Some(Some(result))), Err);
                }
                let values = std::cell::RefCell::new($values);
                quantile.double(count, |at| {
                    $number(
                        *values
                            .borrow_mut()
                            .select_nth_unstable_by(at, KeptNumber::order)
                            .1,
                    )
                })
            }};
        }
        if count < RANKED_VALUES {
            self.join()?;
        }
        Ok(Some(Some(match &mut self.data {
            KeptData::Double(values) => doubles!(Double, values, |v: f64| v),
            KeptData::Int8(values) => doubles!(Int8, values, f64::from),
            KeptData::Int16(values) => doubles!(Int16, values, f64::from),
            KeptData::Int32(values) => doubles!(Int32, values, f64::from),
            KeptData::Int64(values) => doubles!(Int64, values, |v: i64| v as f64),
            KeptData::UInt8(values) => doubles!(UInt8, values, f64::from),
            KeptData::UInt16(values) => doubles!(UInt16, values, f64::from),
            KeptData::UInt32(values) => doubles!(UInt32, values, f64::from),
            // (the others by the cast of their values)
            _ => return Ok(None),
        })))
    }

    /// The result, of type `ty`. The values change places.
    pub(crate) fn finish(&mut self, kind: Holistic, ty: &LogicalType, run: Run) -> Result<Value> {
        if let Some(result) = self.double(kind, ty, run)? {
            return Ok(result.map_or_else(|| Value::null(ty.clone()), Value::double));
        }
        let count = self.len();
        if count == 0 {
            return Ok(Value::null(ty.clone()));
        }
        let Some(quantile) = Quantile::new(kind, self.arguments.row.clone(), ty)? else {
            return Err(failure());
        };
        let mut sorted = quantile.fraction_count() > SELECTED_FRACTIONS;
        if count >= RANKED_VALUES && self.data.exact_numbers() {
            let places = quantile.places(count);
            // one thread with places all over puts its values in order, if there is room for that
            let alone = run.threads() == 1 && self.apart.is_empty() && super::ranks::are_all_over(&places, count);
            let room = if alone {
                run.room(self.data.sort_bytes()).ok()
            } else {
                None
            };
            if room.is_none() {
                return self.ranked(&quantile, &places, ty, run);
            }
            self.data.sort();
            sorted = true;
        } else {
            self.join()?;
            if sorted {
                self.data.sort();
            }
        }
        let mut failed = None;
        let (data, of) = (&mut self.data, &self.arguments.ty);
        let result = quantile.value(count, ty, |at| {
            let value = if sorted {
                data.value(at, of)
            } else {
                data.select(at, of)
            };
            value.unwrap_or_else(|error| {
                failed = Some(error);
                Value::null(of.clone())
            })
        });
        failed.map_or(result, Err)
    }

    /// [`Self::finish`] of many numbers.
    fn ranked(&self, quantile: &Quantile, places: &[usize], ty: &LogicalType, run: Run) -> Result<Value> {
        let count = self.len();
        macro_rules! ranked {
            ($($variant:ident)*) => {
                match &self.data {
                    $(KeptData::$variant(values) => {
                        let mut lists = vec![values.as_slice()];
                        for data in &self.apart {
                            let KeptData::$variant(values) = data else {
                                return Err(failure());
                            };
                            lists.push(values);
                        }
                        let mut ranks = Ranks::new(lists, run);
                        if quantile.fraction_count() > 1 {
                            ranks.look_for(places)?;
                        }
                        let mut failed = None;
                        let result = quantile.value(count, ty, |at| {
                            let of = &self.arguments.ty;
                            let value = ranks.value(at).and_then(|value| Value::new(of.clone(), value.data()));
                            value.unwrap_or_else(|error| {
                                failed = Some(error);
                                Value::null(of.clone())
                            })
                        });
                        failed.map_or(result, Err)
                    })*
                    KeptData::Interval(_) | KeptData::Text(_) => Err(failure()),
                }
            };
        }
        ranked!(Bool Int8 Int16 Int32 Int64 Int128 UInt8 UInt16 UInt32 UInt64 UInt128 Float Double)
    }
}

/// `mad` of at least one number, as [`super::holistic::finish`] computes it: the median of the distances from the
/// median, both the middle of the values in the total order of doubles.
fn mad(values: &mut [f64]) -> f64 {
    fn median(values: &mut [f64]) -> f64 {
        let middle = values.len() / 2;
        let odd = values.len() % 2 == 1;
        let (below, &mut high, _) = values.select_nth_unstable_by(middle, f64::total_cmp);
        if odd {
            return high;
        }
        let low = below.iter().copied().max_by(f64::total_cmp).unwrap_or(high);
        (low + high) / 2.0
    }
    let center = median(values);
    values.iter_mut().for_each(|value| *value = (*value - center).abs());
    median(values)
}

/// Rows `rows` of `values`, as (row, group) pairs, into the data `state` has for each group, which skips NULLs.
pub fn keep_values<S>(
    values: &UnifiedFormat,
    rows: &[(usize, usize)],
    states: &mut [S],
    mut state: impl FnMut(&mut S) -> Result<&mut KeptQuantile>,
) -> Result<()> {
    for &(row, group) in rows {
        let index = values.sel.get(row);
        if !values.validity.is_valid(index) {
            continue;
        }
        push(&mut state(&mut states[group])?.data, values, row, index);
    }
    Ok(())
}

/// [`keep_values`] of lists of values that are not nested, which keep NULLs too.
pub fn keep_column<S>(
    values: &UnifiedFormat,
    rows: &[(usize, usize)],
    states: &mut [S],
    mut state: impl FnMut(&mut S) -> Result<&mut KeptColumn>,
) -> Result<()> {
    for &(row, group) in rows {
        let index = values.sel.get(row);
        let column = state(&mut states[group])?;
        let ColumnData::Flat(data) = &mut column.data else {
            return Err(failure());
        };
        if values.validity.is_valid(index) {
            push(data, values, row, index);
        } else {
            column.push_null();
        }
    }
    Ok(())
}

/// [`keep_column`] of values of nested types.
pub fn keep_nested<S>(
    values: &KeptRows,
    rows: &[(usize, usize)],
    states: &mut [S],
    mut state: impl FnMut(&mut S) -> Result<&mut KeptColumn>,
) -> Result<()> {
    for &(row, group) in rows {
        state(&mut states[group])?.push(values, row);
    }
    Ok(())
}

#[inline]
fn push(data: &mut KeptData, values: &UnifiedFormat, row: usize, index: usize) {
    fn number<T: KeptNumber>(kept: &mut Vec<T>, values: &UnifiedFormat, index: usize) {
        kept.push(values.data::<T>()[index]);
    }
    each_kept!(data, kept => number(kept, values, index), texts => texts.push(values.str_at(row)));
}

/// The state of `approx_top_k`: the values that are not NULL in the order they first came, with how many rows had each.
#[derive(Debug, Clone)]
pub struct CountedValues {
    /// how many values to give: the second argument of the first row
    top: Value,
    values: Vec<(Value, u64)>,
    /// where in `values` the value of a sort key is
    places: hashbrown::HashMap<Box<[u8]>, usize>,
    /// what the texts and keys take
    apart: usize,
}

impl CountedValues {
    pub fn new(top: Value) -> Self {
        Self {
            top,
            values: Vec::new(),
            places: hashbrown::HashMap::new(),
            apart: 0,
        }
    }

    /// Counts `count` more rows of the value whose sort key is `key`, which `value` gives if it is new.
    pub fn add(&mut self, key: &[u8], count: u64, value: impl FnOnce() -> Value) {
        if let Some(&at) = self.places.get(key) {
            self.values[at].1 += count;
            return;
        }
        let value = value();
        self.apart += key.len()
            + match value.data() {
                ValueData::Bytes(bytes) => bytes.len(),
                ValueData::List(values) | ValueData::Struct(values) => std::mem::size_of_val(values.as_slice()),
                _ => 0,
            };
        self.places.insert(key.into(), self.values.len());
        self.values.push((value, count));
    }

    /// The values of these rows and then those of `other`.
    pub fn append(&mut self, other: Self) {
        let mut keys: Vec<Box<[u8]>> = vec![Box::default(); other.values.len()];
        for (key, at) in other.places {
            keys[at] = key;
        }
        for ((value, count), key) in other.values.into_iter().zip(keys) {
            self.add(&key, count, || value);
        }
    }

    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// About what it takes, room to grow included.
    pub fn bytes(&self) -> usize {
        let place = std::mem::size_of::<(Box<[u8]>, usize)>() + 1;
        self.values.capacity() * std::mem::size_of::<(Value, u64)>() + self.places.capacity() * place + self.apart
    }

    /// The most frequent values, of those as frequent the one that came first.
    pub fn finish(&self, ty: &LogicalType) -> Result<Value> {
        let top = super::holistic::top_k_count(&self.top)?;
        let mut ranked: Vec<&(Value, u64)> = self.values.iter().collect();
        ranked.sort_by_key(|(_, count)| std::cmp::Reverse(*count));
        let items = ranked.into_iter().take(top).map(|(value, _)| value.clone()).collect();
        Value::new(ty.clone(), ValueData::List(items))
    }

    /// The state as a value, for [`Self::from_value`].
    pub fn to_value(&self) -> Result<Value> {
        let mut keys = vec![Value::sql_null(); self.values.len()];
        for (key, &at) in &self.places {
            keys[at] = Value::blob(key.to_vec());
        }
        let of = |ty: LogicalType, values| Value::new(LogicalType::list(ty), ValueData::List(values));
        let ty = self
            .values
            .first()
            .map_or(LogicalType::SQLNULL, |(value, _)| value.logical_type().clone());
        Ok(Value::struct_value(vec![
            ("top".into(), self.top.clone()),
            ("keys".into(), of(LogicalType::BLOB, keys)?),
            (
                "values".into(),
                of(ty, self.values.iter().map(|(value, _)| value.clone()).collect())?,
            ),
            (
                "counts".into(),
                of(
                    LogicalType::UBIGINT,
                    self.values.iter().map(|&(_, count)| Value::ubigint(count)).collect(),
                )?,
            ),
        ]))
    }

    pub fn from_value(value: &Value) -> Result<Self> {
        let ValueData::Struct(fields) = value.data() else {
            return Err(failure());
        };
        let [top, keys, values, counts] = fields.as_slice() else {
            return Err(failure());
        };
        let (ValueData::List(keys), ValueData::List(values), ValueData::List(counts)) =
            (keys.data(), values.data(), counts.data())
        else {
            return Err(failure());
        };
        let mut state = Self::new(top.clone());
        for ((key, value), count) in keys.iter().zip(values).zip(counts) {
            let (ValueData::Bytes(key), ValueData::UInt64(count)) = (key.data(), count.data()) else {
                return Err(failure());
            };
            state.add(key, *count, || value.clone());
        }
        Ok(state)
    }
}

/// The state of `string_agg`: each text that is not NULL after its row's separator. The first separator is not part of
/// the result, only of what the states of earlier rows are combined with.
#[derive(Debug, Clone)]
pub struct Joined {
    bytes: Vec<u8>,
    /// how long the first separator is
    skip: usize,
}

impl Joined {
    pub fn new(separator: &[u8], text: &[u8]) -> Self {
        let mut joined = Self {
            bytes: Vec::with_capacity(separator.len() + text.len()),
            skip: separator.len(),
        };
        joined.push(separator, text);
        joined
    }

    pub fn push(&mut self, separator: &[u8], text: &[u8]) {
        self.bytes.extend_from_slice(separator);
        self.bytes.extend_from_slice(text);
    }

    pub fn append(&mut self, other: &Self) {
        self.bytes.extend_from_slice(&other.bytes);
    }

    pub fn len(&self) -> usize {
        self.bytes.len()
    }

    pub fn text(&self) -> &[u8] {
        &self.bytes[self.skip..]
    }

    /// The text, in the memory that has it.
    pub fn into_text(mut self) -> Vec<u8> {
        self.bytes.drain(..self.skip);
        self.bytes
    }

    pub fn put(&self, out: &mut Vec<u8>, from: usize) -> usize {
        let count = (self.bytes.len() - from).min(PIECE_BYTES);
        put_len(self.skip, out);
        out.extend_from_slice(&self.bytes[from..from + count]);
        count
    }

    pub fn take(mut bytes: &[u8]) -> Result<Self> {
        let skip = next_len(&mut bytes)?;
        Ok(Self {
            bytes: bytes.to_vec(),
            skip,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::holistic::finish;
    use super::*;

    fn kept(ty: &LogicalType, values: &[Value], fractions: Option<&Value>) -> (KeptQuantile, Vec<Value>) {
        let row = |value: &Value| match fractions {
            Some(fractions) => {
                Value::struct_value(vec![("a0".into(), value.clone()), ("a1".into(), fractions.clone())])
            }
            None => value.clone(),
        };
        let rows: Vec<Value> = values.iter().map(row).collect();
        let first = row(&Value::null(ty.clone()));
        let arguments = QuantileArguments::new(ty.clone(), fractions.map(|_| &first));
        let mut state = [KeptQuantile::new(Arc::new(arguments)).unwrap()];
        let mut vector = Vector::new(ty.clone(), values.len().max(1));
        for (at, value) in values.iter().enumerate() {
            vector.set_value(at, value).unwrap();
        }
        let pairs: Vec<(usize, usize)> = (0..values.len()).map(|row| (row, 0)).collect();
        keep_values(&vector.to_unified(values.len()), &pairs, &mut state, |state| Ok(state)).unwrap();
        let [state] = state;
        (state, rows)
    }

    /// Kept values give the result their rows give ([`finish`]), also after they went through bytes in pieces.
    #[test]
    fn quantiles_of_kept_values_are_those_of_their_rows() {
        let double = |v: &[f64]| {
            (
                LogicalType::DOUBLE,
                v.iter().map(|&v| Value::double(v)).collect::<Vec<_>>(),
            )
        };
        let bigint = |v: &[i64]| {
            (
                LogicalType::BIGINT,
                v.iter().map(|&v| Value::bigint(v)).collect::<Vec<_>>(),
            )
        };
        let text = |v: &[&str]| {
            let values: Vec<Value> = v.iter().map(|&v| Value::varchar(v.to_string())).collect();
            (LogicalType::VARCHAR, values)
        };
        let interval = |v: &[(i32, i32)]| {
            let values: Vec<Value> = v
                .iter()
                .map(|&(months, days)| Value::interval(Interval::new(months, days, 0)))
                .collect();
            (LogicalType::INTERVAL, values)
        };
        let ubigint = |v: &[u64]| {
            (
                LogicalType::UBIGINT,
                v.iter().map(|&v| Value::ubigint(v)).collect::<Vec<_>>(),
            )
        };
        let mut nulls = bigint(&[4, 2]);
        nulls.1.insert(1, Value::null(LogicalType::BIGINT));
        let cases = [
            double(&[]),
            double(&[1.5]),
            double(&[3.0, f64::NAN, -1.0, f64::INFINITY]),
            double(&[0.1, 0.7, 0.3, 0.2, 0.2]),
            bigint(&[]),
            bigint(&[i64::MAX, i64::MIN, i64::MAX, i64::MAX - 1]),
            bigint(&[(1 << 53) + 1, (1 << 53) + 3]),
            nulls,
            ubigint(&[u64::MAX, 3, u64::MAX - 1]),
            text(&[
                "b",
                "",
                "a long text that is not inlined",
                "a",
                "a long text that is not",
            ]),
            interval(&[(1, 0), (0, 30), (0, 29), (2, 0)]),
        ];
        let list = Value::list(LogicalType::DOUBLE, [0.0, 0.25, 0.5, 0.9].map(Value::double).to_vec()).unwrap();
        for (ty, values) in &cases {
            let result = Holistic::Median.return_type(&LogicalType::DOUBLE, std::slice::from_ref(ty));
            let mut checks = vec![(Holistic::Median, None, result.clone())];
            for fraction in [0.0, 0.3, 0.5, 1.0, -0.3] {
                checks.push((Holistic::QuantileDisc, Some(Value::double(fraction)), ty.clone()));
                if *ty != LogicalType::VARCHAR {
                    checks.push((Holistic::QuantileCont, Some(Value::double(fraction)), result.clone()));
                }
            }
            checks.push((
                Holistic::QuantileDisc,
                Some(list.clone()),
                LogicalType::list(ty.clone()),
            ));
            if *ty == LogicalType::DOUBLE {
                checks.push((Holistic::Mad, None, ty.clone()));
            }
            for (kind, fractions, result) in checks {
                let (mut state, rows) = kept(ty, values, fractions.as_ref());
                let mut read = KeptQuantile::new(state.arguments.clone()).unwrap();
                let mut bytes = Vec::new();
                let mut from = 0;
                while from < state.len() {
                    bytes.clear();
                    from += state.put(&mut bytes, from);
                    read.take(&mut bytes.as_slice()).unwrap();
                }
                let expected = finish(kind, &rows, &result).unwrap().try_to_string().unwrap();
                for state in [&mut state, &mut read] {
                    let result = state
                        .finish(kind, &result, &crate::function::ranks::alone)
                        .unwrap()
                        .try_to_string()
                        .unwrap();
                    assert_eq!(result, expected, "{kind:?} {fractions:?} of {values:?}");
                }
            }
        }
    }

    /// Joined texts are those of all rows however their states were cut and combined.
    #[test]
    fn joined_texts_combine_in_order() {
        let mut whole = Joined::new(b", ", b"a");
        whole.push(b"--", b"");
        whole.push(b", ", &vec![b'x'; PIECE_BYTES]);
        let mut read: Option<Joined> = None;
        let mut from = 0;
        while from < whole.len() {
            let mut bytes = Vec::new();
            from += whole.put(&mut bytes, from);
            let piece = Joined::take(&bytes).unwrap();
            match &mut read {
                Some(read) => read.append(&piece),
                None => read = Some(piece),
            }
        }
        let read = read.unwrap();
        assert_eq!(read.text(), whole.text());
        assert!(whole.text().starts_with(b"a--, xx"));
        assert_eq!(read.clone().into_text(), whole.text());
    }

    /// Lists of nested values are those of their rows, also after they went through bytes in pieces and were combined.
    #[test]
    fn kept_columns_are_their_rows() {
        let number = |v: i32| Value::integer(v);
        let text = |v: i32| {
            Value::varchar(format!("text {v} that is not inlined at times")[..5 + v as usize % 30].to_string())
        };
        let null = |ty: &LogicalType| Value::null(ty.clone());
        let numbers = LogicalType::list(LogicalType::INTEGER);
        let list = |v: i32| Value::list(LogicalType::INTEGER, (0..v % 40).map(number).collect()).unwrap();
        let pair = LogicalType::struct_type(vec![
            ("a".into(), LogicalType::INTEGER),
            ("b".into(), LogicalType::VARCHAR),
            ("c".into(), numbers.clone()),
        ]);
        let struct_of = |v: i32| {
            let b = if v % 3 == 0 {
                null(&LogicalType::VARCHAR)
            } else {
                text(v)
            };
            let c = if v % 5 == 0 { null(&numbers) } else { list(v) };
            Value::struct_value(vec![("a".into(), number(v)), ("b".into(), b), ("c".into(), c)])
        };
        let structs = LogicalType::list(pair.clone());
        let structs_of = |v: i32| {
            let one = |at: i32| if at % 4 == 3 { null(&pair) } else { struct_of(v + at) };
            Value::list(pair.clone(), (0..v % 5).map(one).collect()).unwrap()
        };
        let array = LogicalType::array(pair.clone(), 2);
        let array_of = |v: i32| Value::new(array.clone(), ValueData::List(vec![struct_of(v), null(&pair)])).unwrap();
        let cases: [(&LogicalType, &dyn Fn(i32) -> Value); 4] = [
            (&numbers, &list),
            (&pair, &struct_of),
            (&structs, &structs_of),
            (&array, &array_of),
        ];
        for (ty, value) in cases {
            let count = if cfg!(miri) { 40 } else { 40_000 };
            let values: Vec<Value> = (0..count)
                .map(|v| if v % 7 == 6 { null(ty) } else { value(v) })
                .collect();
            let mut vector = Vector::new(ty.clone(), values.len());
            for (at, value) in values.iter().enumerate() {
                vector.set_value(at, value).unwrap();
            }
            // two states take turns; the rows come through a selection, as after a filter
            let order: Vec<u32> = (0..count as u32).rev().collect();
            vector.slice(&SelectionVector::from_vec(order), values.len());
            let rows: Vec<(usize, usize)> = (0..values.len()).map(|row| (row, row % 2)).collect();
            let mut states = [KeptColumn::new(ty).unwrap(), KeptColumn::new(ty).unwrap()];
            assert!(KeptColumn::keeps(ty) && !KeptRows::lies_ready(&vector));
            keep_nested(&KeptRows::new(&vector, values.len()), &rows, &mut states, |state| {
                Ok(state)
            })
            .unwrap();
            let mut read = KeptColumn::new(ty).unwrap();
            let mut pieces = 0;
            for state in &states {
                let mut from = 0;
                while from < state.len() {
                    let mut bytes = Vec::new();
                    from += state.put(&mut bytes, from);
                    let mut left = bytes.as_slice();
                    read.append(KeptColumn::take(ty, &mut left).unwrap()).unwrap();
                    assert!(left.is_empty());
                    pieces += 1;
                }
            }
            assert!(cfg!(miri) || pieces > 2, "{ty}: {pieces}");
            let expected: Vec<&Value> = [1, 0]
                .iter()
                .flat_map(|of| values.iter().rev().skip(1 - of).step_by(2))
                .collect();
            let mut whole = Vector::new(ty.clone(), values.len() + 3);
            read.write(&mut whole, 3);
            for (at, expected) in expected.into_iter().enumerate() {
                assert_eq!(&whole.get_value(at + 3), expected, "{ty}, row {at}");
            }
        }
    }
}
