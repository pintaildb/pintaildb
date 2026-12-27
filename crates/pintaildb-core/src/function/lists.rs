// Ported from cpp-baseline/src/function/scalar/list/*.cpp and
// cpp-baseline/extension/core_functions/scalar/list/*.cpp @ rust-port-baseline
//
//! The list functions. The searches and the aggregates of lists read the entries and the elements of a vector of LISTs
//! as they lie ([`Lists`]); the others go row by row over `Value`s.

use super::BuiltinFunctions;
use super::aggregates::{StateList, value_key_buffer, value_keys};
use super::binder::{as_bound_before, bind_aggregate_function, expression_return_type};
use super::bit_functions::strict_rows;
use super::combine_types::force_max_logical_type;
use super::generic::{SliceBound, clamp_slice};
use super::nested::{bound_function, row_wise};
use crate::execution::expression_executor::{evaluate_scalar, execute};
use crate::planner::expression::{BoundExpr, BoundExprKind};
use pintaildb_common::comparison::DuckOrd;
use pintaildb_common::types::{Interval, ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, UnifiedFormat, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result};
use std::borrow::Cow;
use std::collections::HashSet;
use std::ops::Range;

/// `list_sum` and the like: `list_aggr` of the aggregate after the prefix.
fn rewritten_aggregate(name: &str) -> Option<&'static str> {
    Some(match name {
        "list_sum" => "sum",
        "list_min" => "min",
        "list_max" => "max",
        "list_avg" => "avg",
        "list_count" => "count",
        "list_first" => "first",
        "list_last" => "last",
        "list_any_value" => "any_value",
        "list_mode" => "mode",
        "list_median" => "median",
        "list_string_agg" => "string_agg",
        "list_product" => "product",
        "list_bool_and" => "bool_and",
        "list_bool_or" => "bool_or",
        "list_stddev_samp" => "stddev_samp",
        "list_stddev_pop" => "stddev_pop",
        "list_var_samp" => "var_samp",
        "list_var_pop" => "var_pop",
        "list_mad" => "mad",
        "list_entropy" => "entropy",
        "list_histogram" => "histogram",
        "list_bit_and" => "bit_and",
        "list_bit_or" => "bit_or",
        "list_bit_xor" => "bit_xor",
        _ => return None,
    })
}

/// Whether [`bind_list_function`] binds `name`.
pub fn is_list_function(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    rewritten_aggregate(&lower).is_some()
        || matches!(
            lower.as_str(),
            "list_aggr"
                | "list_aggregate"
                | "array_aggr"
                | "array_aggregate"
                | "aggregate"
                | "list_contains"
                | "list_has"
                | "array_contains"
                | "array_has"
                | "list_position"
                | "list_indexof"
                | "array_position"
                | "array_indexof"
                | "list_distinct"
                | "array_distinct"
                | "list_unique"
                | "array_unique"
                | "list_reverse"
                | "array_reverse"
                | "list_has_any"
                | "array_has_any"
                | "list_has_all"
                | "array_has_all"
                | "&&"
                | "@>"
                | "<@"
                | "flatten"
                | "list_resize"
                | "array_resize"
                | "list_zip"
                | "array_zip"
                | "list_select"
                | "array_select"
                | "list_where"
                | "array_where"
                | "list_grade_up"
                | "array_grade_up"
                | "grade_up"
        )
}

pub(super) fn no_match(name: &str, children: &[BoundExpr]) -> Error {
    let types: Vec<String> = children
        .iter()
        .map(|c| super::binder::expression_return_type(c).to_string())
        .collect();
    Error::new(
        ErrorKind::Binder,
        format!(
            "No function matches the given name and argument types '{name}({})'. You might need to add explicit type \
             casts.",
            types.join(", ")
        ),
    )
}

/// A LIST of what `child` holds, which also takes ARRAYs and NULLs.
fn as_list(child: BoundExpr) -> BoundExpr {
    match child.return_type.id() {
        LogicalTypeId::Array => {
            let element = child.return_type.child_type().expect("a child type").clone();
            child.cast_to(&LogicalType::list(element), false)
        }
        LogicalTypeId::SqlNull => child.cast_to(&LogicalType::list(LogicalType::SQLNULL), false),
        _ => child,
    }
}

fn element_of(list: &BoundExpr) -> Option<LogicalType> {
    (list.return_type.id() == LogicalTypeId::List).then(|| list.return_type.child_type().expect("a child").clone())
}

fn items(value: &Value) -> &[Value] {
    match value.data() {
        ValueData::List(items) => items,
        _ => &[],
    }
}

fn keys_of(values: &[Value], ty: &LogicalType) -> Result<Vec<Vec<u8>>> {
    let mut vector = Vector::new(ty.clone(), values.len().max(1));
    for (row, value) in values.iter().enumerate() {
        vector.set_value(row, value)?;
    }
    value_keys(&vector, values.len())
}

/// The rows of a vector of LISTs: where the elements of each are in the vector that has them all.
struct Lists<'a> {
    /// `None` for a NULL
    entries: Vec<Option<ListEntry>>,
    elements: &'a Vector,
    /// how many elements that vector has
    size: usize,
}

impl<'a> Lists<'a> {
    fn new(lists: &'a Vector, count: usize) -> Self {
        let rows = lists.to_unified(count);
        let data = rows.data::<ListEntry>();
        let entries = (0..count)
            .map(|row| {
                let at = rows.sel.get(row);
                rows.validity.is_valid(at).then(|| data[at])
            })
            .collect();
        let mut stored = lists;
        while let Some((_, inner)) = stored.dictionary() {
            stored = inner;
        }
        Self {
            entries,
            elements: stored.list_child(),
            size: stored.list_size(),
        }
    }

    /// The elements of `rows` one list after another, and how many they are.
    fn gather(&self, rows: Range<usize>) -> (Cow<'a, Vector>, usize) {
        let entries = || {
            self.entries[rows.clone()]
                .iter()
                .flatten()
                .filter(|entry| entry.length > 0)
        };
        let start = entries().next().map_or(0, |entry| entry.offset);
        let mut end = start;
        let mut adjacent = true;
        let mut total = 0;
        for entry in entries() {
            adjacent &= entry.offset == end;
            end = entry.offset + entry.length;
            total += entry.length as usize;
        }
        let elements = if !adjacent {
            let mut of = Vec::with_capacity(total);
            for entry in entries() {
                of.extend((entry.offset..entry.offset + entry.length).map(|at| at as u32));
            }
            let mut taken = self.elements.clone();
            taken.slice(&SelectionVector::from_vec(of), total);
            Cow::Owned(taken)
        } else if start == 0 {
            Cow::Borrowed(self.elements)
        } else {
            Cow::Owned(self.elements.range(start as usize, total))
        };
        (elements, total)
    }

    /// The part of the elements that the lists lie in: its start and its length.
    fn span(&self) -> (usize, usize) {
        let entries = || self.entries.iter().flatten().filter(|entry| entry.length > 0);
        let start = entries().map(|entry| entry.offset).min().unwrap_or(0) as usize;
        let end = entries().map(|entry| entry.offset + entry.length).max().unwrap_or(0) as usize;
        (start, end - start)
    }
}

/// How many rows of `args` to work out: one, for all of them, if every argument is constant.
fn distinct_rows(args: &DataChunk) -> (usize, bool) {
    let constant = !args.is_empty() && args.columns().iter().all(|c| c.vector_type() == VectorType::Constant);
    (if constant { 1 } else { args.len() }, constant)
}

/// `ListSearchSimpleOp`: where the needle of each row is first among the elements of its list, for the rows whose list
/// is neither NULL nor empty. A NULL needle matches a NULL element only.
fn search(lists: &Lists, needles: &Vector, mut found: impl FnMut(usize, Option<usize>)) -> Result<()> {
    let count = lists.entries.len();
    let (start, length) = lists.span();
    let elements = lists.elements;
    macro_rules! native {
        ($t:ty) => {{
            let (elements, needles) = (elements.to_unified(start + length), needles.to_unified(count));
            search_native::<$t>(&lists.entries, &elements, &needles, found)
        }};
    }
    match elements.physical_type() {
        // (whose bits do not say which are equal)
        _ if elements.logical_type().id() == LogicalTypeId::TimeTz => by_keys(lists, needles, (start, length), found)?,
        PhysicalType::Bool => native!(bool),
        PhysicalType::Int8 => native!(i8),
        PhysicalType::Int16 => native!(i16),
        PhysicalType::Int32 => native!(i32),
        PhysicalType::Int64 => native!(i64),
        PhysicalType::Int128 => native!(i128),
        PhysicalType::UInt8 => native!(u8),
        PhysicalType::UInt16 => native!(u16),
        PhysicalType::UInt32 => native!(u32),
        PhysicalType::UInt64 => native!(u64),
        PhysicalType::UInt128 => native!(u128),
        PhysicalType::Float => native!(f32),
        PhysicalType::Double => native!(f64),
        PhysicalType::Interval => native!(Interval),
        PhysicalType::Varchar
            if matches!(
                elements.logical_type().id(),
                LogicalTypeId::Varchar | LogicalTypeId::Blob
            ) =>
        {
            let (elements, needles) = (elements.to_unified(start + length), needles.to_unified(count));
            for (row, at) in entries_with_elements(&lists.entries) {
                let place = if needles.is_valid(row) {
                    let needle = needles.str_at(row);
                    at.clone()
                        .position(|i| elements.is_valid(i) && elements.str_at(i) == needle)
                } else {
                    at.clone().position(|i| !elements.is_valid(i))
                };
                found(row, place);
            }
        }
        _ => by_keys(lists, needles, (start, length), found)?,
    }
    Ok(())
}

/// [`search`] by the sort keys of the values, which are equal for equal values. `span` is that of the lists.
fn by_keys(
    lists: &Lists,
    needles: &Vector,
    (start, length): (usize, usize),
    mut found: impl FnMut(usize, Option<usize>),
) -> Result<()> {
    let count = lists.entries.len();
    let total: usize = lists.entries.iter().flatten().map(|entry| entry.length as usize).sum();
    // the lists of a dictionary or a constant can share elements, whose keys are made once then
    let shared = length <= total;
    let (values, values_count) = if shared {
        (Cow::Owned(lists.elements.range(start, length)), length)
    } else {
        lists.gather(0..count)
    };
    let keys = value_key_buffer(&values, values_count)?;
    let needle_keys = value_key_buffer(needles, count)?;
    let mut gathered = 0;
    for (row, at) in entries_with_elements(&lists.entries) {
        let first = if shared { at.start - start } else { gathered };
        gathered += at.len();
        let needle = &needle_keys[row];
        found(row, (first..first + at.len()).position(|i| keys[i] == *needle));
    }
    Ok(())
}

/// The rows whose list has elements, and where these are.
fn entries_with_elements(entries: &[Option<ListEntry>]) -> impl Iterator<Item = (usize, Range<usize>)> + '_ {
    entries.iter().enumerate().filter_map(|(row, entry)| {
        let entry = entry.filter(|entry| entry.length > 0)?;
        Some((row, entry.offset as usize..(entry.offset + entry.length) as usize))
    })
}

fn search_native<T: NativeType + DuckOrd>(
    entries: &[Option<ListEntry>],
    elements: &UnifiedFormat,
    needles: &UnifiedFormat,
    mut found: impl FnMut(usize, Option<usize>),
) {
    let (data, wanted) = (elements.data::<T>(), needles.data::<T>());
    let all_valid = elements.validity.all_valid();
    let in_place = all_valid && matches!(elements.sel, SelectionVector::Identity);
    for (row, mut at) in entries_with_elements(entries) {
        let place = if !needles.is_valid(row) {
            if all_valid {
                None
            } else {
                at.position(|i| !elements.is_valid(i))
            }
        } else {
            let needle = wanted[needles.sel.get(row)];
            if in_place {
                data[at].iter().position(|value| value.duck_eq(&needle))
            } else {
                at.position(|i| {
                    let index = elements.sel.get(i);
                    elements.validity.is_valid(index) && data[index].duck_eq(&needle)
                })
            }
        };
        found(row, place);
    }
}

/// `ArraySliceFunction` of lists: `list[begin:end]` and `list[begin:end:step]`. A slice without a step is an entry of
/// its own for elements that stay where they are, if enough of them are in use; else, and with a step, the result has
/// only the elements of its slices.
pub(super) fn list_slice(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let (count, constant) = distinct_rows(args);
    let lists = Lists::new(args.column(0), count);
    let (begins, ends) = (
        SliceBound::new(args.column(1), count),
        SliceBound::new(args.column(2), count),
    );
    let steps = (args.column_count() > 3).then(|| SliceBound::new(args.column(3), count));
    result.prepare_flat(count.max(1));
    let mut nulls = Vec::new();
    // with steps, the elements of the slices so far
    let mut stepped: Vec<u32> = Vec::new();
    let mut used = 0;
    for (row, slot) in result.data_mut::<ListEntry>()[..count].iter_mut().enumerate() {
        *slot = ListEntry::default();
        let step = match &steps {
            // (one left out is 1)
            Some(steps) => steps.at(row).map(|step| step.unwrap_or(1)),
            None => Some(1),
        };
        let (Some(entry), Some(begin), Some(end), Some(step)) =
            (lists.entries[row], begins.at(row), ends.at(row), step)
        else {
            nulls.push(row);
            continue;
        };
        if step == 0 {
            return Err(Error::new(ErrorKind::InvalidInput, "Slice step cannot be zero"));
        }
        // a negative step walks from `begin` down to `end`
        let (lower, upper) = if step < 0 { (end, begin) } else { (begin, end) };
        let (begin, end) = clamp_slice(lower, upper, entry.length as i64);
        let (begin, end) = (entry.offset + begin as u64, entry.offset + end as u64);
        if steps.is_none() {
            if end > begin {
                *slot = ListEntry::new(begin, end - begin);
                used += (end - begin) as usize;
            }
            continue;
        }
        let start = stepped.len();
        let by = step.unsigned_abs() as usize;
        if step < 0 {
            stepped.extend((begin..end).rev().step_by(by).map(|at| at as u32));
        } else {
            stepped.extend((begin..end).step_by(by).map(|at| at as u32));
        }
        *slot = ListEntry::new(start as u64, (stepped.len() - start) as u64);
    }
    let taken = if steps.is_some() {
        Some(stepped)
    } else if used < lists.size / 2 {
        // what reads the elements of the result does not go through all the others
        let mut taken = Vec::with_capacity(used);
        for slot in &mut result.data_mut::<ListEntry>()[..count] {
            let start = taken.len() as u64;
            taken.extend((slot.offset..slot.offset + slot.length).map(|at| at as u32));
            slot.offset = start;
        }
        Some(taken)
    } else {
        None
    };
    let mut elements = lists.elements.clone();
    let size = match taken {
        Some(taken) => {
            let size = taken.len();
            elements.slice(&SelectionVector::from_vec(taken), size);
            elements.flatten(size);
            size
        }
        None => {
            // (elements in a dictionary)
            elements.flatten(lists.size);
            lists.size
        }
    };
    *result.list_child_mut() = elements;
    result.set_list_size(size);
    for row in nulls {
        result.set_null(row, true);
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

fn list_contains(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let (count, constant) = distinct_rows(args);
    let lists = Lists::new(args.column(0), count);
    let needles = args.column(1);
    result.prepare_flat(count.max(1));
    // an empty list never contains anything, not even NULL
    let data = result.data_mut::<bool>();
    data[..count].fill(false);
    search(&lists, needles, |row, place| data[row] = place.is_some())?;
    for (row, entry) in lists.entries.iter().enumerate() {
        if entry.is_none_or(|entry| entry.length > 0 && !needles.is_valid(row)) {
            result.set_null(row, true);
        }
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

fn list_position(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let (count, constant) = distinct_rows(args);
    let lists = Lists::new(args.column(0), count);
    result.prepare_flat(count.max(1));
    // 0 for none
    let data = result.data_mut::<i32>();
    data[..count].fill(0);
    search(&lists, args.column(1), |row, place| {
        data[row] = place.map_or(0, |at| at as i32 + 1);
    })?;
    let missing: Vec<usize> = (0..count).filter(|&row| data[row] == 0).collect();
    missing.into_iter().for_each(|row| result.set_null(row, true));
    if constant {
        result.set_constant();
    }
    Ok(())
}

fn distinct_items(row: &Value) -> Result<Vec<Value>> {
    let values = items(row);
    let ty = row.logical_type().child_type().expect("a list").clone();
    let keys = keys_of(values, &ty)?;
    let mut seen = HashSet::new();
    Ok(values
        .iter()
        .zip(&keys)
        .filter(|(value, key)| !value.is_null() && seen.insert(*key))
        .map(|(value, _)| value.clone())
        .collect())
}

fn list_distinct(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        Value::new(ty.clone(), ValueData::List(distinct_items(&row[0])?))
    })
}

fn list_unique(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        Ok(Value::ubigint(distinct_items(&row[0])?.len() as u64))
    })
}

fn list_reverse(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        Value::new(
            ty.clone(),
            ValueData::List(items(&row[0]).iter().rev().cloned().collect()),
        )
    })
}

fn key_set(row: &Value) -> Result<HashSet<Vec<u8>>> {
    let values = items(row);
    let ty = row.logical_type().child_type().expect("a list").clone();
    let keys = keys_of(values, &ty)?;
    Ok(values
        .iter()
        .zip(keys)
        .filter(|(value, _)| !value.is_null())
        .map(|(_, key)| key)
        .collect())
}

fn list_has_any(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        Ok(Value::boolean(!key_set(&row[0])?.is_disjoint(&key_set(&row[1])?)))
    })
}

fn list_has_all(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        Ok(Value::boolean(key_set(&row[1])?.is_subset(&key_set(&row[0])?)))
    })
}

fn flatten(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let flat = items(&row[0])
            .iter()
            .flat_map(|inner| items(inner).iter().cloned())
            .collect();
        Value::new(ty.clone(), ValueData::List(flat))
    })
}

fn list_resize(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let element = ty.child_type().expect("a list").clone();
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(ty.clone()));
        }
        // `ListResizeFunction`: a NULL size is 0
        let size = row[1].as_i128().unwrap_or(0);
        if size < 0 {
            return Err(Error::new(ErrorKind::OutOfRange, "Cannot resize list to negative size"));
        }
        // `VectorBuffer::GetReserveSize`: a vector holds at most 128GB
        const MAX_VECTOR_SIZE: i128 = 1 << 37;
        if size > MAX_VECTOR_SIZE {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                format!("Cannot resize vector to {size} rows: maximum allowed vector size is 128.0 GiB"),
            ));
        }
        let fill = row.get(2).cloned().unwrap_or_else(|| Value::null(element.clone()));
        let mut values = items(&row[0]).to_vec();
        values.resize(size as usize, fill);
        Value::new(ty.clone(), ValueData::List(values))
    })
}

fn list_zip(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let entry = ty.child_type().expect("a list").clone();
    let children = entry.struct_children().to_vec();
    row_wise(args, result, |row| {
        let lists = &row[..children.len()];
        let longest = lists.iter().map(|l| items(l).len()).max().unwrap_or(0);
        let shortest = lists.iter().map(|l| items(l).len()).min().unwrap_or(0);
        let truncate = matches!(row.get(children.len()).map(Value::data), Some(ValueData::Bool(true)));
        let size = if truncate { shortest } else { longest };
        let mut entries = Vec::with_capacity(size);
        for at in 0..size {
            let fields = lists
                .iter()
                .zip(&children)
                .map(|(list, (_, ty))| items(list).get(at).cloned().unwrap_or_else(|| Value::null(ty.clone())))
                .collect();
            entries.push(Value::new(entry.clone(), ValueData::Struct(fields))?);
        }
        Value::new(ty.clone(), ValueData::List(entries))
    })
}

fn null_selection() -> Error {
    Error::new(
        ErrorKind::InvalidInput,
        "NULLs are not allowed as list elements in the second input parameter.",
    )
}

fn list_select(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let element = ty.child_type().expect("a list").clone();
    strict_rows(args, result, |row| {
        let values = items(&row[0]);
        let mut picked = Vec::new();
        for index in items(&row[1]) {
            let Some(index) = index.as_i128() else {
                return Err(null_selection());
            };
            let at = usize::try_from(index - 1).ok();
            picked.push(
                at.and_then(|at| values.get(at).cloned())
                    .unwrap_or_else(|| Value::null(element.clone())),
            );
        }
        Value::new(ty.clone(), ValueData::List(picked))
    })
}

fn list_where(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let (values, mask) = (items(&row[0]), items(&row[1]));
        if mask.iter().any(Value::is_null) {
            return Err(null_selection());
        }
        // `SetSelectionVectorWhere`: a TRUE past the end of the list selects a NULL
        let element = ty.child_type().cloned().unwrap_or(LogicalType::SQLNULL);
        let picked = mask
            .iter()
            .enumerate()
            .filter(|(_, keep)| matches!(keep.data(), ValueData::Bool(true)))
            .map(|(at, _)| values.get(at).cloned().unwrap_or_else(|| Value::null(element.clone())))
            .collect();
        Value::new(ty.clone(), ValueData::List(picked))
    })
}

fn list_grade_up(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    // `ListSortBindData`: the options are constants, which the binder filled in (`ResolveNullOrder`)
    let option = |column: usize| -> Result<String> {
        match args.columns().get(column) {
            Some(vector) if !args.is_empty() => Ok(vector.get_value(0).try_to_string()?.to_uppercase()),
            _ => Ok(String::new()),
        }
    };
    let descending = option(1)?.starts_with("DESC");
    let nulls_first = option(2)? == "NULLS FIRST";
    strict_rows(args, result, |row| {
        let values = items(&row[0]);
        let element = row[0].logical_type().child_type().expect("a list").clone();
        let keys = keys_of(values, &element)?;
        let mut order: Vec<usize> = (0..values.len()).collect();
        order.sort_by(|a, b| {
            let (left, right) = (values[*a].is_null(), values[*b].is_null());
            if left || right {
                return if nulls_first {
                    right.cmp(&left)
                } else {
                    left.cmp(&right)
                };
            }
            if descending {
                keys[*b].cmp(&keys[*a])
            } else {
                keys[*a].cmp(&keys[*b])
            }
        });
        let grades = order.into_iter().map(|at| Value::bigint(at as i64 + 1)).collect();
        Value::new(ty.clone(), ValueData::List(grades))
    })
}

/// How many elements the lists have that are aggregated at once, unless a single list has more: what the states keep
/// of them is given up before the next ones.
const BATCH_ELEMENTS: usize = 1 << 15;

/// `ListAggregatesFunction`: the aggregate over the items of each list, a group each.
fn list_aggr(args: &DataChunk, result: &mut Vector) -> Result<()> {
    list_aggr_batched(args, result, BATCH_ELEMENTS)
}

fn list_aggr_batched(args: &DataChunk, result: &mut Vector, batch_elements: usize) -> Result<()> {
    let (count, constant) = distinct_rows(args);
    let lists = Lists::new(args.column(0), count);
    result.prepare_flat(count.max(1));
    if lists.entries.iter().any(Option::is_some) {
        let aggregate = ListAggregate::bind(args, result.logical_type())?;
        let mut start = 0;
        while start < count {
            let length = |row: usize| lists.entries[row].map_or(0, |entry| entry.length as usize);
            let mut end = start + 1;
            let mut elements = length(start);
            while end < count && elements + length(end) <= batch_elements {
                elements += length(end);
                end += 1;
            }
            if start == 0 && end == count {
                aggregate.run(&lists, start..end, result)?;
            } else {
                let mut part = Vector::new(result.logical_type().clone(), end - start);
                aggregate.run(&lists, start..end, &mut part)?;
                result.copy_from(&part, &SelectionVector::Identity, end - start, start, StringCopy::Deep);
            }
            start = end;
        }
    }
    for (row, entry) in lists.entries.iter().enumerate() {
        if entry.is_none() {
            result.set_null(row, true);
        }
    }
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// The aggregate of a `list_aggr`, whose name and further arguments are constants.
struct ListAggregate {
    bound: crate::planner::expression::BoundAggregate,
    /// the parameters the aggregate was bound with (its own defaults too), which are packed with each item
    packed: Option<Value>,
    /// `BindMinMax`: a collated string compares by its collated key (`arg_min`/`arg_max`). The type with the
    /// collation, and whether the largest is asked for
    collated: Option<(LogicalType, bool)>,
}

impl ListAggregate {
    fn bind(args: &DataChunk, ty: &LogicalType) -> Result<Self> {
        let element = args.column(0).logical_type().child_type().expect("a list").clone();
        let extras = &args.columns()[1..];
        let name = extras[0].get_value(0).try_to_string()?;
        let set = BuiltinFunctions::get().aggregate(&name).expect("checked when binding");
        // `default_collation` comes with the aggregate's name, an explicit one with the items
        let declared = match extras[0].logical_type().collation() {
            Some(collation) if element.collation().is_none() => element.with_collation(Some(collation)),
            _ => element.clone(),
        };
        let mut children = vec![BoundExpr::constant(Value::null(element))];
        children.extend(extras[1..].iter().map(|extra| BoundExpr::constant(extra.get_value(0))));
        let bound = as_bound_before(|| bind_aggregate_function(set, children, None, false))?;
        let collated = (matches!(set.name.as_str(), "min" | "max")
            && extras.len() == 1
            && declared.id() == LogicalTypeId::Varchar
            && declared.collation().is_some())
        .then(|| (declared, set.name == "max"));
        if collated.is_none() && bound.return_type != *ty {
            return Err(Error::new(
                ErrorKind::Internal,
                format!("{name} of a list gives {}, not {ty}", bound.return_type),
            ));
        }
        let packed = match &bound.children[0].kind {
            BoundExprKind::Function { function, .. } if function.name == "struct_pack" => {
                Some(evaluate_scalar(&bound.children[0])?)
            }
            _ => None,
        };
        Ok(Self {
            bound,
            packed,
            collated,
        })
    }

    /// The results of `rows` into `result`, a flat vector, from its first row on; those of NULLs are of no meaning.
    fn run(&self, lists: &Lists, rows: Range<usize>, result: &mut Vector) -> Result<()> {
        let (elements, total) = lists.gather(rows.clone());
        let entries = &lists.entries[rows];
        if let Some((declared, largest)) = &self.collated {
            return collated_extremes(entries, &elements, total, declared, *largest, result);
        }
        let bound = &self.bound;
        let input_type = &bound.children[0].return_type;
        let mut states = StateList::for_function(&bound.function, Some(input_type), &bound.return_type, entries.len());
        states.resize(entries.len(), bound.function.kind);
        if total > 0 {
            let input = self.input(elements, total)?;
            let mut groups = Vec::with_capacity(total);
            for (group, entry) in entries.iter().enumerate() {
                groups.resize(groups.len() + entry.map_or(0, |entry| entry.length as usize), group);
            }
            let function = &bound.function;
            if !function.update_list_each(Some(&input), total, &groups, &mut states)? {
                let pairs: Vec<(usize, usize)> = groups.into_iter().enumerate().collect();
                function.update_list(Some(&input), total, &pairs, &mut states)?;
            }
        }
        bound.function.finish_list_into(
            &mut states,
            0..entries.len(),
            &bound.return_type,
            Some(input_type),
            result,
            &super::ranks::alone,
        )
    }

    /// The argument of the aggregate for the first `total` of `elements`.
    fn input<'a>(&self, elements: Cow<'a, Vector>, total: usize) -> Result<Cow<'a, Vector>> {
        let input_type = &self.bound.children[0].return_type;
        let Some(packed) = &self.packed else {
            return cast_elements(elements, input_type, total);
        };
        let ValueData::Struct(parameters) = packed.data() else {
            unreachable!("a struct_pack of constants");
        };
        let mut items = cast_elements(elements, &input_type.struct_children()[0].1, total)?.into_owned();
        items.flatten(total);
        let mut input = Vector::new(input_type.clone(), total);
        let (first, others) = input.struct_children_mut().split_first_mut().expect("the items");
        *first = items;
        for (field, parameter) in others.iter_mut().zip(&parameters[1..]) {
            let mut values = Vector::constant(parameter);
            values.flatten(total);
            *field = values;
        }
        Ok(Cow::Owned(input))
    }
}

/// The smallest or largest of each list by the collation of `declared`, the first of equals. `elements` has those of
/// the lists of `entries` one after another.
fn collated_extremes(
    entries: &[Option<ListEntry>],
    elements: &Vector,
    total: usize,
    declared: &LogicalType,
    largest: bool,
    result: &mut Vector,
) -> Result<()> {
    if total == 0 {
        (0..entries.len()).for_each(|row| result.set_null(row, true));
        return Ok(());
    }
    let (key, _) = crate::planner::collation::push_collation(
        BoundExpr::new(BoundExprKind::Reference(0), elements.logical_type().clone()),
        declared,
        "",
        crate::planner::collation::CollationType::AllCollations,
    )?;
    let keys = execute(&key, &DataChunk::from_columns(vec![elements.clone()], total))?.to_unified(total);
    let valid = elements.to_unified(total);
    let mut start = 0;
    let best: Vec<Option<usize>> = entries
        .iter()
        .map(|entry| {
            let end = start + entry.map_or(0, |entry| entry.length as usize);
            let items = (start..end).filter(|&at| valid.is_valid(at));
            start = end;
            items.reduce(|best, at| {
                let order = keys.str_at(at).cmp(keys.str_at(best));
                if if largest { order.is_gt() } else { order.is_lt() } {
                    at
                } else {
                    best
                }
            })
        })
        .collect();
    let mut taken = elements.clone();
    let of = best.iter().map(|at| at.unwrap_or(0) as u32).collect();
    taken.slice(&SelectionVector::from_vec(of), entries.len());
    let taken = cast_elements(Cow::Owned(taken), result.logical_type(), entries.len())?;
    result.copy_from(&taken, &SelectionVector::Identity, entries.len(), 0, StringCopy::Deep);
    for (row, at) in best.iter().enumerate() {
        if at.is_none() {
            result.set_null(row, true);
        }
    }
    Ok(())
}

/// The first `count` of `elements` as values of `ty`.
fn cast_elements<'a>(elements: Cow<'a, Vector>, ty: &LogicalType, count: usize) -> Result<Cow<'a, Vector>> {
    if elements.logical_type() == ty {
        return Ok(elements);
    }
    let cast = BoundExpr::new(BoundExprKind::Reference(0), elements.logical_type().clone()).cast_to(ty, false);
    let input = DataChunk::from_columns(vec![elements.into_owned()], count);
    Ok(Cow::Owned(execute(&cast, &input)?))
}

fn bind_list_aggr(name: &str, aggregate: Option<&str>, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let mut children = children;
    if let Some(aggregate) = aggregate {
        if children.is_empty() {
            return Err(Error::new(
                ErrorKind::Binder,
                format!("Macro {name}() does not support the supplied arguments."),
            ));
        }
        children.insert(1, BoundExpr::constant(Value::varchar(aggregate)));
    }
    if children.len() < 2 {
        return Err(no_match(name, &children));
    }
    let list = as_list(children.remove(0));
    let Some(element) = element_of(&list) else {
        return Err(no_match(name, &[list]));
    };
    let which = children.remove(0).cast_to(&LogicalType::VARCHAR, false);
    if !which.is_foldable() {
        return Err(Error::new(
            ErrorKind::Binder,
            "Aggregate function name must be a constant",
        ));
    }
    let function = evaluate_scalar(&which)?.try_to_string()?;
    let Some(set) = BuiltinFunctions::get().aggregate(&function) else {
        return Err(Error::new(
            ErrorKind::Catalog,
            format!("Aggregate Function with name {function} does not exist!"),
        ));
    };
    if children.iter().any(|child| !child.is_foldable()) {
        // `BindListAggregate` binds the aggregate first, whose bind may refuse the argument itself
        let mut arguments = vec![BoundExpr::constant(Value::null(element.clone()))];
        arguments.extend(children.iter().cloned());
        bind_aggregate_function(set, arguments, None, false)?;
        return Err(Error::new(
            ErrorKind::InvalidInput,
            format!("Aggregate function {function} is not supported for list_aggr: extra arguments must be constant"),
        ));
    }
    let mut probe = vec![BoundExpr::constant(Value::null(element))];
    probe.extend(children.iter().cloned());
    // `BindListAggregate`: an aggregate without the overload is "No matching aggregate function"
    let return_type = bind_aggregate_function(set, probe, None, false)
        .map_err(|error| {
            if error.message.starts_with("No function matches") {
                Error::new(
                    ErrorKind::Binder,
                    format!(
                        "No matching aggregate function
{}",
                        error.message
                    ),
                )
            } else {
                error
            }
        })?
        .return_type;
    let mut arguments = vec![list, which];
    arguments.extend(children);
    Ok(bound_function(name, arguments, return_type, list_aggr))
}

/// `list_contains` and the like, whose needle casts to the elements or the other way around.
fn bind_search(
    name: &str,
    list: BoundExpr,
    needle: BoundExpr,
    return_type: LogicalType,
    callback: super::ScalarCallback,
) -> Result<BoundExpr> {
    // a string constant has to cast to a list, like any other argument of the template LIST(T)
    let list = if matches!(&list.kind, BoundExprKind::Constant(_)) && list.return_type.id() == LogicalTypeId::Varchar {
        list.cast_to(&LogicalType::list(needle.return_type.clone()), false)
    } else {
        as_list(list)
    };
    let Some(element) = element_of(&list) else {
        return Err(no_match(name, &[list, needle]));
    };
    // a string literal takes the type of the elements, and fails to cast to it if it has to
    let needle_type = match expression_return_type(&needle) {
        literal if literal.id() == LogicalTypeId::StringLiteral && element.id() != LogicalTypeId::SqlNull => {
            element.clone()
        }
        _ => needle.return_type.clone(),
    };
    // a VARCHAR next to a type that is not a string deduces no `T`, nor does a nested type next to one that is not
    let varchar = |t: &LogicalType| t.id() == LogicalTypeId::Varchar;
    let nested = |t: &LogicalType| t.is_nested();
    let incompatible = varchar(&element)
        || varchar(&needle_type)
        || nested(&element) != nested(&needle_type)
        || super::aggregates::states_conflict(&element, &needle_type);
    if incompatible
        && needle_type.id() != LogicalTypeId::SqlNull
        && element.id() != LogicalTypeId::SqlNull
        && super::nested::deduce_template(&element, &needle_type).is_none()
    {
        let error = no_match(name, &[list.clone(), needle.clone()]);
        return Err(Error::new(
            ErrorKind::Binder,
            format!(
                "{}\n\tCannot deduce template type 'T', it was inferred to be:\n  - '{element}', from first \
                 occurrence\n  - '{needle_type}', which is incompatible with the previously inferred type",
                error.message
            ),
        ));
    }
    let common = match force_max_logical_type(&element, &needle_type) {
        common if common.id() == LogicalTypeId::SqlNull => LogicalType::INTEGER,
        common => common,
    };
    let list = list.cast_to(&LogicalType::list(common.clone()), false);
    let needle = needle.cast_to(&common, false);
    Ok(bound_function(name, vec![list, needle], return_type, callback))
}

/// Binds a function of [`is_list_function`].
pub fn bind_list_function(name: &str, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let lower = name.to_ascii_lowercase();
    if let Some(aggregate) = rewritten_aggregate(&lower) {
        return bind_list_aggr(&lower, Some(aggregate), children);
    }
    let list_arg = |children: &[BoundExpr]| -> Result<(BoundExpr, LogicalType)> {
        let Some(first) = children.first() else {
            return Err(no_match(&lower, children));
        };
        let list = as_list(first.clone());
        let element = element_of(&list).ok_or_else(|| no_match(&lower, children))?;
        Ok((list, element))
    };
    match lower.as_str() {
        "list_aggr" | "list_aggregate" | "array_aggr" | "array_aggregate" | "aggregate" => {
            bind_list_aggr("list_aggr", None, children)
        }
        "list_contains" | "list_has" | "array_contains" | "array_has" => {
            let [list, needle] = <[BoundExpr; 2]>::try_from(children).map_err(|c| no_match(&lower, &c))?;
            bind_search("list_contains", list, needle, LogicalType::BOOLEAN, list_contains)
        }
        "list_position" | "list_indexof" | "array_position" | "array_indexof" => {
            let [list, needle] = <[BoundExpr; 2]>::try_from(children).map_err(|c| no_match(&lower, &c))?;
            bind_search("list_position", list, needle, LogicalType::INTEGER, list_position)
        }
        "list_distinct" | "array_distinct" => {
            if children.len() != 1 {
                return Err(no_match(&lower, &children));
            }
            let (list, _) = list_arg(&children)?;
            let ty = list.return_type.clone();
            Ok(bound_function("list_distinct", vec![list], ty, list_distinct))
        }
        "list_unique" | "array_unique" => {
            if children.len() != 1 {
                return Err(no_match(&lower, &children));
            }
            let (list, _) = list_arg(&children)?;
            Ok(bound_function(
                "list_unique",
                vec![list],
                LogicalType::UBIGINT,
                list_unique,
            ))
        }
        "list_reverse" | "array_reverse" => {
            if children.len() != 1 {
                return Err(no_match(&lower, &children));
            }
            let (list, _) = list_arg(&children)?;
            let ty = list.return_type.clone();
            Ok(bound_function("list_reverse", vec![list], ty, list_reverse))
        }
        "list_has_any" | "array_has_any" | "list_has_all" | "array_has_all" | "&&" | "@>" | "<@" => {
            // `&&` is also `ST_Intersects_Extent`
            if lower == "&&"
                && let [left, right] = children.as_slice()
                && [left, right]
                    .iter()
                    .any(|c| c.return_type.id() == LogicalTypeId::Geometry)
                && [left, right].iter().all(|c| {
                    matches!(
                        super::binder::expression_return_type(c).id(),
                        LogicalTypeId::Geometry | LogicalTypeId::StringLiteral
                    )
                })
            {
                let geometry = LogicalType::new(LogicalTypeId::Geometry);
                return Ok(super::geometry::bind_intersects_extent(
                    left.clone().cast_to(&geometry, false),
                    right.clone().cast_to(&geometry, false),
                ));
            }
            let (left, right) = match children.as_slice() {
                // `a <@ b` is whether b has all of a
                [left, right] if lower == "<@" => (as_list(right.clone()), as_list(left.clone())),
                [left, right] => (as_list(left.clone()), as_list(right.clone())),
                _ => return Err(no_match(&lower, &children)),
            };
            let (Some(a), Some(b)) = (element_of(&left), element_of(&right)) else {
                return Err(no_match(&lower, &children));
            };
            // `T` of `(LIST(T), LIST(T))`: nested elements with nothing in common deduce no type
            let nested = |t: &LogicalType| t.is_nested();
            let deduced = super::nested::deduce_template(&a, &b);
            if deduced.is_none() && (nested(&a) || nested(&b) || super::aggregates::states_conflict(&a, &b)) {
                let error = no_match(&lower, &children);
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!(
                        "{}\n\tCannot deduce template type 'T', it was inferred to be:\n  - '{a}', from first \
                         occurrence\n  - '{b}', which is incompatible with the previously inferred type",
                        error.message
                    ),
                ));
            }
            let common = LogicalType::list(force_max_logical_type(&a, &b));
            let args = vec![left.cast_to(&common, false), right.cast_to(&common, false)];
            if lower.ends_with("any") || lower == "&&" {
                Ok(bound_function("list_has_any", args, LogicalType::BOOLEAN, list_has_any))
            } else {
                Ok(bound_function("list_has_all", args, LogicalType::BOOLEAN, list_has_all))
            }
        }
        "flatten" => {
            if children
                .first()
                .is_some_and(|c| c.return_type.id() == LogicalTypeId::SqlNull)
            {
                return Ok(BoundExpr::constant(Value::sql_null()));
            }
            let (list, element) = list_arg(&children)?;
            if element.id() == LogicalTypeId::SqlNull {
                let ty = LogicalType::list(LogicalType::SQLNULL);
                return Ok(bound_function("flatten", vec![list], ty, flatten));
            }
            let inner = as_list(BoundExpr::constant(Value::null(element.clone())));
            if element_of(&inner).is_none() {
                return Err(no_match(&lower, &children));
            }
            let ty = inner.return_type.clone();
            let list = list.cast_to(&LogicalType::list(ty.clone()), false);
            Ok(bound_function("flatten", vec![list], ty, flatten))
        }
        "list_resize" | "array_resize" => {
            // a NULL list resizes to NULL, whatever the fill
            if children
                .first()
                .is_some_and(|c| c.return_type.id() == LogicalTypeId::SqlNull)
                && (2..=3).contains(&children.len())
            {
                return Ok(BoundExpr::constant(Value::sql_null()));
            }
            if let Some(first) = children.first()
                && !matches!(
                    first.return_type.id(),
                    LogicalTypeId::List | LogicalTypeId::Array | LogicalTypeId::Unknown
                )
            {
                return Err(Error::new(
                    ErrorKind::Binder,
                    format!("\"{lower}\" can only operate on LISTs"),
                ));
            }
            let (list, element) = list_arg(&children)?;
            if !(2..=3).contains(&children.len()) {
                return Err(no_match(&lower, &children));
            }
            let mut args = vec![list.clone(), children[1].clone().cast_to(&LogicalType::UBIGINT, false)];
            if let Some(fill) = children.get(2) {
                super::aggregates::check_state_cast(&fill.return_type, &element)?;
                args.push(fill.clone().cast_to(&element, false));
            }
            Ok(bound_function("list_resize", args, list.return_type, list_resize))
        }
        "list_zip" | "array_zip" => {
            let mut children = children;
            let truncate = match children.last() {
                Some(last) if last.return_type.id() == LogicalTypeId::Boolean => children.pop(),
                _ => None,
            };
            let mut args = Vec::with_capacity(children.len() + 1);
            let mut fields = Vec::with_capacity(children.len());
            for child in children {
                let list = as_list(child);
                let element = element_of(&list).ok_or_else(|| no_match(&lower, &[]))?;
                fields.push(element);
                args.push(list);
            }
            if args.is_empty() {
                return Err(no_match(&lower, &args));
            }
            args.extend(truncate);
            let ty = LogicalType::list(LogicalType::tuple(fields));
            Ok(bound_function("list_zip", args, ty, list_zip))
        }
        "list_select" | "array_select" => {
            let (list, _) = list_arg(&children)?;
            let [_, indexes] = children.as_slice() else {
                return Err(no_match(&lower, &children));
            };
            let indexes = as_list(indexes.clone()).cast_to(&LogicalType::list(LogicalType::BIGINT), false);
            let ty = list.return_type.clone();
            Ok(bound_function("list_select", vec![list, indexes], ty, list_select))
        }
        "list_where" | "array_where" => {
            let (list, _) = list_arg(&children)?;
            let [_, mask] = children.as_slice() else {
                return Err(no_match(&lower, &children));
            };
            let mask = as_list(mask.clone()).cast_to(&LogicalType::list(LogicalType::BOOLEAN), false);
            let ty = list.return_type.clone();
            Ok(bound_function("list_where", vec![list, mask], ty, list_where))
        }
        "list_grade_up" | "array_grade_up" | "grade_up" => {
            // `ListGradeUpBind`: what is not a list (a VARIANT matches `LIST(ANY)` uncast) is refused
            if children
                .first()
                .is_some_and(|c| c.return_type.id() == LogicalTypeId::Variant)
            {
                return Err(Error::new(ErrorKind::Binder, "list_grade_up can only operate on LISTs"));
            }
            let (list, _) = list_arg(&children)?;
            let mut args = vec![list];
            args.extend(
                children[1..]
                    .iter()
                    .map(|c| c.clone().cast_to(&LogicalType::VARCHAR, false)),
            );
            let ty = LogicalType::list(LogicalType::BIGINT);
            Ok(bound_function("list_grade_up", args, ty, list_grade_up))
        }
        other => unreachable!("{other} is not a list function"),
    }
}

#[cfg(test)]
mod tests {
    use super::super::generic::tests::{array_slice_by_value, slice_bounds};
    use super::*;
    use rayon::prelude::*;

    // The functions as they were, a `Value` at a time, which the ones above are compared with.

    /// `ListSearchSimpleOp`: where the needle is among the elements. A NULL needle matches a NULL
    /// element only.
    fn search_by_value(values: &[Value], needle: &Value) -> Result<Option<usize>> {
        let ty = needle.logical_type();
        let keys = keys_of(values, ty)?;
        let target = keys_of(std::slice::from_ref(needle), ty)?;
        Ok(values
            .iter()
            .zip(&keys)
            .position(|(value, key)| value.is_null() == needle.is_null() && *key == target[0]))
    }

    fn list_contains_by_value(args: &DataChunk, result: &mut Vector) -> Result<()> {
        row_wise(args, result, |row| {
            if row[0].is_null() {
                return Ok(Value::null(LogicalType::BOOLEAN));
            }
            let values = items(&row[0]);
            // an empty list never contains anything, not even NULL
            if values.is_empty() {
                return Ok(Value::boolean(false));
            }
            if row[1].is_null() {
                return Ok(Value::null(LogicalType::BOOLEAN));
            }
            Ok(Value::boolean(search_by_value(values, &row[1])?.is_some()))
        })
    }

    fn list_position_by_value(args: &DataChunk, result: &mut Vector) -> Result<()> {
        row_wise(args, result, |row| {
            if row[0].is_null() {
                return Ok(Value::null(LogicalType::INTEGER));
            }
            Ok(match search_by_value(items(&row[0]), &row[1])? {
                Some(at) => Value::integer(at as i32 + 1),
                None => Value::null(LogicalType::INTEGER),
            })
        })
    }

    /// `ListAggregatesFunction`: the aggregate over the items of each list.
    fn list_aggr_by_value(args: &DataChunk, result: &mut Vector) -> Result<()> {
        let ty = result.logical_type().clone();
        // `default_collation` comes with the aggregate's name, an explicit one with the items
        let declared = args.column(0).logical_type().child_type().map(|element| {
            match args.columns().get(1).and_then(|which| which.logical_type().collation()) {
                Some(collation) if element.collation().is_none() => element.with_collation(Some(collation)),
                _ => element.clone(),
            }
        });
        row_wise(args, result, |row| {
            if row[0].is_null() {
                return Ok(Value::null(ty.clone()));
            }
            let name = row[1].try_to_string()?;
            let set = BuiltinFunctions::get().aggregate(&name).expect("checked when binding");
            let element = row[0].logical_type().child_type().expect("a list").clone();
            let mut children: Vec<BoundExpr> = vec![BoundExpr::constant(Value::null(element.clone()))];
            children.extend(row[2..].iter().map(|extra| BoundExpr::constant(extra.clone())));
            let bound = as_bound_before(|| bind_aggregate_function(set, children, None, false))?;
            let values = items(&row[0]);
            // `BindMinMax`: a collated string compares by its collated key (`arg_min`/`arg_max`)
            if matches!(set.name.as_str(), "min" | "max")
                && row.len() == 2
                && let Some(declared) = declared
                    .as_ref()
                    .filter(|d| d.id() == LogicalTypeId::Varchar && d.collation().is_some())
            {
                return collated_extreme(values, declared, set.name == "max", &ty);
            }
            let input_type = bound.children[0].return_type.clone();
            // the parameters the aggregate was bound with (its own defaults too), packed with each item
            let packed = match &bound.children[0].kind {
                BoundExprKind::Function { function, .. } if function.name == "struct_pack" => {
                    Some(evaluate_scalar(&bound.children[0])?)
                }
                _ => None,
            };
            let mut vector = Vector::new(input_type.clone(), values.len().max(1));
            for (at, value) in values.iter().enumerate() {
                let value = if let Some(packed) = &packed {
                    let ValueData::Struct(parameters) = packed.data() else {
                        unreachable!("a struct_pack of constants");
                    };
                    let mut fields = vec![cast_value(value, &input_type.struct_children()[0].1)?];
                    fields.extend(parameters[1..].iter().cloned());
                    Value::new(input_type.clone(), ValueData::Struct(fields))?
                } else {
                    cast_value(value, &input_type)?
                };
                vector.set_value(at, &value)?;
            }
            let selected: Vec<(usize, usize)> = (0..values.len()).map(|at| (at, 0)).collect();
            let mut states = [bound.function.kind.initial_state()];
            if !selected.is_empty() {
                bound
                    .function
                    .update(Some(&vector), values.len(), &selected, &mut states)?;
            }
            let input = Some(&input_type);
            bound.function.finalize(&states[0], &bound.return_type, input)
        })
    }

    /// The smallest or largest of `values` by the collation of `element`, the first of equals.
    fn collated_extreme(values: &[Value], element: &LogicalType, largest: bool, ty: &LogicalType) -> Result<Value> {
        let mut best: Option<(Value, &Value)> = None;
        for value in values.iter().filter(|v| !v.is_null()) {
            let (key, _) = crate::planner::collation::push_collation(
                BoundExpr::constant(value.clone()),
                element,
                "",
                crate::planner::collation::CollationType::AllCollations,
            )?;
            let key = evaluate_scalar(&key)?;
            let better = best.as_ref().is_none_or(|(current, _)| {
                let order = match (key.data(), current.data()) {
                    (ValueData::Bytes(a), ValueData::Bytes(b)) => a.cmp(b),
                    _ => std::cmp::Ordering::Equal,
                };
                if largest { order.is_gt() } else { order.is_lt() }
            });
            if better {
                best = Some((key, value));
            }
        }
        match best {
            Some((_, value)) => cast_value(value, ty),
            None => Ok(Value::null(ty.clone())),
        }
    }

    fn cast_value(value: &Value, ty: &LogicalType) -> Result<Value> {
        if value.logical_type() == ty {
            return Ok(value.clone());
        }
        evaluate_scalar(&BoundExpr::constant(value.clone()).cast_to(ty, false))
    }

    /// Enough for each combination of a length of a list (every 5 rows) and a NULL one (every 7).
    const ROWS: usize = 36;

    /// Element `i` of `ty`: few different ones, every fifth NULL if `nulls`.
    fn element(ty: &LogicalType, i: usize, nulls: bool) -> Value {
        use LogicalTypeId as L;
        if nulls && i % 5 == 3 {
            return Value::null(ty.clone());
        }
        let text = |text: String| cast_value(&Value::varchar(text), ty).unwrap();
        match ty.id() {
            L::Double | L::Float => {
                let special = [
                    f64::NAN,
                    -0.0,
                    0.0,
                    f64::INFINITY,
                    f64::NEG_INFINITY,
                    1e16,
                    -1e16,
                    0.1,
                    1.0,
                    5e-324,
                ];
                // every other stretch without what is not finite, so that sums say something
                let value = special[if (i / 16).is_multiple_of(2) { 5 + i % 5 } else { i % 10 }];
                if ty.id() == L::Float {
                    Value::float(value as f32)
                } else {
                    Value::double(value)
                }
            }
            // equal intervals that are written differently
            L::Interval => text(["1 month", "30 days", "2 days", "48 hours", "1 year"][i % 5 % 4 + i % 2].into()),
            L::TimeTz => text(["10:00:00+00", "11:00:00+01", "12:00:00+00", "10:00:00+00"][i % 4].into()),
            // texts that are inlined and texts that are not, in both cases
            L::Varchar if ty.alias().is_none() => {
                let word = [
                    "b",
                    "B",
                    "a",
                    "a long text that is not inlined",
                    "A LONG text that is not inlined",
                    "",
                ];
                Value::varchar(word[i % 6])
            }
            L::Blob => text(["\\x00", "\\x01", "\\x00\\x01", "a long blob that is not inlined"][i % 4].into()),
            L::Bit => text(["101", "0101", "1", "0"][i % 4].into()),
            L::Uuid => text(format!("00000000-0000-0000-0000-00000000000{}", i % 7)),
            L::Date | L::Timestamp => text(format!("2020-01-0{}", i % 7 + 1)),
            L::List | L::Array => {
                let length = ty.array_size().map_or(i % 3, |size| size as usize);
                let child = ty.child_type().unwrap();
                let items = (0..length).map(|k| element(child, i + k, nulls)).collect();
                Value::new(ty.clone(), ValueData::List(items)).unwrap()
            }
            L::Struct => {
                let fields = ty.struct_children().iter().enumerate();
                let fields = fields.map(|(k, (_, field))| element(field, i + k, nulls)).collect();
                Value::new(ty.clone(), ValueData::Struct(fields)).unwrap()
            }
            L::Boolean => Value::boolean(i.is_multiple_of(3)),
            _ => cast_value(&Value::integer(i as i32 % 11), ty).unwrap(),
        }
    }

    fn types() -> Vec<LogicalType> {
        use LogicalTypeId as L;
        let plain = [
            L::TinyInt,
            L::SmallInt,
            L::BigInt,
            L::HugeInt,
            L::UTinyInt,
            L::USmallInt,
            L::UInteger,
            L::UBigInt,
            L::UHugeInt,
            L::Float,
            L::Date,
            L::Timestamp,
            L::TimeTz,
            L::Interval,
            L::Blob,
            L::Bit,
            L::Uuid,
        ];
        let mut types: Vec<LogicalType> = plain.into_iter().map(LogicalType::new).collect();
        types.extend([
            LogicalType::BOOLEAN,
            LogicalType::INTEGER,
            LogicalType::DOUBLE,
            LogicalType::VARCHAR,
            LogicalType::VARCHAR.with_collation(Some("nocase")),
            LogicalType::decimal(4, 1),
            LogicalType::decimal(30, 3),
            LogicalType::list(LogicalType::DOUBLE),
            LogicalType::list(LogicalType::VARCHAR),
            LogicalType::array(LogicalType::INTEGER, 2),
            LogicalType::struct_type(vec![
                ("a".to_string(), LogicalType::INTEGER),
                ("b".to_string(), LogicalType::VARCHAR),
            ]),
        ]);
        types
    }

    /// Vectors of lists of `ty` of each kind, for [`ROWS`] rows.
    fn lists(ty: &LogicalType) -> Vec<(&'static str, Vector)> {
        let list = LogicalType::list(ty.clone());
        let row = |i: usize, nulls: bool| {
            if nulls && i % 7 == 5 {
                return Value::null(list.clone());
            }
            let length = [3, 0, 1, 17, 6][i % 5];
            let items = (0..length)
                .map(|k| element(ty, i * 3 + k, nulls && !i.is_multiple_of(4)))
                .collect();
            Value::new(list.clone(), ValueData::List(items)).unwrap()
        };
        let flat = |nulls| {
            let mut vector = Vector::new(list.clone(), ROWS);
            (0..ROWS).for_each(|i| vector.set_value(i, &row(i, nulls)).unwrap());
            vector
        };
        let slice = |vector: &Vector, of: fn(usize) -> usize| {
            let mut sliced = vector.clone();
            sliced.slice(
                &SelectionVector::from_vec((0..ROWS).map(|i| of(i) as u32).collect()),
                ROWS,
            );
            sliced
        };
        // the rows made NULL here keep their elements, and the entries go backwards
        let mut unordered = flat(true);
        for i in 0..ROWS / 2 {
            unordered.data_mut::<ListEntry>().swap(i, ROWS - 1 - i);
        }
        unordered.validity_mut().set_all_valid();
        (0..ROWS).step_by(6).for_each(|i| unordered.set_null(i, true));
        // elements that are a dictionary themselves
        let mut inner = flat(true);
        let size = inner.list_size();
        let backwards = SelectionVector::from_vec((0..size as u32).rev().collect());
        inner.list_child_mut().slice(&backwards, size);
        let empty = Value::new(list.clone(), ValueData::List(Vec::new())).unwrap();
        let nulls = Value::new(list.clone(), ValueData::List(vec![Value::null(ty.clone()); 3])).unwrap();
        vec![
            ("no NULLs", flat(false)),
            ("NULLs", flat(true)),
            ("a dictionary", slice(&flat(true), |i| i * 7 % ROWS)),
            ("a dictionary of few", slice(&flat(true), |i| 20 + i % 4)),
            ("the later rows", slice(&flat(false), |i| ROWS / 2 + i / 2)),
            ("entries out of order", unordered),
            ("elements in a dictionary", inner),
            ("a constant", Vector::constant(&row(3, true))),
            ("a constant NULL", Vector::constant_null(list.clone())),
            ("a constant without elements", Vector::constant(&empty)),
            ("only NULL elements", Vector::constant(&nulls)),
        ]
    }

    type Callback = fn(&DataChunk, &mut Vector) -> Result<()>;

    fn assert_same(what: &str, args: &DataChunk, ty: &LogicalType, typed: Callback, by_value: Callback) {
        if let Some(difference) = difference(args, ty, typed, by_value, |value| format!("{value:?}")) {
            panic!("{what}, {difference}");
        }
    }

    /// The first row for which `typed` does not give what `by_value` gives, as `shown`, or how else they differ.
    fn difference(
        args: &DataChunk,
        ty: &LogicalType,
        typed: Callback,
        by_value: Callback,
        shown: fn(&Value) -> String,
    ) -> Option<String> {
        let run = |callback: Callback| {
            let mut result = Vector::new(ty.clone(), 1);
            callback(args, &mut result).map(|()| {
                (0..args.len())
                    .map(|row| shown(&result.get_value(row)))
                    .collect::<Vec<_>>()
            })
        };
        match (run(typed), run(by_value)) {
            (Ok(typed), Ok(by_value)) => {
                let row = (0..args.len()).find(|&row| typed[row] != by_value[row])?;
                let list = args.column(0).get_value(row);
                Some(format!(
                    "row {row}: {} instead of {} for {list:?}",
                    typed[row], by_value[row]
                ))
            }
            (Err(typed), Err(by_value)) if typed.message == by_value.message => None,
            (typed, by_value) => Some(format!("{typed:?} instead of {by_value:?}")),
        }
    }

    /// `list_contains` and `list_position` find what they found a `Value` at a time.
    #[test]
    fn searches_like_each_value() {
        for ty in types() {
            let needle = |i: usize| element(&ty, i * 5 + 1, true);
            let mut flat = Vector::new(ty.clone(), ROWS);
            (0..ROWS).for_each(|i| flat.set_value(i, &needle(i)).unwrap());
            let mut dictionary = flat.clone();
            let backwards = SelectionVector::from_vec((0..ROWS as u32).rev().collect());
            dictionary.slice(&backwards, ROWS);
            let mut needles = vec![flat, dictionary, Vector::constant_null(ty.clone())];
            needles.extend((0..6).map(|i| Vector::constant(&needle(i))));
            for (kind, lists) in lists(&ty) {
                for (n, needles) in needles.iter().enumerate() {
                    let args = DataChunk::from_columns(vec![lists.clone(), needles.clone()], ROWS);
                    let what = format!("{ty}, {kind}, needles {n}");
                    let boolean = LogicalType::BOOLEAN;
                    assert_same(&what, &args, &boolean, list_contains, list_contains_by_value);
                    assert_same(
                        &what,
                        &args,
                        &LogicalType::INTEGER,
                        list_position,
                        list_position_by_value,
                    );
                }
            }
        }
    }

    /// Slices of lists are those of a `Value` at a time, without a step and with one, and the elements they have are
    /// all in the result.
    #[test]
    fn slices_like_each_value() {
        let steps = [None, Some(1), Some(2), Some(-1), Some(-3), Some(i64::MIN), Some(0)];
        let mut steps: Vec<Option<Vector>> = steps
            .map(|step| step.map(|step| Vector::constant(&Value::bigint(step))))
            .into();
        steps.push(Some(Vector::constant_null(LogicalType::BIGINT)));
        // a step left out, and another in each row
        let bounds = slice_bounds(ROWS);
        steps.push(Some(bounds[0].clone()));
        let mut each = Vector::new(LogicalType::BIGINT, ROWS);
        (0..ROWS).for_each(|i| each.set_value(i, &Value::bigint([1, -1, 2, -2][i % 4])).unwrap());
        steps.push(Some(each));
        types().into_par_iter().enumerate().for_each(|(t, ty)| {
            for (k, (kind, lists)) in lists(&ty).into_iter().enumerate() {
                let list = lists.logical_type().clone();
                for (b, begin) in bounds.iter().enumerate() {
                    for (e, end) in bounds.iter().enumerate() {
                        for (s, step) in steps.iter().enumerate() {
                            // a part of them for each type, each of them for some
                            if (t + k + b * 3 + e + s) % 5 != 0 {
                                continue;
                            }
                            let mut columns = vec![lists.clone(), begin.clone(), end.clone()];
                            columns.extend(step.clone());
                            let args = DataChunk::from_columns(columns, ROWS);
                            let what = format!("{ty}, {kind}, bounds {b} and {e}, step {s}");
                            assert_same(&what, &args, &list, list_slice, array_slice_by_value);
                            let mut result = Vector::new(list.clone(), 1);
                            if list_slice(&args, &mut result).is_err() {
                                continue;
                            }
                            result.flatten(ROWS);
                            let size = result.list_size();
                            assert!(size <= result.list_child().capacity(), "{what}");
                            for entry in &result.data::<ListEntry>()[..ROWS] {
                                assert!((entry.offset + entry.length) as usize <= size, "{what}");
                            }
                        }
                    }
                }
            }
        });
    }

    /// Every aggregate that takes a list's elements gives what it gave a `Value` at a time, whether the lists go into
    /// it all at once or in parts.
    #[test]
    fn aggregates_like_each_value() {
        let small: Callback = |args, result| list_aggr_batched(args, result, 20);
        // `entropy` adds up its terms in an order that changes from run to run, and with it the last digit
        let rounded = |value: &Value| match value.data() {
            ValueData::Double(value) => format!("{value:.9}"),
            _ => format!("{value:?}"),
        };
        // which aggregates take a type, and the first difference of each that has one
        let compare = |ty: LogicalType| {
            let mut compared = HashSet::new();
            let mut differences = std::collections::BTreeMap::new();
            let lists = lists(&ty);
            for set in BuiltinFunctions::get().aggregate_sets() {
                let half = || Value::double(0.5);
                let extras = [
                    vec![],
                    vec![half()],
                    vec![Value::integer(2)],
                    vec![Value::varchar("-")],
                    vec![
                        Value::new(
                            LogicalType::list(LogicalType::DOUBLE),
                            ValueData::List(vec![half(), half()]),
                        )
                        .unwrap(),
                    ],
                ];
                for extra in extras {
                    let mut children = vec![
                        BoundExpr::new(BoundExprKind::Reference(0), LogicalType::list(ty.clone())),
                        BoundExpr::constant(Value::varchar(set.name.as_str())),
                    ];
                    children.extend(extra.iter().cloned().map(BoundExpr::constant));
                    let Ok(bound) = bind_list_aggr("list_aggr", None, children) else {
                        continue;
                    };
                    let mut columns = vec![Vector::constant(&Value::varchar(set.name.as_str()))];
                    columns.extend(extra.iter().map(Vector::constant));
                    for (kind, lists) in &lists {
                        let mut all = vec![lists.clone()];
                        all.extend(columns.iter().cloned());
                        let args = DataChunk::from_columns(all, ROWS);
                        let what = format!("{} of {ty} with {extra:?}, {kind}", set.name);
                        let result = &bound.return_type;
                        let shown = if set.name == "entropy" {
                            rounded
                        } else {
                            |value: &Value| format!("{value:?}")
                        };
                        for typed in [list_aggr as Callback, small] {
                            if let Some(difference) = difference(&args, result, typed, list_aggr_by_value, shown) {
                                let first = || format!("{what}, {difference}");
                                differences.entry(set.name.clone()).or_insert_with(first);
                            }
                        }
                    }
                    compared.insert(set.name.clone());
                }
            }
            (compared, differences)
        };
        let results: Vec<_> = types().into_par_iter().map(compare).collect();
        let differences: Vec<_> = results.iter().flat_map(|(_, differences)| differences).collect();
        assert!(differences.is_empty(), "{differences:#?}");
        for name in [
            "sum",
            "avg",
            "min",
            "max",
            "count",
            "first",
            "list",
            "string_agg",
            "median",
            "histogram",
        ] {
            assert!(
                results.iter().any(|(compared, _)| compared.contains(name)),
                "{name} was compared"
            );
        }
    }

    /// No rows, and lists of which one has more elements than are aggregated at once.
    #[test]
    fn no_rows_and_long_lists() {
        let list = LogicalType::list(LogicalType::BIGINT);
        let long = (0..BATCH_ELEMENTS as i64 + 10).map(Value::bigint).collect();
        let mut lists = Vector::new(list.clone(), 3);
        for (row, items) in [vec![Value::bigint(1)], long, vec![Value::bigint(2)]]
            .into_iter()
            .enumerate()
        {
            lists
                .set_value(row, &Value::new(list.clone(), ValueData::List(items)).unwrap())
                .unwrap();
        }
        let name = Vector::constant(&Value::varchar("max"));
        for count in [0, 3] {
            let args = DataChunk::from_columns(vec![lists.clone(), name.clone()], count);
            assert_same("max", &args, &LogicalType::BIGINT, list_aggr, list_aggr_by_value);
            let needles = Vector::constant(&Value::bigint(BATCH_ELEMENTS as i64));
            let args = DataChunk::from_columns(vec![lists.clone(), needles], count);
            let integer = LogicalType::INTEGER;
            assert_same("position", &args, &integer, list_position, list_position_by_value);
        }
    }
}
