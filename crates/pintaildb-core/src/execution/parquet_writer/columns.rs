//! The columns of a row group as the file holds them: each leaf's values converted once, into an array of their type,
//! and the rows of nested columns taken apart as the vectors of their children are. The passes over a row group read
//! these arrays, a vector's worth of rows at a time.

use std::ops::Range;

use pintaildb_common::hash::{HashValue, hash_bytes};
use pintaildb_common::types::{Interval, ListEntry, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{UnifiedFormat, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};

use super::encoding::{xxhash64, xxhash64_u32, xxhash64_u64};
use super::{
    Convert, Leaf, LeafKind, Node, Target, WIDE_BYTES, WIDE_DIGITS, int96_bytes, interval_bytes, io_error,
    timestamp_sec, timetz_utc,
};

/// A value of a leaf, as the file holds it.
pub(super) trait Item: Copy {
    /// The hash dictionaries find it by.
    fn hash(self) -> u64;
    /// Whether dictionaries take it for `other`: NaNs are one value, zeros of either sign are not (`float_na_equal`).
    fn same(self, other: Self) -> bool;
    /// `LessThan`.
    fn less(self, other: Self) -> bool;
    /// `GreaterThan`, where NaN is above every number.
    fn greater(self, other: Self) -> bool {
        other.less(self)
    }
    fn is_nan(self) -> bool {
        false
    }
    /// The bytes it takes in the PLAIN encoding.
    fn plain_size(self) -> usize;
    /// The PLAIN encoding (`WriteToStream`).
    fn plain(self, out: &mut Vec<u8>);
    /// The hash bloom filters hold: of the PLAIN encoding, without the length of byte arrays.
    fn bloom_hash(self) -> u64;
    /// The bits of a number, an integer's extended by its sign.
    fn bits(self) -> i64 {
        0
    }
    /// The bytes of a string, or of a value of fixed size.
    fn bytes<'a>(self) -> &'a [u8]
    where
        Self: 'a,
    {
        &[]
    }
    fn target(self) -> Target;
}

macro_rules! integer_item {
    ($($t:ty, $target:ident, $hash:ident, $unsigned:ty;)*) => {$(
        impl Item for $t {
            #[inline]
            fn hash(self) -> u64 {
                self.hash_value()
            }
            #[inline]
            fn same(self, other: Self) -> bool {
                self == other
            }
            #[inline]
            fn less(self, other: Self) -> bool {
                self < other
            }
            #[inline]
            fn plain_size(self) -> usize {
                std::mem::size_of::<Self>()
            }
            #[inline]
            fn plain(self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            #[inline]
            fn bloom_hash(self) -> u64 {
                $hash(self as $unsigned)
            }
            #[inline]
            fn bits(self) -> i64 {
                self as i64
            }
            fn target(self) -> Target {
                Target::$target(self)
            }
        }
    )*};
}
integer_item! {
    i32, I32, xxhash64_u32, u32;
    u32, U32, xxhash64_u32, u32;
    i64, I64, xxhash64_u64, u64;
    u64, U64, xxhash64_u64, u64;
}

macro_rules! float_item {
    ($($t:ty, $target:ident, $hash:ident;)*) => {$(
        impl Item for $t {
            #[inline]
            fn hash(self) -> u64 {
                if self.is_nan() { <$t>::NAN.to_bits().hash_value() } else { self.to_bits().hash_value() }
            }
            #[inline]
            fn same(self, other: Self) -> bool {
                // (as a NaN has a sign, two of them can differ)
                self.to_bits() == other.to_bits()
            }
            #[inline]
            fn less(self, other: Self) -> bool {
                self < other
            }
            #[inline]
            fn greater(self, other: Self) -> bool {
                !other.is_nan() && (self.is_nan() || self > other)
            }
            #[inline]
            fn is_nan(self) -> bool {
                <$t>::is_nan(self)
            }
            #[inline]
            fn plain_size(self) -> usize {
                std::mem::size_of::<Self>()
            }
            #[inline]
            fn plain(self, out: &mut Vec<u8>) {
                out.extend_from_slice(&self.to_le_bytes());
            }
            #[inline]
            fn bloom_hash(self) -> u64 {
                $hash(self.to_bits())
            }
            #[inline]
            fn bits(self) -> i64 {
                self.to_bits() as i64
            }
            fn target(self) -> Target {
                Target::$target(self)
            }
        }
    )*};
}
float_item! {
    f32, F32, xxhash64_u32;
    f64, F64, xxhash64_u64;
}

/// A string or a BLOB.
#[derive(Debug, Clone, Copy)]
pub(super) struct Text<'t>(&'t [u8]);
/// A value of a fixed number of bytes.
#[derive(Debug, Clone, Copy)]
pub(super) struct Fixed<'t>(&'t [u8]);

impl Item for Text<'_> {
    #[inline]
    fn hash(self) -> u64 {
        hash_bytes(self.0)
    }
    #[inline]
    fn same(self, other: Self) -> bool {
        self.0 == other.0
    }
    fn less(self, other: Self) -> bool {
        self.0 < other.0
    }
    #[inline]
    fn plain_size(self) -> usize {
        4 + self.0.len()
    }
    #[inline]
    fn plain(self, out: &mut Vec<u8>) {
        out.extend_from_slice(&(self.0.len() as u32).to_le_bytes());
        out.extend_from_slice(self.0);
    }
    fn bloom_hash(self) -> u64 {
        xxhash64(self.0)
    }
    fn bytes<'a>(self) -> &'a [u8]
    where
        Self: 'a,
    {
        self.0
    }
    fn target(self) -> Target {
        Target::Bytes(self.0.to_vec())
    }
}

impl Item for Fixed<'_> {
    fn hash(self) -> u64 {
        hash_bytes(self.0)
    }
    fn same(self, other: Self) -> bool {
        self.0 == other.0
    }
    fn less(self, other: Self) -> bool {
        self.0 < other.0
    }
    fn plain_size(self) -> usize {
        self.0.len()
    }
    fn plain(self, out: &mut Vec<u8>) {
        out.extend_from_slice(self.0);
    }
    fn bloom_hash(self) -> u64 {
        xxhash64(self.0)
    }
    fn bytes<'a>(self) -> &'a [u8]
    where
        Self: 'a,
    {
        self.0
    }
    fn target(self) -> Target {
        Target::Fixed(self.0.to_vec())
    }
}

/// The values of a leaf by row, what a NULL row holds being any value.
pub(super) trait Column {
    type Item<'a>: Item
    where
        Self: 'a;
    fn get(&self, row: usize) -> Self::Item<'_>;
    fn push(&mut self, item: Self::Item<'_>);
    /// Whether the value of `row` is `item`, as dictionaries tell values apart.
    fn is(&self, row: usize, item: Self::Item<'_>) -> bool;
    /// The PLAIN encoding of `rows`, none of them NULL.
    fn plain_rows(&self, rows: Range<usize>, out: &mut Vec<u8>) {
        for row in rows {
            self.get(row).plain(out);
        }
    }
}

macro_rules! number_column {
    ($($t:ty),*) => {$(
        impl Column for Vec<$t> {
            type Item<'a> = $t;
            #[inline]
            fn get(&self, row: usize) -> $t {
                self[row]
            }
            fn push(&mut self, item: $t) {
                Vec::push(self, item);
            }
            #[inline]
            fn is(&self, row: usize, item: $t) -> bool {
                self[row].same(item)
            }
            fn plain_rows(&self, rows: Range<usize>, out: &mut Vec<u8>) {
                const WIDTH: usize = std::mem::size_of::<$t>();
                let values = &self[rows];
                let start = out.len();
                out.resize(start + values.len() * WIDTH, 0);
                for (bytes, value) in out[start..].chunks_exact_mut(WIDTH).zip(values) {
                    bytes.copy_from_slice(&value.to_le_bytes());
                }
            }
        }
    )*};
}
number_column!(i32, u32, i64, u64, f32, f64);

/// Strings one after another, and where each ends.
#[derive(Debug, Default)]
pub(super) struct Texts {
    data: Vec<u8>,
    ends: Vec<usize>,
}

impl Texts {
    fn add(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
        self.ends.push(self.data.len());
    }
}

impl Column for Texts {
    type Item<'a> = Text<'a>;
    #[inline]
    fn get(&self, row: usize) -> Text<'_> {
        let start = if row == 0 { 0 } else { self.ends[row - 1] };
        Text(&self.data[start..self.ends[row]])
    }
    fn push(&mut self, item: Text<'_>) {
        self.add(item.0);
    }
    #[inline]
    fn is(&self, row: usize, item: Text<'_>) -> bool {
        self.get(row).same(item)
    }
    fn plain_rows(&self, rows: Range<usize>, out: &mut Vec<u8>) {
        let Some(last) = rows.clone().last() else {
            return;
        };
        let first = if rows.start == 0 { 0 } else { self.ends[rows.start - 1] };
        out.reserve(self.ends[last] - first + 4 * rows.len());
        for row in rows {
            self.get(row).plain(out);
        }
    }
}

/// Values of `width` bytes one after another.
#[derive(Debug, Default)]
pub(super) struct FixedBytes {
    width: usize,
    data: Vec<u8>,
}

impl FixedBytes {
    fn add(&mut self, bytes: &[u8]) {
        self.data.extend_from_slice(bytes);
    }
}

impl Column for FixedBytes {
    type Item<'a> = Fixed<'a>;
    fn get(&self, row: usize) -> Fixed<'_> {
        Fixed(&self.data[row * self.width..(row + 1) * self.width])
    }
    fn push(&mut self, item: Fixed<'_>) {
        self.add(item.0);
    }
    fn is(&self, row: usize, item: Fixed<'_>) -> bool {
        self.get(row).same(item)
    }
    fn plain_rows(&self, rows: Range<usize>, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.data[rows.start * self.width..rows.end * self.width]);
    }
}

/// The values of a leaf, as the file holds them (the `TGT` of the C++ templates).
#[derive(Debug)]
pub(super) enum Targets {
    I32(Vec<i32>),
    U32(Vec<u32>),
    I64(Vec<i64>),
    U64(Vec<u64>),
    F32(Vec<f32>),
    F64(Vec<f64>),
    Bytes(Texts),
    Fixed(FixedBytes),
    Bool(Vec<bool>),
    /// DECIMALs of 128 bits
    Decimal(Vec<i128>),
    /// the positions of the values of an ENUM
    Enum(Vec<u32>),
}

/// Runs `$body` with the column of a [`Targets`] of a standard leaf as `$column`; `$other` for the other leaves.
macro_rules! with_column {
    ($targets:expr, $column:ident => $body:expr, $other:expr) => {
        match $targets {
            Targets::I32($column) => $body,
            Targets::U32($column) => $body,
            Targets::I64($column) => $body,
            Targets::U64($column) => $body,
            Targets::F32($column) => $body,
            Targets::F64($column) => $body,
            Targets::Bytes($column) => $body,
            Targets::Fixed($column) => $body,
            Targets::Bool(_) | Targets::Decimal(_) | Targets::Enum(_) => $other,
        }
    };
}
pub(super) use with_column;

impl Targets {
    /// No values yet, of the kind `leaf` has.
    pub fn new(leaf: &Leaf) -> Self {
        let fixed = |width| {
            Targets::Fixed(FixedBytes {
                width,
                data: Vec::new(),
            })
        };
        match &leaf.kind {
            LeafKind::Boolean => Targets::Bool(Vec::new()),
            LeafKind::Enum(_) => Targets::Enum(Vec::new()),
            LeafKind::FixedDecimal => Targets::Decimal(Vec::new()),
            LeafKind::Standard { convert, .. } => match convert {
                Convert::I32 => Targets::I32(Vec::new()),
                Convert::U32 => Targets::U32(Vec::new()),
                Convert::I64 | Convert::TimestampSec | Convert::TimeTz => Targets::I64(Vec::new()),
                Convert::U64 => Targets::U64(Vec::new()),
                Convert::F32 => Targets::F32(Vec::new()),
                Convert::F64 => Targets::F64(Vec::new()),
                Convert::Bytes | Convert::Text => Targets::Bytes(Texts::default()),
                Convert::Int96 { .. } | Convert::Interval => fixed(12),
                Convert::Uuid | Convert::Wide => fixed(16),
            },
        }
    }

    /// A value for a NULL row.
    fn push_null(&mut self) {
        match self {
            Targets::I32(v) => v.push(0),
            Targets::U32(v) | Targets::Enum(v) => v.push(0),
            Targets::I64(v) => v.push(0),
            Targets::U64(v) => v.push(0),
            Targets::F32(v) => v.push(0.0),
            Targets::F64(v) => v.push(0.0),
            Targets::Bytes(v) => v.add(&[]),
            Targets::Fixed(v) => v.data.resize(v.data.len() + v.width, 0),
            Targets::Bool(v) => v.push(false),
            Targets::Decimal(v) => v.push(0),
        }
    }

    fn push_target(&mut self, target: Target) -> Result<()> {
        match (self, target) {
            (Targets::I32(v), Target::I32(t)) => v.push(t),
            (Targets::U32(v), Target::U32(t)) => v.push(t),
            (Targets::I64(v), Target::I64(t)) => v.push(t),
            (Targets::U64(v), Target::U64(t)) => v.push(t),
            (Targets::F32(v), Target::F32(t)) => v.push(t),
            (Targets::F64(v), Target::F64(t)) => v.push(t),
            (Targets::Bytes(v), Target::Bytes(t)) => v.add(&t),
            (Targets::Fixed(v), Target::Fixed(t)) => v.add(&t),
            _ => return Err(io_error("a Parquet value of another type than its column")),
        }
        Ok(())
    }
}

/// Which rows of a vector to take: a run of them, or each of a list, where [`NULL_ROW`] is a NULL.
#[derive(Debug, Clone, Copy)]
enum Rows<'a> {
    Run(usize, usize),
    Each(&'a [u32]),
}

/// A row that is NULL whatever the vector holds: a child of a NULL.
const NULL_ROW: u32 = u32::MAX;

impl Rows<'_> {
    fn len(&self) -> usize {
        match self {
            Rows::Run(_, count) => *count,
            Rows::Each(rows) => rows.len(),
        }
    }

    /// Past the last row taken.
    fn end(&self) -> usize {
        match self {
            Rows::Run(start, count) => start + count,
            Rows::Each(rows) => rows
                .iter()
                .filter(|row| **row != NULL_ROW)
                .max()
                .map_or(0, |row| *row as usize + 1),
        }
    }

    #[inline]
    fn get(&self, i: usize) -> Option<usize> {
        match self {
            Rows::Run(start, _) => Some(start + i),
            Rows::Each(rows) => (rows[i] != NULL_ROW).then_some(rows[i] as usize),
        }
    }
}

/// Which rows are not NULL.
#[derive(Debug, Default)]
pub(super) struct Validity {
    valid: Vec<bool>,
    nulls: usize,
}

impl Validity {
    fn push(&mut self, valid: bool) {
        self.valid.push(valid);
        self.nulls += usize::from(!valid);
    }

    fn push_valid(&mut self, count: usize) {
        self.valid.resize(self.valid.len() + count, true);
    }

    #[inline]
    pub fn is_valid(&self, row: usize) -> bool {
        self.valid[row]
    }

    pub fn all_valid(&self, rows: Range<usize>) -> bool {
        self.nulls == 0 || self.valid[rows].iter().all(|valid| *valid)
    }
}

/// The rows of a leaf.
#[derive(Debug)]
pub(super) struct LeafInput {
    pub validity: Validity,
    pub values: Targets,
}

/// The rows of a column, and for nested types those of their children.
#[derive(Debug)]
pub(super) enum Input {
    Leaf(LeafInput),
    Struct {
        validity: Validity,
        children: Vec<Input>,
    },
    /// LIST, MAP and ARRAY
    List {
        validity: Validity,
        /// where the child rows of each row start, and where those of the last end
        offsets: Vec<usize>,
        child: Box<Input>,
    },
}

impl Input {
    /// No rows yet, of the column of `node`.
    pub fn new(node: &Node) -> Self {
        match node {
            Node::Leaf(leaf) => Input::Leaf(LeafInput {
                validity: Validity::default(),
                values: Targets::new(leaf),
            }),
            Node::Struct { children, .. } => Input::Struct {
                validity: Validity::default(),
                children: children.iter().map(Input::new).collect(),
            },
            Node::List { child, .. } | Node::Array { child, .. } => Input::List {
                validity: Validity::default(),
                offsets: vec![0],
                child: Box::new(Input::new(child)),
            },
        }
    }

    /// By leaf of `node`, whether it has a HUGEINT or UHUGEINT of more digits than [`WIDE_DIGITS`].
    pub fn beyond_decimal(&self, node: &Node, out: &mut Vec<bool>) {
        const END: u128 = 10u128.pow(WIDE_DIGITS as u32);
        match (self, node) {
            (Input::Leaf(input), Node::Leaf(leaf)) => out.push(match (&input.values, &leaf.kind) {
                (
                    Targets::Fixed(values),
                    LeafKind::Standard {
                        convert: Convert::Wide, ..
                    },
                ) => {
                    let signed = leaf.schema.ty.id() == LogicalTypeId::HugeInt;
                    // those of NULLs are zeros
                    let (values, _) = values.data.as_chunks::<WIDE_BYTES>();
                    values.iter().any(|bytes| match signed {
                        true => i128::from_be_bytes(*bytes).unsigned_abs() >= END,
                        false => u128::from_be_bytes(*bytes) >= END,
                    })
                }
                _ => false,
            }),
            (Input::Struct { children, .. }, Node::Struct { children: nodes, .. }) => {
                for (child, node) in children.iter().zip(nodes) {
                    child.beyond_decimal(node, out);
                }
            }
            (Input::List { child, .. }, Node::List { child: node, .. } | Node::Array { child: node, .. }) => {
                child.beyond_decimal(node, out);
            }
            _ => unreachable!("the input of a column is made by its node"),
        }
    }

    /// Adds rows `start..start + count` of `vector`.
    pub fn append(&mut self, node: &Node, vector: &Vector, start: usize, count: usize) -> Result<()> {
        self.append_rows(node, vector, Rows::Run(start, count))
    }

    fn append_rows(&mut self, node: &Node, vector: &Vector, rows: Rows<'_>) -> Result<()> {
        if rows.len() == 0 {
            return Ok(());
        }
        if let (Input::Leaf(input), Node::Leaf(leaf)) = (&mut *self, node) {
            return input.append(leaf, vector, rows);
        }
        // the rows of a nested vector live in its children: through to the vector that has them
        if let Some((sel, child)) = vector.dictionary() {
            let inner: Vec<u32> = (0..rows.len())
                .map(|i| rows.get(i).map_or(NULL_ROW, |row| sel.get(row) as u32))
                .collect();
            return self.append_rows(node, child, Rows::Each(&inner));
        }
        let constant = vector.vector_type() == VectorType::Constant;
        let row_at = |i: usize| {
            let row = rows.get(i).map(|row| if constant { 0 } else { row });
            row.filter(|row| vector.validity().is_valid(*row))
        };
        match (self, node) {
            (
                Input::Struct { validity, children },
                Node::Struct {
                    children: child_nodes, ..
                },
            ) => {
                let inner: Vec<u32> = (0..rows.len())
                    .map(|i| {
                        let row = row_at(i);
                        validity.push(row.is_some());
                        row.map_or(NULL_ROW, |row| row as u32)
                    })
                    .collect();
                for ((child, node), vector) in children.iter_mut().zip(child_nodes).zip(vector.struct_children()) {
                    child.append_rows(node, vector, Rows::Each(&inner))?;
                }
                Ok(())
            }
            (
                Input::List {
                    validity,
                    offsets,
                    child,
                },
                Node::List { child: child_node, .. },
            ) => {
                let entries = vector.data::<ListEntry>();
                let mut inner: Vec<u32> = Vec::new();
                let mut end = *offsets.last().expect("a first offset");
                for i in 0..rows.len() {
                    let row = row_at(i);
                    validity.push(row.is_some());
                    if let Some(row) = row {
                        let entry = entries[row];
                        inner.extend((entry.offset..entry.offset + entry.length).map(|child| child as u32));
                        end += entry.length as usize;
                    }
                    offsets.push(end);
                }
                child.append_rows(child_node, vector.list_child(), Rows::Each(&inner))
            }
            (
                Input::List {
                    validity,
                    offsets,
                    child,
                },
                Node::Array {
                    child: child_node,
                    size,
                    ..
                },
            ) => {
                let mut inner: Vec<u32> = Vec::with_capacity(rows.len() * size);
                let mut end = *offsets.last().expect("a first offset");
                for i in 0..rows.len() {
                    let row = row_at(i);
                    validity.push(row.is_some());
                    // a NULL has the children of its type, each NULL
                    inner.extend((0..*size).map(|at| row.map_or(NULL_ROW, |row| (row * size + at) as u32)));
                    end += size;
                    offsets.push(end);
                }
                child.append_rows(child_node, vector.array_child(), Rows::Each(&inner))
            }
            _ => Err(io_error("a Parquet column writer without its vectors")),
        }
    }

    /// Adds `values`, the rows of a VARIANT column in the form Parquet stores it in.
    pub fn append_values(&mut self, node: &Node, values: &[Value]) -> Result<()> {
        values.iter().try_for_each(|value| self.append_value(node, value))
    }

    fn append_value(&mut self, node: &Node, value: &Value) -> Result<()> {
        let null = Value::sql_null();
        match (self, node) {
            (Input::Leaf(input), Node::Leaf(leaf)) => input.append_value(leaf, value),
            (
                Input::Struct { validity, children },
                Node::Struct {
                    children: child_nodes, ..
                },
            ) => {
                validity.push(!value.is_null());
                for (at, (child, node)) in children.iter_mut().zip(child_nodes).enumerate() {
                    let part = match value.data() {
                        ValueData::Struct(parts) => parts.get(at).unwrap_or(&null),
                        _ => &null,
                    };
                    child.append_value(node, part)?;
                }
                Ok(())
            }
            (
                Input::List {
                    validity,
                    offsets,
                    child,
                },
                Node::List { child: child_node, .. } | Node::Array { child: child_node, .. },
            ) => {
                validity.push(!value.is_null());
                let mut end = *offsets.last().expect("a first offset");
                if let ValueData::List(items) = value.data() {
                    child.append_values(child_node, items)?;
                    end += items.len();
                } else if let Node::Array { size, .. } = node {
                    for _ in 0..*size {
                        child.append_value(child_node, &null)?;
                    }
                    end += size;
                }
                offsets.push(end);
                Ok(())
            }
            _ => Err(io_error("a Parquet column writer without its values")),
        }
    }
}

/// Adds `rows` of the vector of `unified`, each made by `convert`, to `out`.
fn extend<T: NativeType + Copy, U: Copy + Default>(
    out: &mut Vec<U>,
    validity: &mut Validity,
    unified: &UnifiedFormat,
    rows: Rows<'_>,
    convert: impl Fn(T) -> U,
) {
    let data = unified.data::<T>();
    if let Rows::Run(start, count) = rows
        && unified.validity.all_valid()
    {
        if unified.sel.is_identity() {
            out.extend(data[start..start + count].iter().map(|value| convert(*value)));
        } else if let Some(indices) = unified.sel.indices() {
            let indices = &indices[start..start + count];
            out.extend(indices.iter().map(|index| convert(data[*index as usize])));
        } else {
            out.resize(out.len() + count, convert(data[0]));
        }
        validity.push_valid(count);
        return;
    }
    out.reserve(rows.len());
    for i in 0..rows.len() {
        let index = rows.get(i).map(|row| unified.sel.get(row));
        let index = index.filter(|index| unified.validity.is_valid(*index));
        validity.push(index.is_some());
        out.push(index.map_or(U::default(), |index| convert(data[index])));
    }
}

/// [`extend`] where each value goes to `add`, which may refuse it, and a NULL to `add_null`.
fn extend_each<T: NativeType + Copy, C>(
    out: &mut C,
    validity: &mut Validity,
    unified: &UnifiedFormat,
    rows: Rows<'_>,
    add: impl Fn(&mut C, T) -> Result<()>,
    add_null: impl Fn(&mut C),
) -> Result<()> {
    let data = unified.data::<T>();
    for i in 0..rows.len() {
        let index = rows.get(i).map(|row| unified.sel.get(row));
        let index = index.filter(|index| unified.validity.is_valid(*index));
        validity.push(index.is_some());
        match index {
            Some(index) => add(out, data[index])?,
            None => add_null(out),
        }
    }
    Ok(())
}

impl LeafInput {
    fn append(&mut self, leaf: &Leaf, vector: &Vector, rows: Rows<'_>) -> Result<()> {
        use PhysicalType as P;
        let Self { validity, values } = self;
        if let LeafKind::Standard {
            convert: Convert::Text, ..
        } = leaf.kind
        {
            // a type Parquet doesn't have, as the text of its values
            return (0..rows.len()).try_for_each(|i| match rows.get(i) {
                Some(row) => self.append_value(leaf, &vector.get_value(row)),
                None => self.append_value(leaf, &Value::sql_null()),
            });
        }
        let unified = &vector.to_unified(rows.end());
        let physical = vector.physical_type();
        let convert = match leaf.kind {
            LeafKind::Standard { convert, .. } => Some(convert),
            _ => None,
        };
        let null_fixed = |out: &mut FixedBytes| out.data.resize(out.data.len() + out.width, 0);
        match (values, physical) {
            (Targets::Bool(out), P::Bool) => extend::<bool, _>(out, validity, unified, rows, |v| v),
            (Targets::Decimal(out), P::Int128) => extend::<i128, _>(out, validity, unified, rows, |v| v),
            (Targets::Enum(out), P::UInt8) => extend::<u8, _>(out, validity, unified, rows, u32::from),
            (Targets::Enum(out), P::UInt16) => extend::<u16, _>(out, validity, unified, rows, u32::from),
            (Targets::Enum(out), P::UInt32) => extend::<u32, _>(out, validity, unified, rows, |v| v),
            (Targets::I32(out), P::Int8) => extend::<i8, _>(out, validity, unified, rows, i32::from),
            (Targets::I32(out), P::Int16) => extend::<i16, _>(out, validity, unified, rows, i32::from),
            (Targets::I32(out), P::Int32) => extend::<i32, _>(out, validity, unified, rows, |v| v),
            (Targets::I32(out), P::UInt8) => extend::<u8, _>(out, validity, unified, rows, i32::from),
            (Targets::I32(out), P::UInt16) => extend::<u16, _>(out, validity, unified, rows, i32::from),
            (Targets::U32(out), P::UInt32) => extend::<u32, _>(out, validity, unified, rows, |v| v),
            (Targets::U64(out), P::UInt64) => extend::<u64, _>(out, validity, unified, rows, |v| v),
            (Targets::F32(out), P::Float) => extend::<f32, _>(out, validity, unified, rows, |v| v),
            (Targets::F64(out), P::Double) => extend::<f64, _>(out, validity, unified, rows, |v| v),
            (Targets::I64(out), P::Int64) if convert == Some(Convert::TimestampSec) => {
                return extend_each::<i64, _>(
                    out,
                    validity,
                    unified,
                    rows,
                    |out, seconds| {
                        out.push(timestamp_sec(seconds)?);
                        Ok(())
                    },
                    |out| out.push(0),
                );
            }
            (Targets::I64(out), P::Int64) if convert == Some(Convert::TimeTz) => {
                extend::<i64, _>(out, validity, unified, rows, |bits| timetz_utc(bits as u64));
            }
            (Targets::I64(out), P::UInt64) if convert == Some(Convert::TimeTz) => {
                extend::<u64, _>(out, validity, unified, rows, timetz_utc);
            }
            // DECIMALs of any width up to 18, and the rest of 64 bits
            (Targets::I64(out), P::Int64) => extend::<i64, _>(out, validity, unified, rows, |v| v),
            (Targets::Bytes(out), P::Varchar) => {
                out.ends.reserve(rows.len());
                for i in 0..rows.len() {
                    let row = rows.get(i).filter(|row| unified.is_valid(*row));
                    validity.push(row.is_some());
                    out.add(row.map_or(&[][..], |row| unified.str_at(row)));
                }
            }
            (Targets::Fixed(out), P::Int128) if matches!(convert, Some(Convert::Wide)) => {
                return extend_each::<i128, _>(
                    out,
                    validity,
                    unified,
                    rows,
                    |out, value| {
                        out.add(&value.to_be_bytes());
                        Ok(())
                    },
                    null_fixed,
                );
            }
            (Targets::Fixed(out), P::UInt128) => {
                return extend_each::<u128, _>(
                    out,
                    validity,
                    unified,
                    rows,
                    |out, value| {
                        out.add(&value.to_be_bytes());
                        Ok(())
                    },
                    null_fixed,
                );
            }
            (Targets::Fixed(out), P::Int128) => {
                return extend_each::<i128, _>(
                    out,
                    validity,
                    unified,
                    rows,
                    |out, stored| {
                        out.add(&((stored as u128) ^ (1 << 127)).to_be_bytes());
                        Ok(())
                    },
                    null_fixed,
                );
            }
            (Targets::Fixed(out), P::Interval) => {
                return extend_each::<Interval, _>(
                    out,
                    validity,
                    unified,
                    rows,
                    |out, interval| {
                        out.add(&interval_bytes(&interval)?);
                        Ok(())
                    },
                    null_fixed,
                );
            }
            (Targets::Fixed(out), P::Int64) if let Some(Convert::Int96 { divide, multiply }) = convert => {
                return extend_each::<i64, _>(
                    out,
                    validity,
                    unified,
                    rows,
                    |out, raw| {
                        out.add(&int96_bytes(raw, divide, multiply));
                        Ok(())
                    },
                    null_fixed,
                );
            }
            // "NULL", whose vectors hold nothing but NULLs
            _ if (0..rows.len()).all(|i| rows.get(i).is_none_or(|row| !vector.is_valid(row))) => {
                (0..rows.len()).for_each(|_| self.append_null());
            }
            (_, other) => {
                return Err(Error::new(
                    ErrorKind::Internal,
                    format!("a Parquet column of {} from vectors of {other}", leaf.schema.ty),
                ));
            }
        }
        Ok(())
    }

    fn append_null(&mut self) {
        self.validity.push(false);
        self.values.push_null();
    }

    fn append_value(&mut self, leaf: &Leaf, value: &Value) -> Result<()> {
        if value.is_null() {
            self.append_null();
            return Ok(());
        }
        self.validity.push(true);
        match (&mut self.values, &leaf.kind) {
            (values, LeafKind::Standard { convert, .. }) => values.push_target(convert.apply(value)?),
            (Targets::Bool(out), _) => {
                out.push(matches!(value.data(), ValueData::Bool(true)));
                Ok(())
            }
            (Targets::Enum(out), _) => {
                out.push(value.as_i128().unwrap_or(0) as u32);
                Ok(())
            }
            (Targets::Decimal(out), _) => {
                out.push(value.as_i128().unwrap_or(0));
                Ok(())
            }
            _ => Err(io_error("a Parquet column writer without its values")),
        }
    }
}

/// The dictionary of a column chunk (`PrimitiveDictionary`): its values in the order they came.
#[derive(Debug)]
pub(super) struct Dictionary {
    pub values: Targets,
    /// for each slot the upper half of a value's hash and its position plus one, or 0
    slots: Vec<u64>,
    pub len: usize,
    maximum_size: usize,
    pub target_size: usize,
    maximum_target_size: usize,
    /// a value did not fit: the column chunk gets no dictionary
    pub full: bool,
    /// the position of each value inserted, in the order they came
    pub positions: Vec<u32>,
}

impl Dictionary {
    const FIRST_SLOTS: usize = 1024;

    pub fn new(leaf: &Leaf, maximum_size: usize, maximum_target_size: usize) -> Self {
        Self {
            values: Targets::new(leaf),
            slots: vec![0; Self::FIRST_SLOTS],
            len: 0,
            maximum_size,
            target_size: 0,
            maximum_target_size,
            full: false,
            positions: Vec::new(),
        }
    }

    /// Lets go of the values, once something else has them.
    pub fn clear(&mut self, leaf: &Leaf) {
        self.values = Targets::new(leaf);
        self.slots = Vec::new();
        self.positions = Vec::new();
        self.len = 0;
    }

    fn grow(&mut self) {
        let slots = vec![0; self.slots.len() * 2];
        let old = std::mem::replace(&mut self.slots, slots);
        let mask = self.slots.len() - 1;
        for slot in old.into_iter().filter(|slot| *slot != 0) {
            let mut at = (slot >> 32) as usize & mask;
            while self.slots[at] != 0 {
                at = (at + 1) & mask;
            }
            self.slots[at] = slot;
        }
    }
}

/// `PrimitiveDictionary::Insert` of `item`, where `values` is the column of `dictionary`, taken out of it: whether the
/// dictionary has it now.
#[inline]
pub(super) fn insert<C: Column>(dictionary: &mut Dictionary, values: &mut C, item: C::Item<'_>) -> bool {
    let hash = item.hash();
    let mask = dictionary.slots.len() - 1;
    let mut at = (hash >> 32) as usize & mask;
    loop {
        let slot = dictionary.slots[at];
        if slot == 0 {
            break;
        }
        if slot >> 32 == hash >> 32 {
            let position = (slot as u32) - 1;
            if values.is(position as usize, item) {
                dictionary.positions.push(position);
                return true;
            }
        }
        at = (at + 1) & mask;
    }
    let size = item.plain_size();
    if dictionary.len + 1 > dictionary.maximum_size
        || dictionary.target_size.saturating_add(size) > dictionary.maximum_target_size
    {
        dictionary.full = true;
        return false;
    }
    dictionary.target_size += size;
    dictionary.positions.push(dictionary.len as u32);
    dictionary.len += 1;
    dictionary.slots[at] = (hash >> 32 << 32) | dictionary.len as u64;
    values.push(item);
    if dictionary.len * 2 > dictionary.slots.len() {
        dictionary.grow();
    }
    true
}
