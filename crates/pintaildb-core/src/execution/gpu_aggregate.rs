//! `PhysicalGpuAggregate` (`docs/GPU_DESIGN.md`, step G2): an aggregate whose sums a GPU that shares the CPU's memory
//! adds up, fed by the CPU's pipeline as it is.
//!
//! The pipeline below runs as for any aggregate: the scan decodes and filters, projections compute. Each thread copies
//! the columns the aggregates read into a region of memory it shares with the GPU ([`pintaildb_gpu::device::Region`],
//! kept for the whole query so the GPU maps its pages once), a batch of rows at a time, and when a batch is full the
//! GPU adds its rows into their groups' sums (`pintaildb_gpu::query`). The thread keeps the 128-bit totals; threads'
//! totals are added up when they finish.
//!
//! It is planned only in place of an aggregate it can run whole ([`plan`]): one grouping set, its groups none or a
//! perfect hash's (small integer ranges), and aggregates `count_star`, `count` and `sum_no_overflow`, whose arguments
//! are integer and decimal arithmetic (`+`, `-`, `*`, widening casts) of the input's columns. A sum must be one the
//! optimizer proved to fit 64 bits (`proven_no_overflow`: the rows times the largest magnitude), which holds for any
//! part of the rows too, and so keeps the GPU's 64-bit partial sums exact. Arithmetic
//! wraps on the GPU where the CPU would fail on an overflow; within such a sum the statistics that proved it rule that
//! out. NULLs are counted out with validity columns, written only for batches that have NULLs.
//!
//! The GPU is used only where `gpu` is 'force' (a test and measuring mode, as `docs/GPU_DESIGN.md` §8 has it) and
//! a GPU could be opened.

use parking_lot::Mutex;
use pintaildb_common::types::{LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_gpu::device::{Gpu, Region};
use pintaildb_gpu::query::{self as gpu, Aggregate as GpuAggregate, Column, Op, Program, Query, Source, Type};
use pintaildb_gpu::scan::{double_key, double_of_key};

use super::expression_executor::execute;
use super::physical::{LocalSinkState, PhysicalOperator, SourceState};
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind};
use crate::planner::logical::PerfectHashGroup;

/// Rows of a batch: what a thread's region holds before the GPU adds them up.
const BATCH: usize = 1 << 18;

/// Whether aggregates go to the GPU wherever they can (`gpu = 'force'`). Fed by the CPU's scan, as here, the GPU has been
/// slower than the CPU alone (`docs/GPU_DESIGN.md` §12.3), so `auto` never does so.
pub fn forced() -> bool {
    super::temporary::current().gpu() == super::temporary::GpuMode::Force
}

/// The GPU the aggregates would go to, or why there is none.
pub fn gpu_name() -> std::result::Result<&'static str, &'static str> {
    Gpu::get()
        .map(Gpu::name)
        .ok_or_else(|| Gpu::open_error().unwrap_or("no GPU"))
}

/// A group column: its values from `min`, in `width` bits of the slot from bit `shift`, 0 for NULL.
#[derive(Debug, Clone)]
struct Key {
    min: i128,
    width: u32,
    shift: u32,
}

/// An aggregate as the GPU adds it up. Inputs are places in [`Compiled::inputs`].
#[derive(Debug, Clone)]
enum Agg {
    CountStar,
    /// the rows where its inputs are all valid
    Count {
        inputs: Vec<usize>,
    },
    /// `program` of the rows where its inputs are all valid, and how many those are (none: NULL)
    Sum {
        program: Vec<Op>,
        inputs: Vec<usize>,
    },
}

#[derive(Debug, Clone)]
struct Compiled {
    keys: Vec<Key>,
    /// the input chunk's columns the GPU reads, in the order programs name them
    inputs: Vec<usize>,
    aggregates: Vec<Agg>,
    /// perfect hash slots of groups: `1 << ` the keys' widths together, or 1 without groups
    groups: usize,
}

/// Totals per group: rows, then a sum and a count of valid rows per aggregate.
fn stride(aggregates: usize) -> usize {
    1 + 2 * aggregates
}

/// The largest magnitude a numeric type the GPU reads holds, as its unscaled integer; `None` for other types.
pub(super) fn magnitude(ty: &LogicalType) -> Option<i128> {
    Some(match ty.id() {
        LogicalTypeId::TinyInt => i8::MAX.into(),
        LogicalTypeId::SmallInt => i16::MAX.into(),
        LogicalTypeId::Integer => i32::MAX.into(),
        LogicalTypeId::BigInt => i64::MAX.into(),
        LogicalTypeId::UTinyInt => u8::MAX.into(),
        LogicalTypeId::USmallInt => u16::MAX.into(),
        LogicalTypeId::UInteger => u32::MAX.into(),
        LogicalTypeId::Decimal if ty.physical_type() != PhysicalType::Int128 => {
            let (width, _) = ty.decimal_properties()?;
            10i128.pow(u32::from(width)) - 1
        }
        _ => return None,
    })
}

pub(super) fn scale(ty: &LogicalType) -> u32 {
    ty.decimal_properties().map_or(0, |(_, s)| u32::from(s))
}

/// Whether the GPU can read a column of `ty` as 64-bit integers that compare as its values do: dates as their days, times
/// as what they count, an `ENUM` as the place of its value, a `BOOLEAN` as 0 or 1 and a `DOUBLE` as its [`double_key`].
pub(super) fn readable(ty: &LogicalType) -> bool {
    use LogicalTypeId::{
        Boolean, Date, Double, Enum, Time, Timestamp, TimestampMs, TimestampNs, TimestampSec, TimestampTz,
        TimestampTzNs,
    };
    magnitude(ty).is_some()
        || matches!(
            ty.id(),
            Boolean
                | Date
                | Double
                | Enum
                | Time
                | Timestamp
                | TimestampMs
                | TimestampNs
                | TimestampSec
                | TimestampTz
                | TimestampTzNs
        )
}

/// A constant of a [`readable`] type as the integer the GPU reads it as.
pub(super) fn integer_of(value: &Value) -> Option<i64> {
    match value.data() {
        ValueData::Bool(value) => Some((*value).into()),
        ValueData::Double(value) => Some(double_key(*value)),
        _ => i64::try_from(value.as_i128()?).ok(),
    }
}

/// What makes a value of `to` from one of `from`, for a cast between integers and decimals that is never out of range: a
/// product with a power of ten, or nothing. `None` for other casts.
pub(super) fn widening(from: &LogicalType, to: &LogicalType) -> Option<Vec<Op>> {
    let up = scale(to).checked_sub(scale(from))?;
    let factor = 10i128.pow(up);
    let most = match from.id() {
        LogicalTypeId::Boolean => 1,
        _ => magnitude(from)?,
    };
    if most.checked_mul(factor)? > magnitude(to)? {
        return None;
    }
    Some(if up > 0 {
        vec![Op::Constant(i64::try_from(factor).ok()?), Op::Mul]
    } else {
        Vec::new()
    })
}

/// The op that the function `name` of `children` is, if it is arithmetic on integers and decimals that gives a `ty`.
pub(super) fn arithmetic(name: &str, children: &[BoundExpr], ty: &LogicalType) -> Option<Op> {
    magnitude(ty)?;
    if children.iter().any(|c| magnitude(&c.return_type).is_none()) {
        return None;
    }
    Some(match (name, children.len()) {
        ("-", 1) => Op::Neg,
        ("+", 2) if children.iter().all(|c| scale(&c.return_type) == scale(ty)) => Op::Add,
        ("-", 2) if children.iter().all(|c| scale(&c.return_type) == scale(ty)) => Op::Sub,
        ("*", 2) if scale(&children[0].return_type) + scale(&children[1].return_type) == scale(ty) => Op::Mul,
        _ => return None,
    })
}

/// `expr` as ops on the inputs (`Op::Column(i)` is `inputs[i]`), or `None` where the GPU can't compute it as the CPU
/// does.
pub(super) fn compile(expr: &BoundExpr, inputs: &mut Vec<usize>, ops: &mut Vec<Op>) -> Option<()> {
    let ty = &expr.return_type;
    match &expr.kind {
        BoundExprKind::Reference(column) => {
            if !readable(ty) {
                return None;
            }
            let at = match inputs.iter().position(|c| c == column) {
                Some(at) => at,
                None => {
                    inputs.push(*column);
                    inputs.len() - 1
                }
            };
            ops.push(Op::Column(u8::try_from(at).ok()?));
        }
        BoundExprKind::Constant(value) => {
            if !readable(ty) {
                return None;
            }
            ops.push(Op::Constant(integer_of(value)?));
        }
        BoundExprKind::Cast {
            child, try_cast: false, ..
        } => {
            let widened = widening(&child.return_type, ty)?;
            compile(child, inputs, ops)?;
            ops.extend(widened);
        }
        BoundExprKind::Function { function, children, .. } => {
            let op = arithmetic(&function.name, children, ty)?;
            for child in children {
                compile(child, inputs, ops)?;
            }
            ops.push(op);
        }
        _ => return None,
    }
    Some(())
}

/// The inputs `expr` reads.
fn inputs_of(ops: &[Op]) -> Vec<usize> {
    let mut read: Vec<usize> = ops
        .iter()
        .filter_map(|op| match op {
            Op::Column(c) => Some(usize::from(*c)),
            _ => None,
        })
        .collect();
    read.sort_unstable();
    read.dedup();
    read
}

/// The product of `columns`, each 1 where an input of the row has a value and 0 where it is NULL; `None` of none.
fn product(columns: impl Iterator<Item = u8>) -> Option<Vec<Op>> {
    let mut ops = Vec::new();
    for column in columns {
        ops.push(Op::Column(column));
        if ops.len() > 1 {
            ops.push(Op::Mul);
        }
    }
    (!ops.is_empty()).then_some(ops)
}

/// `ops`, or 0 where an input is NULL by the [`product`] `valid`.
fn where_valid(mut ops: Vec<Op>, valid: Option<Vec<Op>>) -> Program {
    if let Some(valid) = valid {
        ops.extend(valid);
        ops.push(Op::Mul);
    }
    Program(ops)
}

/// What the GPU would run in place of an aggregate, or `None` where it can't run all of it.
fn compile_aggregate(
    types: &[LogicalType],
    groups: &[BoundExpr],
    aggregates: &[BoundAggregate],
    perfect_hash: Option<&[PerfectHashGroup]>,
) -> Option<Compiled> {
    if types.len() != groups.len() + aggregates.len() {
        return None;
    }
    let mut keys = Vec::new();
    let mut shift = 0;
    if !groups.is_empty() {
        let ranges = perfect_hash?;
        if ranges.len() != groups.len() {
            return None;
        }
        for (group, range) in groups.iter().zip(ranges) {
            magnitude(&group.return_type)?;
            if scale(&group.return_type) != 0 || range.bits > 16 {
                return None;
            }
            // one more value than the range has: 0 is NULL
            let width = range.bits + 1;
            keys.push(Key {
                min: range.min,
                width,
                shift,
            });
            shift += width;
        }
    }
    if shift > 16 {
        return None;
    }
    let mut inputs = Vec::new();
    let mut compiled = Vec::new();
    for aggregate in aggregates {
        if aggregate.function.export.is_some()
            || aggregate.distinct
            || aggregate.filter.is_some()
            || !aggregate.order_by.is_empty()
        {
            return None;
        }
        let mut ops = Vec::new();
        compiled.push(
            match (aggregate.function.name.as_str(), aggregate.children.as_slice()) {
                ("count_star", []) => Agg::CountStar,
                // of a column only: the CPU computes an expression it counts, and fails where that overflows
                ("count", [child]) if matches!(child.kind, BoundExprKind::Reference(_)) => {
                    compile(child, &mut inputs, &mut ops)?;
                    Agg::Count {
                        inputs: inputs_of(&ops),
                    }
                }
                // by the optimizer's proof, not by name: a query may call `sum_no_overflow` itself
                ("sum_no_overflow", [child]) if aggregate.proven_no_overflow => {
                    if !matches!(
                        aggregate.return_type.physical_type(),
                        PhysicalType::Int64 | PhysicalType::Int128
                    ) {
                        return None;
                    }
                    compile(child, &mut inputs, &mut ops)?;
                    let read = inputs_of(&ops);
                    // within the kernel's limits as a batch with NULLs in every input runs it: that is only known by then
                    let columns: Vec<u8> = read.iter().map(|&k| u8::try_from(k).ok()).collect::<Option<_>>()?;
                    let largest = where_valid(ops.clone(), product(columns.into_iter()));
                    largest.check(inputs.len()).ok()?;
                    Agg::Sum {
                        inputs: read,
                        program: ops,
                    }
                }
                _ => return None,
            },
        );
    }
    let groups_count = 1usize << shift;
    // a GPU sum per aggregate and one of its valid rows, besides the rows of the group; a batch of more groups than
    // the GPU's table holds is added up on the CPU
    if stride(compiled.len()) > gpu::MAX_SHARED_SLOTS || inputs.len() > 64 {
        return None;
    }
    Some(Compiled {
        keys,
        inputs,
        aggregates: compiled,
        groups: groups_count,
    })
}

/// The GPU aggregate in place of the aggregate these are of, where it can run it and there is a GPU; else the
/// children back, to be planned on the CPU.
pub fn plan(
    types: Vec<LogicalType>,
    groups: Vec<BoundExpr>,
    aggregates: Vec<BoundAggregate>,
    perfect_hash: Option<&[PerfectHashGroup]>,
    children: Vec<Box<dyn PhysicalOperator>>,
) -> std::result::Result<Box<dyn PhysicalOperator>, Unplanned> {
    let compiled = compile_aggregate(&types, &groups, &aggregates, perfect_hash);
    match (compiled, Gpu::get()) {
        (Some(compiled), Some(gpu)) => Ok(Box::new(PhysicalGpuAggregate {
            types,
            groups,
            aggregates,
            totals: Mutex::new(vec![0; compiled.groups * stride(compiled.aggregates.len())]),
            compiled,
            children,
            gpu,
            serial: Mutex::new(None),
            output: Mutex::new(Vec::new()),
        })),
        _ => Err(Unplanned {
            types,
            groups,
            aggregates,
            children,
        }),
    }
}

/// What [`plan`] gives back where the GPU can't run the aggregate.
pub struct Unplanned {
    pub types: Vec<LogicalType>,
    pub groups: Vec<BoundExpr>,
    pub aggregates: Vec<BoundAggregate>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
}

pub struct PhysicalGpuAggregate {
    types: Vec<LogicalType>,
    groups: Vec<BoundExpr>,
    aggregates: Vec<BoundAggregate>,
    compiled: Compiled,
    children: Vec<Box<dyn PhysicalOperator>>,
    gpu: &'static Gpu,
    /// totals of the threads that finished ([`stride`] per group)
    totals: Mutex<Vec<i128>>,
    /// the state of `sink`, where the pipeline is not parallel
    serial: Mutex<Option<Local>>,
    output: Mutex<Vec<DataChunk>>,
}

impl std::fmt::Debug for PhysicalGpuAggregate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PhysicalGpuAggregate")
            .field("groups", &self.groups)
            .field("aggregates", &self.aggregates)
            .field("gpu", &self.gpu.name())
            .finish()
    }
}

/// A thread's batch and totals.
///
/// The GPU adds up a batch's groups in a table as large as there are groups, so the thread numbers the groups in the
/// order it meets them: the batch's key column holds those numbers rather than the perfect hash's slots (Q1's 4 groups
/// are in 2^11 slots).
struct Local {
    region: Option<Region>,
    rows: usize,
    /// per input, whether this batch has a validity column for it (it had a NULL)
    validity: Vec<bool>,
    /// per perfect hash slot, its group's number plus one, 0 where the thread has not met it
    numbers: Vec<u32>,
    /// per group number, its slot
    slots: Vec<usize>,
    /// [`stride`] per group number
    totals: Vec<i128>,
}

/// Copies `count` values of a typed format into `out` as 64-bit integers.
macro_rules! copy_values {
    ($format:expr, $count:expr, $out:expr, $($physical:ident => $t:ty),*) => {
        match $format.physical_type() {
            $(PhysicalType::$physical => {
                let data = $format.data::<$t>();
                for (i, out) in $out.iter_mut().enumerate().take($count) {
                    *out = data[$format.sel.get(i)] as i64;
                }
            })*
            other => return Err(Error::new(ErrorKind::Internal, format!("GPU aggregate input of {}", other.name()))),
        }
    };
}

/// Adds each row's key index (0 for NULL, else its value from `min` plus one) at `key.shift` of its slot.
macro_rules! add_keys {
    ($format:expr, $count:expr, $slots:expr, $key:expr, $($physical:ident => $t:ty),*) => {
        match $format.physical_type() {
            $(PhysicalType::$physical => {
                let data = $format.data::<$t>();
                let limit = 1i128 << $key.width;
                for (i, slot) in $slots.iter_mut().enumerate().take($count) {
                    let index = if $format.is_valid(i) {
                        data[$format.sel.get(i)] as i128 - $key.min + 1
                    } else {
                        0
                    };
                    if !(0..limit).contains(&index) {
                        return Err(Error::new(ErrorKind::Internal, "a perfect hash group outside its range"));
                    }
                    *slot |= (index as i32) << $key.shift;
                }
            })*
            other => return Err(Error::new(ErrorKind::Internal, format!("GPU aggregate group of {}", other.name()))),
        }
    };
}

/// The `count` values of `format` into `out` as 64-bit integers.
pub(super) fn copy_i64s(format: &pintaildb_common::vector::UnifiedFormat, count: usize, out: &mut [i64]) -> Result<()> {
    if format.physical_type() == PhysicalType::Double {
        let data = format.data::<f64>();
        for (i, out) in out.iter_mut().enumerate().take(count) {
            *out = double_key(data[format.sel.get(i)]);
        }
        return Ok(());
    }
    copy_values!(format, count, out,
        Bool => bool, UInt8 => u8, Int8 => i8, UInt16 => u16, Int16 => i16, UInt32 => u32, Int32 => i32, Int64 => i64);
    Ok(())
}

impl PhysicalGpuAggregate {
    fn grouped(&self) -> bool {
        !self.compiled.keys.is_empty()
    }

    fn new_local(&self) -> Local {
        let grouped = self.grouped();
        Local {
            region: None,
            rows: 0,
            validity: vec![false; self.compiled.inputs.len()],
            numbers: if grouped {
                vec![0; self.compiled.groups]
            } else {
                Vec::new()
            },
            slots: if grouped { Vec::new() } else { vec![0] },
            totals: if grouped {
                Vec::new()
            } else {
                vec![0; stride(self.compiled.aggregates.len())]
            },
        }
    }

    /// Region columns: the slots (if grouped), the inputs, then their validity.
    fn columns(&self) -> usize {
        usize::from(self.grouped()) + 2 * self.compiled.inputs.len()
    }

    fn sink_chunk(&self, local: &mut Local, chunk: &DataChunk) -> Result<()> {
        let count = chunk.len();
        if count == 0 {
            return Ok(());
        }
        if local.rows + count > BATCH {
            self.flush(local)?;
        }
        if local.region.is_none() {
            let bytes = self.columns().max(1) * BATCH * 8;
            local.region = Some(
                self.gpu
                    .region(bytes)
                    .map_err(|e| Error::new(ErrorKind::Internal, format!("GPU region: {e}")))?,
            );
        }
        let rows = local.rows;
        let base = usize::from(self.grouped());
        let inputs = self.compiled.inputs.len();
        let region = local.region.as_mut().expect("made above");
        if self.grouped() {
            let slots = &mut region.i32s_mut()[rows..rows + count];
            slots.fill(0);
            for (group, key) in self.groups.iter().zip(&self.compiled.keys) {
                let format = execute(group, chunk)?.to_unified(count);
                add_keys!(format, count, slots, key,
                    UInt8 => u8, Int8 => i8, UInt16 => u16, Int16 => i16, UInt32 => u32, Int32 => i32, Int64 => i64);
            }
            let stride = stride(self.compiled.aggregates.len());
            for slot in slots.iter_mut() {
                let at = *slot as usize;
                let number = match local.numbers[at] {
                    0 => {
                        local.slots.push(at);
                        local.totals.resize(local.totals.len() + stride, 0);
                        local.numbers[at] = local.slots.len() as u32;
                        local.slots.len() - 1
                    }
                    number => number as usize - 1,
                };
                *slot = number as i32;
            }
        }
        for (k, &column) in self.compiled.inputs.iter().enumerate() {
            let format = chunk.column(column).to_unified(count);
            let at = (base + k) * BATCH + rows;
            let values = &mut region.i64s_mut()[at..at + count];
            copy_i64s(&format, count, values)?;
            let has_null = !format.validity.all_valid() && (0..count).any(|i| !format.is_valid(i));
            let valid_at = 2 * (base + inputs + k) * BATCH;
            let valid = &mut region.i32s_mut()[valid_at..valid_at + BATCH];
            if has_null && !local.validity[k] {
                // the rows before this chunk were all valid
                valid[..rows].fill(1);
                local.validity[k] = true;
            }
            if local.validity[k] {
                for (i, v) in valid[rows..rows + count].iter_mut().enumerate() {
                    *v = i32::from(format.is_valid(i));
                }
            }
        }
        local.rows += count;
        Ok(())
    }

    /// The GPU adds up the batch into the thread's totals (the CPU, where it has more groups than the GPU's table holds).
    fn flush(&self, local: &mut Local) -> Result<()> {
        let rows = local.rows;
        let Some(region) = local.region.as_ref().filter(|_| rows > 0) else {
            return Ok(());
        };
        let base = usize::from(self.grouped());
        let inputs = self.compiled.inputs.len();
        let offset = |column: usize| u32::try_from(column * BATCH * 8).expect("a region under 4 GiB");
        let mut columns = Vec::new();
        if self.grouped() {
            columns.push(Column {
                ty: Type::I32,
                source: Source::Flat { region: 0, offset: 0 },
            });
        }
        for k in 0..inputs {
            columns.push(Column {
                ty: Type::I64,
                source: Source::Flat {
                    region: 0,
                    offset: offset(base + k),
                },
            });
        }
        // the validity column of an input, where this batch has one
        let mut validity_of = vec![None; inputs];
        for k in (0..inputs).filter(|&k| local.validity[k]) {
            validity_of[k] = Some(columns.len() as u8);
            columns.push(Column {
                ty: Type::I32,
                source: Source::Flat {
                    region: 0,
                    // an I32 column's words from the start of its slot
                    offset: offset(base + inputs + k),
                },
            });
        }
        let valid_product = |read: &[usize]| product(read.iter().filter_map(|&k| validity_of[k]));
        // what the GPU adds per group, and where it goes in the totals; `None`: the group's rows
        let mut sums = vec![GpuAggregate::Count];
        let mut targets: Vec<usize> = vec![0];
        let mut from_count = Vec::new();
        for (a, aggregate) in self.compiled.aggregates.iter().enumerate() {
            let (value, valid) = (1 + 2 * a, 2 + 2 * a);
            let read = match aggregate {
                Agg::CountStar => continue,
                Agg::Count { inputs } => inputs,
                Agg::Sum { program, inputs } => {
                    let ops: Vec<Op> = program
                        .iter()
                        .map(|op| match op {
                            Op::Column(c) => Op::Column(*c + base as u8),
                            op => *op,
                        })
                        .collect();
                    sums.push(GpuAggregate::Sum(where_valid(ops, valid_product(inputs))));
                    targets.push(value);
                    inputs
                }
            };
            match valid_product(read) {
                Some(product) => {
                    sums.push(GpuAggregate::Sum(Program(product)));
                    targets.push(valid);
                }
                None => from_count.push(valid),
            }
        }
        let groups = local.slots.len();
        let per_group = targets.len();
        let query = Query {
            rows: rows as u32,
            columns,
            filter: None,
            key: self.grouped().then(|| Program(vec![Op::Column(0)])),
            groups: groups as u32,
            aggregates: sums,
        };
        let results = if groups * per_group <= gpu::MAX_SHARED_SLOTS {
            let plan = query
                .plan()
                .map_err(|e| Error::new(ErrorKind::Internal, format!("GPU aggregate plan: {e}")))?;
            self.gpu
                .aggregate(&plan, &[region])
                .map_err(|e| Error::new(ErrorKind::Internal, format!("GPU aggregate: {e}")))?
        } else {
            // the same sums on the CPU, from the region's columns
            let values: Vec<Vec<i64>> = query
                .columns
                .iter()
                .map(|column| {
                    let Source::Flat { offset, .. } = column.source else {
                        unreachable!("the region's columns are flat")
                    };
                    match column.ty {
                        Type::I64 => region.i64s()[offset as usize / 8..][..rows].to_vec(),
                        Type::I32 => region.i32s()[offset as usize / 4..][..rows]
                            .iter()
                            .map(|&v| i64::from(v))
                            .collect(),
                    }
                })
                .collect();
            let values: Vec<&[i64]> = values.iter().map(Vec::as_slice).collect();
            query
                .reference(&values)
                .map_err(|e| Error::new(ErrorKind::Internal, format!("GPU aggregate on the CPU: {e}")))?
        };
        let stride = stride(self.compiled.aggregates.len());
        for g in 0..groups {
            let group = &results[g * per_group..(g + 1) * per_group];
            let totals = &mut local.totals[g * stride..(g + 1) * stride];
            for (value, &target) in group.iter().zip(&targets) {
                totals[target] += value;
            }
            for &target in &from_count {
                totals[target] += group[0];
            }
        }
        local.rows = 0;
        local.validity.fill(false);
        Ok(())
    }

    fn finish_local(&self, mut local: Local) -> Result<()> {
        self.flush(&mut local)?;
        let stride = stride(self.compiled.aggregates.len());
        let mut totals = self.totals.lock();
        for (&slot, values) in local.slots.iter().zip(local.totals.chunks(stride)) {
            for (total, value) in totals[slot * stride..].iter_mut().zip(values) {
                *total += value;
            }
        }
        Ok(())
    }

    /// The result: a row per group that had rows (one row without groups, even of no rows).
    fn result(&self) -> Result<DataChunk> {
        let totals = self.totals.lock();
        let stride = stride(self.compiled.aggregates.len());
        let rows: Vec<usize> = (0..self.compiled.groups)
            .filter(|&g| !self.grouped() || totals[g * stride] > 0)
            .collect();
        let mut columns = Vec::with_capacity(self.types.len());
        for (key, ty) in self.compiled.keys.iter().zip(&self.types) {
            let values: Vec<Option<i128>> = rows
                .iter()
                .map(|&g| {
                    let index = (g >> key.shift) as i128 & ((1 << key.width) - 1);
                    (index > 0).then(|| key.min + index - 1)
                })
                .collect();
            columns.push(vector_of(ty, values.len(), |row| values[row])?);
        }
        for (a, (aggregate, ty)) in self
            .compiled
            .aggregates
            .iter()
            .zip(&self.types[self.groups.len()..])
            .enumerate()
        {
            let values: Vec<Option<i128>> = rows
                .iter()
                .map(|&g| {
                    let totals = &totals[g * stride..(g + 1) * stride];
                    match aggregate {
                        Agg::CountStar => Some(totals[0]),
                        Agg::Count { .. } => Some(totals[2 + 2 * a]),
                        Agg::Sum { .. } => (totals[2 + 2 * a] > 0).then_some(totals[1 + 2 * a]),
                    }
                })
                .collect();
            columns.push(vector_of(ty, values.len(), |row| values[row])?);
        }
        Ok(DataChunk::from_columns(columns, rows.len()))
    }
}

/// A vector of `ty` with the integer `value` gives for each of `count` rows, which of a `DOUBLE` is its [`double_key`].
pub(super) fn vector_of(ty: &LogicalType, count: usize, value: impl Fn(usize) -> Option<i128>) -> Result<Vector> {
    let mut vector = Vector::new(ty.clone(), count.max(1));
    let mut nulls = Vec::new();
    macro_rules! fill {
        ($($physical:ident => $t:ty),*) => {
            match ty.physical_type() {
                $(PhysicalType::$physical => {
                    for (row, out) in vector.data_mut::<$t>()[..count].iter_mut().enumerate() {
                        match value(row) {
                            Some(value) => *out = value as $t,
                            None => nulls.push(row),
                        }
                    }
                })*
                PhysicalType::Bool => {
                    for (row, out) in vector.data_mut::<bool>()[..count].iter_mut().enumerate() {
                        match value(row) {
                            Some(value) => *out = value != 0,
                            None => nulls.push(row),
                        }
                    }
                }
                PhysicalType::Double => {
                    for (row, out) in vector.data_mut::<f64>()[..count].iter_mut().enumerate() {
                        match value(row) {
                            Some(value) => *out = double_of_key(value as i64),
                            None => nulls.push(row),
                        }
                    }
                }
                other => return Err(Error::new(ErrorKind::Internal, format!("GPU aggregate result of {}", other.name()))),
            }
        };
    }
    fill!(UInt8 => u8, Int8 => i8, UInt16 => u16, Int16 => i16, UInt32 => u32, Int32 => i32, Int64 => i64,
        Int128 => i128);
    for row in nulls {
        vector.set_null(row, true);
    }
    Ok(vector)
}

impl PhysicalOperator for PhysicalGpuAggregate {
    fn name(&self) -> &'static str {
        "GPU_AGGREGATE"
    }
    fn explain_details(&self) -> Vec<String> {
        let mut lines = vec![format!("GPU: {}", self.gpu.name())];
        if !self.groups.is_empty() {
            lines.push(format!("Groups: {}", self.groups.len()));
        }
        lines.push(format!("Aggregates: {}", self.aggregates.len()));
        lines
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn is_sink(&self) -> bool {
        true
    }
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let mut serial = self.serial.lock();
        let local = serial.get_or_insert_with(|| self.new_local());
        self.sink_chunk(local, chunk)
    }
    fn parallel_sink(&self) -> bool {
        // its groups are a perfect hash's columns and its aggregates sums and counts: any order adds up the same
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(self.new_local())
    }
    fn sink_local(&self, local: &mut LocalSinkState, _batch: usize, chunk: &DataChunk) -> Result<()> {
        let local = local.downcast_mut::<Local>().expect("a GPU aggregate's thread state");
        self.sink_chunk(local, chunk)
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        let local = local.downcast::<Local>().expect("a GPU aggregate's thread state");
        self.finish_local(*local)
    }
    fn finalize(&self) -> Result<()> {
        if let Some(local) = self.serial.lock().take() {
            self.finish_local(local)?;
        }
        let chunk = self.result()?;
        *self.output.lock() = vec![chunk];
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let next = state.downcast_mut::<usize>().expect("GPU aggregate scan state");
        let chunk = self.output.lock().get(*next).cloned();
        *next += 1;
        Ok(chunk)
    }
}
