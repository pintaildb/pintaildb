// Ported from cpp-baseline/extension/core_functions/scalar/list/{array_slice,list_sort}.cpp,
// cpp-baseline/extension/core_functions/scalar/map/{map_keys_values,map_entries,map_from_entries,
// cardinality}.cpp, cpp-baseline/extension/core_functions/scalar/string/{repeat,hex}.cpp,
// cpp-baseline/extension/core_functions/scalar/date/to_interval.cpp and
// cpp-baseline/src/function/scalar/string/{length,concat,concat_ws,like,caseconvert}.cpp
// @ rust-port-baseline
//
//! The helpers that the type tests lean on, ahead of the rest of Phase 5's function library.
//! They run row by row over values.

use super::bit_functions::{bit_length, strict_rows};
use super::cast::{CastMode, cast_vector};
use super::combine_types::normalize_type;
use super::dates::{bind_date_function, is_date_function};
use super::lists::{bind_list_function, is_list_function, list_slice};
use super::nested::{bind_nested_function, bound_function, row_wise};
use super::printf::format_callback;
use super::{ScalarCallback, ScalarFunction, ScalarFunctionSet};
use crate::planner::binder::range_parameters;
use crate::planner::expression::{BoundExpr, BoundExprKind};
use parking_lot::Mutex;
use pintaildb_common::hash::{combine_hash, hash_vector};
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType, create_sort_keys};
use pintaildb_common::string_util;
use pintaildb_common::types::{Interval, ListEntry, LogicalType, LogicalTypeId, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, UnifiedFormat, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result, executor};

fn binder_error(message: impl Into<String>) -> Error {
    Error::new(ErrorKind::Binder, message)
}

fn invalid_input(message: &str) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

fn no_match(name: &str, children: &[BoundExpr]) -> Error {
    let types: Vec<String> = children
        .iter()
        .map(|c| super::binder::expression_return_type(c).to_string())
        .collect();
    binder_error(format!(
        "No function matches the given name and argument types '{name}({})'. You might need to add explicit type \
         casts.",
        types.join(", ")
    ))
}

fn text_of(value: &Value) -> String {
    match value.data() {
        ValueData::Bytes(bytes) => String::from_utf8_lossy(bytes).into_owned(),
        _ => value.try_to_string().unwrap_or_default(),
    }
}

fn is_list(ty: &LogicalType) -> bool {
    matches!(ty.id(), LogicalTypeId::List | LogicalTypeId::Array)
}

fn items_of(value: &Value) -> &[Value] {
    match value.data() {
        ValueData::List(items) => items,
        _ => &[],
    }
}

/// The value at the end of an ARRAY-to-LIST cast.
fn as_list(child: BoundExpr) -> BoundExpr {
    if child.return_type.id() == LogicalTypeId::Array {
        let list = LogicalType::list(child.return_type.child_type().expect("a child type").clone());
        child.cast_to(&list, false)
    } else {
        child
    }
}

/// `ClampIndex`: a position from the end becomes one from the start, inside of the value.
fn clamp_index(index: i64, length: i64, is_min: bool) -> i64 {
    if index < 0 {
        let index = if is_min { index } else { index + 1 };
        return (length + index).max(0);
    }
    index.min(length)
}

/// The 0-based `[begin, end)` of a slice of `length`, whose bounds are `None` where they were left out.
pub(super) fn clamp_slice(begin: Option<i64>, end: Option<i64>, length: i64) -> (i64, i64) {
    let begin = begin.map_or(0, |b| if b > 0 { b - 1 } else { b });
    let (begin, end) = (
        clamp_index(begin, length, true),
        clamp_index(end.unwrap_or(length), length, false),
    );
    (begin, end.max(begin))
}

/// A bound of the slices of a vector's rows.
pub(super) enum SliceBound {
    /// left out: an empty list stands for it
    Missing,
    /// BIGINTs
    Given(UnifiedFormat),
}

impl SliceBound {
    pub(super) fn new(column: &Vector, rows: usize) -> Self {
        if is_list(column.logical_type()) {
            Self::Missing
        } else {
            Self::Given(column.to_unified(rows))
        }
    }

    /// The bound of `row`, `None` if it was left out; or `None` for a NULL, which makes the slice NULL.
    pub(super) fn at(&self, row: usize) -> Option<Option<i64>> {
        match self {
            Self::Missing => Some(None),
            Self::Given(bounds) => {
                let at = bounds.sel.get(row);
                bounds.validity.is_valid(at).then(|| Some(bounds.data::<i64>()[at]))
            }
        }
    }
}

/// `ArraySliceFunction`
fn array_slice(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if result.physical_type() == PhysicalType::List {
        return list_slice(args, result);
    }
    let (rows, constant) = rows_of(args);
    let texts = args.column(0).to_unified(rows);
    let (begins, ends) = (
        SliceBound::new(args.column(1), rows),
        SliceBound::new(args.column(2), rows),
    );
    // `BlobSliceOperations`: bytes, not characters
    let is_blob = result.logical_type().id() == LogicalTypeId::Blob;
    result.prepare_flat(rows.max(1));
    result.write_strs(rows, |row, out| {
        let (Some(begin), Some(end)) = (begins.at(row), ends.at(row)) else {
            return false;
        };
        if !texts.is_valid(row) {
            return false;
        }
        let bytes = texts.str_at(row);
        if is_blob || bytes.is_ascii() {
            let (begin, end) = clamp_slice(begin, end, bytes.len() as i64);
            out.extend_from_slice(&bytes[begin as usize..end as usize]);
        } else {
            let (begin, end) = clamp_slice(begin, end, characters(bytes) as i64);
            out.extend_from_slice(character_range(bytes, begin as usize, end as usize));
        }
        true
    });
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// The characters `begin..end` of `bytes`, which are UTF-8.
fn character_range(bytes: &[u8], begin: usize, end: usize) -> &[u8] {
    let mut starts = (0..bytes.len()).filter(|&at| bytes[at] & 0xC0 != 0x80);
    let from = starts.nth(begin).unwrap_or(bytes.len());
    let to = match end - begin {
        0 => from,
        length => starts.nth(length - 1).unwrap_or(bytes.len()),
    };
    &bytes[from..to]
}

fn bind_array_slice(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    if !(3..=4).contains(&children.len()) {
        return Err(no_match("array_slice", &children));
    }
    let stepped = children.len() == 4;
    let mut children = children.into_iter();
    let input = as_list(children.next().expect("checked"));
    let ty = input.return_type.clone();
    if stepped && matches!(ty.id(), LogicalTypeId::Varchar | LogicalTypeId::Blob) {
        return Err(Error::new(
            ErrorKind::NotImplemented,
            "Slice with steps has not been implemented for string types, you can consider rewriting your query as \
             follows:\n SELECT array_to_string((str_split(string, '')[begin:end:step], '');",
        ));
    }
    let return_type = match ty.id() {
        LogicalTypeId::List => ty,
        LogicalTypeId::Varchar => LogicalType::VARCHAR,
        LogicalTypeId::Blob => LogicalType::BLOB,
        LogicalTypeId::SqlNull => return Ok(BoundExpr::constant(Value::sql_null())),
        _ => return Err(binder_error("ARRAY_SLICE can only operate on LISTs and VARCHARs")),
    };
    let mut arguments = vec![input];
    for bound in children {
        // an empty list stands for a bound that was left out (`CheckIfParamIsEmpty`), and
        // another list is a mistake
        if is_list(&bound.return_type) {
            let empty = match &bound.kind {
                BoundExprKind::Constant(value) => matches!(value.data(), ValueData::List(items) if items.is_empty()),
                BoundExprKind::Function { function, children, .. } => {
                    function.name == "list_value" && children.is_empty()
                }
                _ => false,
            };
            if !empty {
                return Err(binder_error("The upper and lower bounds of the slice must be a BIGINT"));
            }
            arguments.push(bound);
        } else {
            // anything else is cast to the BIGINT the bounds are (`ArraySliceResolveTypes`)
            arguments.push(bound.cast_to(&LogicalType::BIGINT, false));
        }
    }
    Ok(bound_function("array_slice", arguments, return_type, array_slice))
}

/// The characters of a string, which is UTF-8 as a VARCHAR is: the bytes that begin one (C++'s `Length`), counted
/// eight at a time.
fn characters(bytes: &[u8]) -> usize {
    let (words, rest) = bytes.as_chunks::<8>();
    // a byte goes on a character when it is not 0b10xx_xxxx: bit 7 clear, or bit 6 set
    let begins = |word: u64| ((!word >> 7) | (word >> 6)) & 0x0101_0101_0101_0101;
    let mut count = 0;
    for word in words {
        count += begins(u64::from_le_bytes(*word)).count_ones() as usize;
    }
    count + rest.iter().filter(|&&byte| byte & 0xC0 != 0x80).count()
}

/// `length` of each string of the one argument, a VARCHAR or BLOB, into the BIGINT `result`, read from the strings
/// as they lie, without a value for each row. False, with nothing done, for an argument of another type.
fn string_lengths(args: &DataChunk, result: &mut Vector, length: impl Fn(&[u8]) -> usize) -> bool {
    if args.column_count() != 1
        || args.column(0).physical_type() != PhysicalType::Varchar
        || result.physical_type() != PhysicalType::Int64
    {
        return false;
    }
    let count = args.len();
    let strings = args.column(0).to_unified(count);
    result.prepare_flat(count.max(1));
    let mut nulls = Vec::new();
    for (row, out) in result.data_mut::<i64>()[..count].iter_mut().enumerate() {
        if strings.is_valid(row) {
            *out = length(strings.str_at(row)) as i64;
        } else {
            nulls.push(row);
        }
    }
    for row in nulls {
        result.set_null(row, true);
    }
    true
}

/// The bytes of each string of the one argument, as [`string_lengths`] gives `length` of them: they are in the strings'
/// headers, so the strings themselves are not read.
fn string_bytes(args: &DataChunk, result: &mut Vector) -> bool {
    use pintaildb_common::types::{PhysicalType, StringT};
    if args.column_count() != 1
        || args.column(0).physical_type() != PhysicalType::Varchar
        || result.physical_type() != PhysicalType::Int64
    {
        return false;
    }
    let count = args.len();
    let format = args.column(0).to_unified(count);
    let strings = format.data::<StringT>();
    result.prepare_flat(count.max(1));
    let lengths = &mut result.data_mut::<i64>()[..count];
    // (a NULL's header is read too: it is of no use, but is there)
    if format.sel.is_identity() {
        for (length, string) in lengths.iter_mut().zip(&strings[..count]) {
            *length = string.len() as i64;
        }
    } else if let Some(indices) = format.sel.indices() {
        for (length, &index) in lengths.iter_mut().zip(&indices[..count]) {
            *length = strings[index as usize].len() as i64;
        }
    } else {
        for (row, length) in lengths.iter_mut().enumerate() {
            *length = strings[format.sel.get(row)].len() as i64;
        }
    }
    if !format.validity.all_valid() {
        for row in (0..count).filter(|&row| !format.is_valid(row)) {
            result.set_null(row, true);
        }
    }
    true
}

fn value_length(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if string_lengths(args, result, characters) {
        return Ok(());
    }
    let count = args.len();
    if let [lists] = args.columns()
        && lists.physical_type() == PhysicalType::List
        && result.physical_type() == PhysicalType::Int64
    {
        // from the entries: the values are not looked at
        result.prepare_flat(count.max(1));
        let lists = lists.to_unified(count);
        let entries = lists.data::<ListEntry>();
        for row in 0..count {
            if lists.is_valid(row) {
                result.data_mut::<i64>()[row] = entries[lists.sel.get(row)].length as i64;
            } else {
                result.set_null(row, true);
            }
        }
        return Ok(());
    }
    if let [arrays] = args.columns()
        && let Some(size) = arrays.logical_type().array_size()
        && result.physical_type() == PhysicalType::Int64
    {
        // the length is the type's, for each row that is not NULL
        result.prepare_flat(count.max(1));
        result.data_mut::<i64>()[..count].fill(size.into());
        let arrays = arrays.to_unified(count);
        if !arrays.validity.all_valid() {
            result.validity_mut().set_range(0, count, |row| arrays.is_valid(row));
        }
        return Ok(());
    }
    strict_rows(args, result, |row| {
        Ok(Value::bigint(match row[0].data() {
            ValueData::List(items) => items.len() as i64,
            ValueData::Bytes(_) => text_of(&row[0]).chars().count() as i64,
            _ => 0,
        }))
    })
}

/// `LengthPropagateStats`: `function`, if it is `length` of a VARCHAR, for strings that are all ASCII: it gives their
/// bytes ([`strlen`]), which their headers hold, in place of counting characters. Its name and types stay, and so does
/// what EXPLAIN shows. `None` of any other function.
pub(crate) fn length_of_ascii(function: &ScalarFunction) -> Option<ScalarFunction> {
    let of_varchar = matches!(function.arguments.as_slice(), [argument] if argument.id() == LogicalTypeId::Varchar);
    (of_varchar && function.bound.is_none() && std::ptr::fn_addr_eq(function.function, value_length as ScalarCallback))
        .then(|| {
            let mut ascii = function.clone();
            ascii.function = strlen;
            ascii
        })
}

/// Whether `function` is what [`length_of_ascii`] gives.
pub(crate) fn is_length_of_ascii(function: &ScalarFunction) -> bool {
    matches!(
        function.name.as_str(),
        "length" | "len" | "array_length" | "char_length" | "character_length"
    ) && std::ptr::fn_addr_eq(function.function, strlen as ScalarCallback)
}

/// The rows of `columns` that a function reading them by row has to work out: one where they are all constants, whose
/// result is one too.
fn rows_of(args: &DataChunk) -> (usize, bool) {
    let constant = args.columns().iter().all(|c| c.vector_type() == VectorType::Constant);
    (if constant { 1 } else { args.len() }, constant)
}

/// `ConcatFunction`: the texts of the arguments one after another, a NULL as none.
fn concat(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let (rows, constant) = rows_of(args);
    let mut texts = Vec::with_capacity(args.column_count());
    for column in args.columns() {
        if column.logical_type().id() == LogicalTypeId::Varchar {
            texts.push(column.to_unified(rows));
        } else {
            let mut text = Vector::new(LogicalType::VARCHAR, rows.max(1));
            cast_vector(column, &mut text, rows, CastMode::Strict)?;
            texts.push(text.to_unified(rows));
        }
    }
    result.prepare_flat(rows.max(1));
    result.write_strs(rows, |row, out| {
        for text in &texts {
            if text.is_valid(row) {
                out.extend_from_slice(text.str_at(row));
            }
        }
        true
    });
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// `error`: fails with the given message.
fn error_function(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        Err(Error::new(ErrorKind::InvalidInput, row[0].try_to_string()?))
    })
}

/// `ConcatWSFunction`: the texts of the arguments after the first, and those in its lists, with the first between them;
/// NULLs are left out, and only a NULL separator makes a NULL.
fn concat_ws(args: &DataChunk, result: &mut Vector) -> Result<()> {
    enum Part {
        Text(UnifiedFormat),
        /// the lists of VARCHAR and their elements
        Lists(UnifiedFormat, UnifiedFormat),
    }
    let (rows, constant) = rows_of(args);
    let separators = args.column(0).to_unified(rows);
    let parts: Vec<Part> = args.columns()[1..]
        .iter()
        .map(|column| {
            if column.logical_type().id() != LogicalTypeId::List {
                return Part::Text(column.to_unified(rows));
            }
            let mut lists = column.clone();
            lists.flatten(rows);
            let elements = lists.list_child().to_unified(lists.list_size());
            Part::Lists(lists.to_unified(rows), elements)
        })
        .collect();
    result.prepare_flat(rows.max(1));
    result.write_strs(rows, |row, out| {
        if !separators.is_valid(row) {
            return false;
        }
        let separator = separators.str_at(row);
        let mut first = true;
        let mut add = |text: &[u8]| {
            if !std::mem::take(&mut first) {
                out.extend_from_slice(separator);
            }
            out.extend_from_slice(text);
        };
        for part in &parts {
            match part {
                Part::Text(texts) if texts.is_valid(row) => add(texts.str_at(row)),
                Part::Lists(lists, elements) if lists.is_valid(row) => {
                    let list = lists.data::<ListEntry>()[lists.sel.get(row)];
                    for element in list.offset as usize..(list.offset + list.length) as usize {
                        if elements.is_valid(element) {
                            add(elements.str_at(element));
                        }
                    }
                }
                _ => {}
            }
        }
        true
    });
    if constant {
        result.set_constant();
    }
    Ok(())
}

/// `ListConcatFunction`: `list_concat` skips NULLs.
fn list_concat(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    row_wise(args, result, |row| {
        Value::new(
            ty.clone(),
            ValueData::List(row.iter().flat_map(|v| items_of(v).to_vec()).collect()),
        )
    })
}

fn array_to_string(args: &DataChunk, result: &mut Vector) -> Result<()> {
    row_wise(args, result, |row| {
        if row[0].is_null() {
            return Ok(Value::null(LogicalType::VARCHAR));
        }
        // `string_agg` with a NULL separator joins with a comma
        let separator = if row[1].is_null() {
            ",".to_string()
        } else {
            text_of(&row[1])
        };
        let parts = items_of(&row[0])
            .iter()
            .filter(|v| !v.is_null())
            .map(Value::try_to_string)
            .collect::<Result<Vec<_>>>()?;
        Ok(Value::varchar(parts.join(&separator)))
    })
}

fn list_sort(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let child = ty.child_type().expect("a child type").clone();
    strict_rows(args, result, |row| {
        let option = |index: usize, default: &str| row.get(index).map_or(default.to_string(), text_of).to_uppercase();
        let modifiers = OrderModifiers {
            // `EnumUtil::FromString`: both spellings of each
            order: if matches!(option(1, "ASC").as_str(), "DESC" | "DESCENDING") {
                OrderType::Descending
            } else {
                OrderType::Ascending
            },
            nulls: if matches!(option(2, "NULLS FIRST").as_str(), "NULLS LAST" | "NULLS_LAST") {
                NullOrder::NullsLast
            } else {
                NullOrder::NullsFirst
            },
        };
        let items = items_of(&row[0]);
        // the collated elements the binder gives, which the elements sort by
        let (key_items, key_type) = match row.get(3) {
            Some(keys) => (
                items_of(keys),
                keys.logical_type().child_type().cloned().unwrap_or(child.clone()),
            ),
            None => (items, child.clone()),
        };
        let mut column = Vector::new(key_type, key_items.len().max(1));
        for (i, item) in key_items.iter().enumerate() {
            column.set_value(i, item)?;
        }
        let keys = create_sort_keys(&[(&column, modifiers)], key_items.len())?;
        let mut order: Vec<usize> = (0..items.len()).collect();
        order.sort_by(|a, b| keys[*a].cmp(&keys[*b]));
        Value::new(
            ty.clone(),
            ValueData::List(order.into_iter().map(|i| items[i].clone()).collect()),
        )
    })
}

fn map_part(entry: &Value, index: usize) -> Value {
    match entry.data() {
        ValueData::Struct(fields) => fields[index].clone(),
        _ => unreachable!("a map entry is a STRUCT"),
    }
}

fn map_keys(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let keys = items_of(&row[0]).iter().map(|e| map_part(e, 0)).collect();
        Value::new(ty.clone(), ValueData::List(keys))
    })
}

fn map_values(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let values = items_of(&row[0]).iter().map(|e| map_part(e, 1)).collect();
        Value::new(ty.clone(), ValueData::List(values))
    })
}

fn map_entries(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        Value::new(ty.clone(), ValueData::List(items_of(&row[0]).to_vec()))
    })
}

fn map_from_entries(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    let entry = ty.child_type().expect("an entry type").clone();
    strict_rows(args, result, |row| {
        let mut entries: Vec<Value> = Vec::with_capacity(items_of(&row[0]).len());
        for item in items_of(&row[0]) {
            if item.is_null() {
                return Err(invalid_input("Map keys can not be NULL."));
            }
            let ValueData::Struct(fields) = item.data() else {
                unreachable!("cast to the entry type");
            };
            if fields[0].is_null() {
                return Err(invalid_input("Map keys can not be NULL."));
            }
            if entries.iter().any(|e| map_part(e, 0) == fields[0]) {
                return Err(invalid_input("Map keys must be unique."));
            }
            entries.push(Value::new(entry.clone(), ValueData::Struct(fields.clone()))?);
        }
        Value::new(ty.clone(), ValueData::List(entries))
    })
}

/// The NULL a map function gives for an untyped NULL.
fn null_map_argument(children: &[BoundExpr]) -> bool {
    matches!(children, [child] if child.return_type.id() == LogicalTypeId::SqlNull)
}

fn map_type_of(child: &BoundExpr, name: &str) -> Result<(LogicalType, LogicalType)> {
    if child.return_type.id() != LogicalTypeId::Map {
        return Err(no_match(name, std::slice::from_ref(child)));
    }
    let fields = child.return_type.child_type().expect("an entry type").struct_children();
    Ok((fields[0].1.clone(), fields[1].1.clone()))
}

fn bind_map_from_entries(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let [input] = children.as_slice() else {
        return Err(no_match("map_from_entries", &children));
    };
    let entry = input.return_type.child_type().filter(|_| is_list(&input.return_type));
    let fields = entry.map(LogicalType::struct_children).unwrap_or(&[]);
    let [(_, key), (_, value)] = fields else {
        return Err(binder_error(
            "The provided argument is not a list of key-value pairs: expected STRUCT(key, value)[]",
        ));
    };
    let map = LogicalType::map(key.clone(), value.clone());
    let input = as_list(children.into_iter().next().expect("one child"));
    Ok(bound_function("map_from_entries", vec![input], map, map_from_entries))
}

fn hash_function(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let count = args.len();
    let mut hashes = hash_vector(args.column(0), count)?;
    for column in &args.columns()[1..] {
        combine_hash(&mut hashes, column, count)?;
    }
    *result = hashes;
    Ok(())
}

/// `DConstants::MAX_VECTOR_SIZE`: the most rows a vector can grow to (`VectorBuffer::GetReserveSize`).
const MAX_VECTOR_SIZE: u64 = 1 << 37;

/// `RepeatListFunction`.
fn repeat_list(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    // the entries of the result's child so far (`ListVector::GetListSize`)
    let child_size = std::cell::Cell::new(0u64);
    strict_rows(args, result, |row| {
        let items = items_of(&row[0]);
        let times = row[1].as_i128().unwrap_or(0);
        let times = if times <= 0 || items.is_empty() {
            0
        } else {
            times as u64
        };
        let length = items.len() as u64;
        let total = length.checked_mul(times).ok_or_else(|| {
            Error::new(
                ErrorKind::OutOfRange,
                format!("Cannot create a list of size: '{length}' * '{times}', the result is too large"),
            )
        })?;
        // `ListVector::Reserve`
        let required = child_size.get().saturating_add(total);
        if required > MAX_VECTOR_SIZE {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                format!(
                    "Cannot resize vector to {required} rows: maximum allowed vector size is {}",
                    crate::execution::temporary::format_bytes(MAX_VECTOR_SIZE)
                ),
            ));
        }
        child_size.set(required);
        let (items, times) = (items, times as usize);
        let mut out = Vec::with_capacity(items.len() * times);
        for _ in 0..times {
            out.extend_from_slice(items);
        }
        Value::new(ty.clone(), ValueData::List(out))
    })
}

fn chr(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let code = row[0].as_i128().expect("an INTEGER");
        let character = u32::try_from(code).ok().and_then(char::from_u32);
        let character =
            character.ok_or_else(|| Error::new(ErrorKind::InvalidInput, format!("Invalid UTF8 Codepoint {code}")))?;
        Ok(Value::varchar(character.to_string()))
    })
}

/// The longest text [`contains`] searches byte by byte.
const SHORT_TEXT: usize = 32;

/// Whether `needle` is in `text`: at each place that has its first byte, whether the rest follows.
/// Texts up to this long are searched in one 128-bit word.
const WORD: usize = 16;

/// Each byte of a word.
const ONES: u128 = u128::from_le_bytes([0x01; WORD]);

/// A byte of a needle in every byte of a word.
fn probe(byte: u8) -> u128 {
    u128::from(byte) * ONES
}

/// Whether the needle whose bytes are `probes` ([`probe`]) is in the text that is `word` (zero past its bytes) at one
/// of its first `starts` places: each byte of the needle compared with all of the word's at once, and the places
/// where every byte of the needle is (byte `k` of it `k` bytes on) are where it is.
#[inline]
fn in_word(word: u128, probes: impl IntoIterator<Item = u128>, starts: usize) -> bool {
    const LOW: u128 = u128::from_le_bytes([0x7f; WORD]);
    let mut found = !0u128;
    for (k, probe) in probes.into_iter().enumerate() {
        let differ = word ^ probe;
        // the top bit of each byte that is 0, and of no other: the low 7 bits added to 0x7f carry into it unless
        // they are 0, and the byte's own top bit stands for itself
        let equal = !(((differ & LOW) + LOW) | differ | LOW);
        found &= equal >> (8 * k);
    }
    let places = if starts >= WORD {
        !0
    } else {
        (1u128 << (8 * starts)) - 1
    };
    found & places != 0
}

/// Whether `needle` (not empty, no longer than `text`) is in `text` (at most [`WORD`] bytes) at one of its first
/// `starts` places.
fn contains_in_word(text: &[u8], needle: &[u8], starts: usize) -> bool {
    let mut bytes = [0u8; WORD];
    bytes[..text.len()].copy_from_slice(text);
    in_word(
        u128::from_le_bytes(bytes),
        needle.iter().map(|&byte| probe(byte)),
        starts,
    )
}

/// `contains` of strings and a constant needle of 1 to 12 bytes: a text that is inlined is searched in the words it
/// lies in ([`in_word`]), a longer one with a search set up once. False, with nothing done, for other arguments.
fn contains_constant(args: &DataChunk, result: &mut Vector) -> bool {
    use pintaildb_common::types::StringT;
    use pintaildb_common::vector::VectorType;
    if args.column_count() != 2 {
        return false;
    }
    let (texts, needles) = (args.column(0), args.column(1));
    if texts.physical_type() != PhysicalType::Varchar
        || needles.physical_type() != PhysicalType::Varchar
        || needles.vector_type() != VectorType::Constant
    {
        return false;
    }
    let count = args.len();
    let needle = match needles.str_at(0) {
        Some(needle) if (1..=StringT::INLINE_LENGTH).contains(&needle.len()) => needle.to_vec(),
        _ => return false,
    };
    let finder = memchr::memmem::Finder::new(&needle);
    let texts = texts.to_unified(count);
    result.prepare_flat(count.max(1));
    let out = &mut result.data_mut::<bool>()[..count];
    let nulls = match needle.len() {
        1 => search_words::<1>(&texts, &needle, &finder, out),
        2 => search_words::<2>(&texts, &needle, &finder, out),
        3 => search_words::<3>(&texts, &needle, &finder, out),
        4 => search_words::<4>(&texts, &needle, &finder, out),
        _ => search_words::<0>(&texts, &needle, &finder, out),
    };
    for row in nulls {
        result.set_null(row, true);
    }
    true
}

/// [`contains_constant`] of the rows of `texts` into `out`, a needle of `N` bytes (0: of its own length) searched in
/// the words of inlined texts with its probes unrolled, a longer text with `finder`; the NULL rows.
fn search_words<const N: usize>(
    texts: &UnifiedFormat,
    needle: &[u8],
    finder: &memchr::memmem::Finder,
    out: &mut [bool],
) -> Vec<usize> {
    use pintaildb_common::types::StringT;
    let probes: Vec<u128> = needle.iter().map(|&byte| probe(byte)).collect();
    let strings = texts.data::<StringT>();
    let mut nulls = Vec::new();
    // the bytes past an inlined text are 0: a needle without one can't be found among them, so where it is found
    // is in the text, of whatever length. Of a needle of `N` bytes, the rows that are all valid go through a loop
    // of nothing but the inlined texts, and the longer ones are searched after
    let fixed = <[u8; N]>::try_from(needle)
        .ok()
        .and_then(pintaildb_common::types::InlinedNeedle::new);
    if let Some(fixed) = fixed
        && texts.validity.all_valid()
    {
        // no call in the loop, which would leave the needle's registers to be saved around it: a row of a longer
        // string is only noted, and searched after
        let mut long = false;
        let mut search = |index: usize, out: &mut bool| {
            *out = match fixed.find(&strings[index]) {
                Some(found) => found,
                None => {
                    long = true;
                    false
                }
            };
        };
        match texts.sel.indices() {
            Some(indices) => {
                for (out, &index) in out.iter_mut().zip(indices) {
                    search(index as usize, out);
                }
            }
            None => {
                for (row, out) in out.iter_mut().enumerate() {
                    search(texts.sel.get(row), out);
                }
            }
        }
        if long {
            for (row, out) in out.iter_mut().enumerate() {
                if !strings[texts.sel.get(row)].is_inlined() {
                    *out = finder.find(texts.str_at(row)).is_some();
                }
            }
        }
        return nulls;
    }
    for (row, out) in out.iter_mut().enumerate() {
        let index = texts.sel.get(row);
        if !texts.validity.is_valid(index) {
            nulls.push(row);
            continue;
        }
        let text = &strings[index];
        *out = match text.inlined_words() {
            Some((low, high)) => {
                let starts = text.len().wrapping_sub(needle.len()).wrapping_add(1);
                text.len() >= needle.len()
                    && in_word(
                        u128::from(low) | (u128::from(high) << 64),
                        probes.iter().copied(),
                        starts,
                    )
            }
            None => finder.find(texts.str_at(row)).is_some(),
        };
    }
    nulls
}

fn contains_short(text: &[u8], needle: &[u8]) -> bool {
    let Some((&first, rest)) = needle.split_first() else {
        return true;
    };
    let Some(last) = text.len().checked_sub(needle.len()) else {
        return false;
    };
    if text.len() <= WORD {
        return contains_in_word(text, needle, last + 1);
    }
    (0..=last).any(|at| text[at] == first && text[at + 1..].iter().zip(rest).all(|(a, b)| a == b))
}

pub(super) fn contains(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if contains_constant(args, result) {
        return Ok(());
    }
    // the needle is nearly always a constant: its search is set up once
    let finder: std::cell::RefCell<Option<memchr::memmem::Finder<'static>>> = std::cell::RefCell::new(None);
    let found = |text: &[u8], needle: &[u8]| {
        // a short text is searched as it lies: setting up a search costs more than it saves
        if text.len() <= SHORT_TEXT {
            return contains_short(text, needle);
        }
        let mut finder = finder.borrow_mut();
        if finder.as_ref().is_none_or(|finder| finder.needle() != needle) {
            *finder = Some(memchr::memmem::Finder::new(needle).into_owned());
        }
        finder.as_ref().expect("set above").find(text).is_some()
    };
    if super::strings::string_predicate(args, result, found) {
        return Ok(());
    }
    strict_rows(args, result, |row| {
        Ok(Value::boolean(
            row[0].try_to_string()?.contains(&row[1].try_to_string()?),
        ))
    })
}

/// What a pad can ask for (`NumericLimits<int32_t>::Maximum` in characters, 4 bytes each, fits
/// a string).
const MAX_PAD_LENGTH: i128 = (u32::MAX / 4) as i128;

/// `PadFunction`: `text` cut or filled up to `length` characters.
fn pad(row: &[Value], left: bool) -> Result<Value> {
    let text: Vec<char> = row[0].try_to_string()?.chars().collect();
    let length = row[1].as_i128().expect("an INTEGER");
    if length > MAX_PAD_LENGTH {
        return Err(Error::new(
            ErrorKind::OutOfRange,
            format!(
                "Cannot create a string of size: '{length}' in PAD, the maximum supported string size is: \
                 '{MAX_PAD_LENGTH}'"
            ),
        ));
    }
    let length = length.max(0) as usize;
    if length <= text.len() {
        return Ok(Value::varchar(text[..length].iter().collect::<String>()));
    }
    let fill: Vec<char> = row[2].try_to_string()?.chars().collect();
    if fill.is_empty() {
        return Err(Error::new(
            ErrorKind::InvalidInput,
            if left {
                "Insufficient padding in LPAD."
            } else {
                "Insufficient padding in RPAD."
            },
        ));
    }
    let padding = fill.iter().cycle().take(length - text.len());
    Ok(Value::varchar(if left {
        padding.chain(text.iter()).collect::<String>()
    } else {
        text.iter().chain(padding).collect::<String>()
    }))
}

fn lpad(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| pad(row, true))
}

fn rpad(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| pad(row, false))
}

/// `LeastGreatestFunction`: NULLs don't count, unless there is nothing else.
fn extreme(args: &DataChunk, result: &mut Vector, greatest: bool) -> Result<()> {
    let modifiers = OrderModifiers::new(OrderType::Ascending, NullOrder::NullsLast);
    let keys = args
        .columns()
        .iter()
        .map(|column| create_sort_keys(&[(column, modifiers)], args.len()))
        .collect::<Result<Vec<_>>>()?;
    for row in 0..args.len() {
        let mut best: Option<usize> = None;
        for (column, column_keys) in keys.iter().enumerate() {
            if args.column(column).get_value(row).is_null() {
                continue;
            }
            let wins = best.is_none_or(|current| {
                let (key, other) = (&column_keys[row], &keys[current][row]);
                if greatest { key > other } else { key < other }
            });
            if wins {
                best = Some(column);
            }
        }
        let value = match best {
            Some(column) => args.column(column).get_value(row),
            None => Value::null(result.logical_type().clone()),
        };
        result.set_value(row, &value)?;
    }
    Ok(())
}

fn greatest(args: &DataChunk, result: &mut Vector) -> Result<()> {
    extreme(args, result, true)
}

fn least(args: &DataChunk, result: &mut Vector) -> Result<()> {
    extreme(args, result, false)
}

fn signbit(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let ValueData::Double(value) = row[0].data() else {
            unreachable!("cast to DOUBLE");
        };
        Ok(Value::boolean(value.is_sign_negative()))
    })
}

/// The state of `random`, shared by the connections. C++ has one per connection; a test that
/// relies on the numbers of a seed needs its pcg32, which isn't ported. 0 until it is first used (or `setseed`):
/// then it starts from the clock and the process, so `uuid()` differs from one run of a program to the next, as
/// C++'s `RandomEngine` seeded from `std::random_device` does.
static RANDOM_STATE: Mutex<u64> = Mutex::new(0);

/// A seed that differs between processes and runs; never 0, where xorshift would stay.
fn entropy_seed() -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos() as u64);
    // splitmix64 of both, so close clocks give far-apart seeds
    let mut z = nanos ^ u64::from(pintaildb_common::platform::process_id()).rotate_left(32);
    z = z.wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    (z ^ (z >> 31)) | 1
}

/// The text of a random UUID (version 4), for `{uuid}` in the names of the files a COPY writes.
pub(crate) fn random_uuid_text() -> String {
    let bits = (u128::from(next_random()) << 64) | u128::from(next_random());
    let bits = bits & !(0xF000_u128 << 64) | (0x4000_u128 << 64);
    let bits = bits & !(0xC000_u128 << 48) | (0x8000_u128 << 48);
    let hex = format!("{bits:032x}");
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

fn next_random() -> u64 {
    // xorshift64*
    let mut state = RANDOM_STATE.lock();
    if *state == 0 {
        *state = entropy_seed();
    }
    *state ^= *state >> 12;
    *state ^= *state << 25;
    *state ^= *state >> 27;
    state.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

fn random(args: &DataChunk, result: &mut Vector) -> Result<()> {
    for row in 0..args.len() {
        let value = (next_random() >> 11) as f64 / (1u64 << 53) as f64;
        result.set_value(row, &Value::double(value))?;
    }
    Ok(())
}

/// `SleepFunction`, which doesn't care for NULL.
fn sleep_ms(args: &DataChunk, result: &mut Vector) -> Result<()> {
    for row in 0..args.len() {
        let value = args.column(0).get_value(row);
        if let Some(time) = value.as_i128() {
            std::thread::sleep(std::time::Duration::from_millis(
                time.clamp(0, i128::from(u64::MAX)) as u64
            ));
        }
        result.set_value(row, &Value::sql_null())?;
    }
    Ok(())
}

fn setseed(args: &DataChunk, result: &mut Vector) -> Result<()> {
    for row in 0..args.len() {
        let value = args.column(0).get_value(row);
        let ValueData::Double(seed) = value.data() else {
            continue;
        };
        if !(-1.0..=1.0).contains(seed) {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                "SETSEED accepts seed values between -1.0 and 1.0, inclusive",
            ));
        }
        // xorshift never leaves zero
        *RANDOM_STATE.lock() = seed.to_bits() | 1;
        // `SetSeedFunction`: the seed in [-1, 1] spread over the 32 bit integers
        let half_max = f64::from(u32::MAX / 2);
        crate::execution::random_engine::client_set_seed(((seed + 1.0) * half_max) as u32 as u64);
    }
    *result = Vector::constant_null(LogicalType::SQLNULL);
    Ok(())
}

fn uuid(args: &DataChunk, result: &mut Vector) -> Result<()> {
    for row in 0..args.len() {
        let high = u128::from(next_random());
        let bits = (high << 64 | u128::from(next_random())) as i128;
        // version 4, variant 1
        let bits = bits & !(0xF000_i128 << 64) | (0x4000_i128 << 64);
        let bits = bits & !(0xC000_i128 << 48) | (0x8000_i128 << 48);
        result.set_value(row, &Value::uuid(bits))?;
    }
    Ok(())
}

/// `UUIDv7::GenerateRandomUUID`: a 48 bit big-endian Unix timestamp in milliseconds, then random
/// bits, with the version and the variant set.
fn uuid_v7(args: &DataChunk, result: &mut Vector) -> Result<()> {
    for row in 0..args.len() {
        // the top bit is flipped, so that the values sort as their bytes
        let stored = (u128::from_be_bytes(uuid_v7_bytes()) ^ (1 << 127)) as i128;
        result.set_value(row, &Value::uuid(stored))?;
    }
    Ok(())
}

/// The bytes of a new UUID of version 7.
fn uuid_v7_bytes() -> [u8; 16] {
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_millis() as u64);
    let mut bytes = [0u8; 16];
    bytes[..6].copy_from_slice(&millis.to_be_bytes()[2..]);
    let random = [next_random() >> 32, next_random() >> 32, next_random() >> 32].map(|r| r as u32);
    bytes[6..10].copy_from_slice(&random[0].to_be_bytes());
    bytes[10..14].copy_from_slice(&random[1].to_be_bytes());
    bytes[14..16].copy_from_slice(&random[2].to_be_bytes()[..2]);
    bytes[6] = (bytes[6] & 0x0f) | (7 << 4);
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    bytes
}

/// The text of a new UUID of version 7, for `{uuidv7}` in the names of the files a COPY writes.
pub(crate) fn uuid_v7_text() -> String {
    let hex = format!("{:032x}", u128::from_be_bytes(uuid_v7_bytes()));
    format!(
        "{}-{}-{}-{}-{}",
        &hex[..8],
        &hex[8..12],
        &hex[12..16],
        &hex[16..20],
        &hex[20..]
    )
}

/// `ArrayLengthBinaryFunction`: the size of a dimension of an ARRAY, which the third argument
/// lists (`ArrayLengthBinaryFunctionData`).
fn array_length_of_dimension(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let ValueData::List(dimensions) = row[2].data() else {
            unreachable!("the dimensions")
        };
        let dimension = row[1].as_i128().expect("a BIGINT");
        let max = dimensions.len() as i128;
        if dimension < 1 || dimension > max {
            return Err(Error::new(
                ErrorKind::OutOfRange,
                format!("array_length dimension '{dimension}' out of range (min: '1', max: '{max}')"),
            ));
        }
        Ok(dimensions[(dimension - 1) as usize].clone())
    })
}

fn list_length_of_dimension(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        if row[1].as_i128() != Some(1) {
            return Err(Error::new(
                ErrorKind::NotImplemented,
                "array_length for lists with dimensions other than 1 not implemented",
            ));
        }
        match row[0].data() {
            ValueData::List(items) => Ok(Value::bigint(items.len() as i64)),
            _ => Ok(Value::null(LogicalType::BIGINT)),
        }
    })
}

/// `ListRangeFunction`: the numbers a `range` of the same arguments gives as rows.
fn range_list(args: &DataChunk, result: &mut Vector, generate_series: bool) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let values: Vec<i128> = row.iter().filter_map(Value::as_i128).collect();
        // `ListLength`: a step of 0 is no values (the table function refuses it)
        if values.get(2) == Some(&0) {
            return Value::new(ty.clone(), ValueData::List(Vec::new()));
        }
        let (start, count, increment) = range_parameters(&values, generate_series)?;
        if count >= 1 << 32 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                "Lists larger than 2^32 elements are not supported",
            ));
        }
        let items = (0..i128::from(count))
            .map(|i| Value::bigint((start + i * increment) as i64))
            .collect();
        Value::new(ty.clone(), ValueData::List(items))
    })
}

fn list_range(args: &DataChunk, result: &mut Vector) -> Result<()> {
    range_list(args, result, false)
}

fn list_generate_series(args: &DataChunk, result: &mut Vector) -> Result<()> {
    range_list(args, result, true)
}

/// Whether `name` is the `unnest` of a select list.
/// `IsUnnestFunction`: UNNEST, or UNLIST.
pub fn is_unnest(name: &str) -> bool {
    name.eq_ignore_ascii_case("unnest") || name.eq_ignore_ascii_case("unlist")
}

/// Whether `expr` is an unnest the select node has yet to take out of its expressions.
pub fn is_unnest_call(expr: &BoundExpr) -> bool {
    matches!(&expr.kind, BoundExprKind::Function { function, .. } if function.name == "unnest")
}

fn unnest_outside_of_select(_: &DataChunk, _: &mut Vector) -> Result<()> {
    Err(binder_error("UNNEST not supported here"))
}

/// `BindUnnest`: the select node turns this into a `LogicalUnnest`.
pub fn bind_unnest(children: Vec<BoundExpr>) -> Result<BoundExpr> {
    let [child] = children.as_slice() else {
        return Err(binder_error(if children.is_empty() {
            "UNNEST() requires at least one argument"
        } else {
            "UNNEST() requires a single argument"
        }));
    };
    let element = match child.return_type.id() {
        LogicalTypeId::List | LogicalTypeId::Array => child.return_type.child_type().expect("a child type").clone(),
        LogicalTypeId::SqlNull => LogicalType::SQLNULL,
        LogicalTypeId::Struct | LogicalTypeId::Tuple => {
            return Err(binder_error(
                "UNNEST() on a struct column can only be applied as the root element of a SELECT expression",
            ));
        }
        _ => {
            return Err(binder_error(format!(
                "UNNEST() can only be applied to lists, structs and NULL, not {}",
                child.return_type
            )));
        }
    };
    Ok(bound_function("unnest", children, element, unnest_outside_of_select))
}

/// Whether [`bind_generic_function`] binds the function `name`.
pub fn is_generic_function(name: &str) -> bool {
    is_date_function(name)
        || is_list_function(name)
        || matches!(
            name.to_ascii_lowercase().as_str(),
            "array_slice"
                | "list_slice"
                | "len"
                | "char_length"
                | "character_length"
                | "array_length"
                | "cardinality"
                | "concat"
                | "concat_ws"
                | "list_concat"
                | "list_append"
                | "array_append"
                | "array_push_back"
                | "list_prepend"
                | "array_prepend"
                | "array_push_front"
                | "array_concat"
                | "list_cat"
                | "array_cat"
                | "array_to_string"
                | "list_sort"
                | "array_sort"
                | "map_keys"
                | "map_values"
                | "map_entries"
                | "map_from_entries"
                | "hash"
                | "repeat"
                | "range"
                | "generate_series"
                | "length"
                | "chr"
                | "contains"
                | "lpad"
                | "rpad"
                | "greatest"
                | "least"
                | "signbit"
                | "random"
                | "sleep_ms"
                | "setseed"
                | "uuid"
                | "gen_random_uuid"
                | "uuidv4"
                | "uuidv7"
                | "printf"
                | "format"
        )
}

/// Binds a function of [`is_generic_function`].
/// `ResolveListConcatTypes`: a value that is not a list among lists.
fn concatenate_error(children: &[BoundExpr]) -> Error {
    let mut types = String::new();
    for (i, c) in children.iter().enumerate() {
        if i > 0 {
            types += if i + 1 == children.len() { " and " } else { ", " };
        }
        types += &c.return_type.to_string();
    }
    binder_error(format!(
        "Cannot concatenate types {types} - an explicit cast is required"
    ))
}

pub fn bind_generic_function(name: &str, children: Vec<BoundExpr>) -> Result<BoundExpr> {
    if is_date_function(name) {
        return bind_date_function(name, children);
    }
    if is_list_function(name) {
        return bind_list_function(name, children);
    }
    let lower = name.to_ascii_lowercase();
    if lower.starts_with("map_") && null_map_argument(&children)
        || lower == "cardinality" && null_map_argument(&children)
    {
        // a NULL is a `MAP("NULL", "NULL")`: the functions fold to a NULL of their return type
        let ty = match lower.as_str() {
            "map_keys" | "map_values" => LogicalType::list(LogicalType::SQLNULL),
            "map_entries" => LogicalType::list(LogicalType::struct_type(vec![
                ("key".to_string(), LogicalType::SQLNULL),
                ("value".to_string(), LogicalType::SQLNULL),
            ])),
            _ => LogicalType::SQLNULL,
        };
        return Ok(BoundExpr::constant(Value::null(ty)));
    }
    let single = |children: &[BoundExpr]| match children {
        [child] => Ok(child.clone()),
        other => Err(no_match(&lower, other)),
    };
    match lower.as_str() {
        "array_slice" | "list_slice" => bind_array_slice(children),
        // `ListLengthBinaryFunction`: the length of a list, of its only dimension
        "array_length"
            if children.len() == 2
                && matches!(
                    children[0].return_type.id(),
                    LogicalTypeId::List | LogicalTypeId::SqlNull
                ) =>
        {
            let args = vec![
                children[0].clone(),
                children[1].clone().cast_to(&LogicalType::BIGINT, false),
            ];
            Ok(bound_function(
                &lower,
                args,
                LogicalType::BIGINT,
                list_length_of_dimension,
            ))
        }
        "array_length" if children.len() == 2 && children[0].return_type.id() == LogicalTypeId::Array => {
            // `ArrayOrListLengthBinaryBind`: the dimensions of an ARRAY are its type's
            let mut dimensions = Vec::new();
            let mut ty = children[0].return_type.clone();
            while ty.id() == LogicalTypeId::Array {
                dimensions.push(Value::bigint(ty.array_size().unwrap_or(0) as i64));
                ty = ty.child_type().expect("a child").clone();
            }
            let dimensions = Value::new(LogicalType::list(LogicalType::BIGINT), ValueData::List(dimensions))?;
            let args = vec![
                children[0].clone(),
                children[1].clone().cast_to(&LogicalType::BIGINT, false),
                BoundExpr::constant(dimensions),
            ];
            Ok(bound_function(
                &lower,
                args,
                LogicalType::BIGINT,
                array_length_of_dimension,
            ))
        }
        "len" | "array_length" | "length" | "char_length" | "character_length" => {
            // an ARRAY is not read as a LIST: its length is in its type
            let child = single(&children)?;
            let id = child.return_type.id();
            if id == LogicalTypeId::Bit && lower == "length" {
                return Ok(bound_function(&lower, vec![child], LogicalType::BIGINT, bit_length));
            }
            if !matches!(
                id,
                LogicalTypeId::List | LogicalTypeId::Array | LogicalTypeId::Varchar | LogicalTypeId::SqlNull
            ) {
                return Err(no_match(&lower, &children));
            }
            Ok(bound_function(&lower, vec![child], LogicalType::BIGINT, value_length))
        }
        // `CardinalityBind`: the entries of a MAP or LIST, and an ARRAY read as a list
        "cardinality" => {
            if children.len() != 1 {
                return Err(binder_error("Cardinality must have exactly one arguments"));
            }
            let child = children[0].clone();
            let child = match child.return_type.id() {
                LogicalTypeId::Map | LogicalTypeId::List => child,
                LogicalTypeId::Array => as_list(child),
                _ => return Err(binder_error("Cardinality can only operate on MAPs, LISTs and ARRAYs")),
            };
            Ok(bound_function(&lower, vec![child], LogicalType::UBIGINT, cardinality))
        }
        "concat" => {
            if children.is_empty() {
                return Err(no_match(&lower, &children));
            }
            if children.iter().any(|c| is_list(&c.return_type)) {
                // `ResolveListConcatTypes`: every argument is a list, or NULL
                if children
                    .iter()
                    .any(|c| !is_list(&c.return_type) && c.return_type.id() != LogicalTypeId::SqlNull)
                {
                    return Err(concatenate_error(&children));
                }
                return bind_generic_function("list_concat", children);
            }
            // blob concat is only supported for the concat operator
            Ok(bound_function("concat", children, LogicalType::VARCHAR, concat))
        }
        "concat_ws" => {
            if children.len() < 2 {
                return Err(binder_error("concat_ws requires at least two arguments"));
            }
            let mut children = children;
            let separator = children.remove(0).cast_to(&LogicalType::VARCHAR, false);
            children.insert(0, separator);
            for child in &mut children[1..] {
                if child.return_type.id() == LogicalTypeId::List {
                    if child
                        .return_type
                        .child_type()
                        .is_some_and(|c| c.id() == LogicalTypeId::List)
                    {
                        return Err(binder_error("concat_ws() does not support nested lists"));
                    }
                    *child = child.clone().cast_to(&LogicalType::list(LogicalType::VARCHAR), false);
                } else {
                    *child = child.clone().cast_to(&LogicalType::VARCHAR, false);
                }
            }
            Ok(bound_function("concat_ws", children, LogicalType::VARCHAR, concat_ws))
        }
        "list_concat" | "array_concat" | "list_cat" | "array_cat" => {
            // all NULL arguments make a NULL
            if !children.is_empty() && children.iter().all(|c| c.return_type.id() == LogicalTypeId::SqlNull) {
                return Ok(BoundExpr::constant(Value::sql_null()));
            }
            let mut element = LogicalType::SQLNULL;
            for child in &children {
                if is_list(&child.return_type) {
                    let child_type = child.return_type.child_type().expect("a child type");
                    element = super::combine_types::try_max_logical_type(&element, child_type).ok_or_else(|| {
                        binder_error(format!(
                            "Cannot concatenate lists of types {element}[] and {child_type}[] - an explicit cast is \
                             required"
                        ))
                    })?;
                } else if child.return_type.id() != LogicalTypeId::SqlNull {
                    // `LIST(ANY)` takes what casts to a list, which `ResolveListConcatTypes` refuses
                    if matches!(
                        child.return_type.id(),
                        LogicalTypeId::Varchar | LogicalTypeId::StringLiteral
                    ) {
                        return Err(concatenate_error(&children));
                    }
                    return Err(no_match(&lower, &children));
                }
            }
            let list = LogicalType::list(element);
            let children = children.into_iter().map(|c| c.cast_to(&list, false)).collect();
            Ok(bound_function(&lower, children, list, list_concat))
        }
        "list_append" | "array_append" | "array_push_back" | "list_prepend" | "array_prepend" | "array_push_front" => {
            let [first, second] = <[BoundExpr; 2]>::try_from(children).map_err(|c| no_match(&lower, &c))?;
            // the element comes first in the prepend functions only
            let (list, element, append) = match lower.as_str() {
                "list_prepend" | "array_prepend" => (second, first, false),
                "array_push_front" => (first, second, false),
                _ => (first, second, true),
            };
            let element = bind_nested_function("list_value", vec![String::new()], vec![element])?;
            let arguments = if append {
                vec![list, element]
            } else {
                vec![element, list]
            };
            bind_generic_function("list_concat", arguments)
        }
        "array_to_string" => {
            let untyped = children
                .first()
                .is_some_and(|c| c.return_type.id() == LogicalTypeId::SqlNull);
            if children.len() != 2 || !(untyped || is_list(&children[0].return_type)) {
                return Err(no_match(&lower, &children));
            }
            let mut children = children.into_iter();
            let list = children.next().expect("checked");
            // the macro casts its argument to `VARCHAR[]`
            let list = if untyped {
                list.cast_to(&LogicalType::list(LogicalType::VARCHAR), false)
            } else {
                as_list(list)
            };
            let separator = children.next().expect("checked");
            // the macro's `string_agg` takes its separator at bind time
            if !separator.is_foldable() {
                return Err(binder_error(
                    "Argument #2 in function string_agg must be a constant expression",
                ));
            }
            let separator = separator.cast_to(&LogicalType::VARCHAR, false);
            Ok(bound_function(
                &lower,
                vec![list, separator],
                LogicalType::VARCHAR,
                array_to_string,
            ))
        }
        "list_sort" | "array_sort" => {
            let Some(first) = children.first().filter(|_| children.len() <= 3).cloned() else {
                return Err(no_match(&lower, &children));
            };
            // `ListNormalSortBind`: a VARIANT matches `LIST(ANY)` uncast, and is refused
            if first.return_type.id() == LogicalTypeId::Variant {
                return Err(binder_error("list_sort can only operate on LISTs"));
            }
            // a NULL takes the `LIST(ANY)` parameter as a list of NULLs
            let child = if first.return_type.id() == LogicalTypeId::SqlNull {
                first.cast_to(&LogicalType::list(LogicalType::SQLNULL), false)
            } else {
                as_list(first)
            };
            if child.return_type.id() != LogicalTypeId::List {
                return Err(no_match(&lower, &children));
            }
            let ty = child.return_type.clone();
            let mut arguments = vec![child];
            arguments.extend(
                children[1..]
                    .iter()
                    .map(|c| c.clone().cast_to(&LogicalType::VARCHAR, false)),
            );
            Ok(bound_function(&lower, arguments, ty, list_sort))
        }
        "map_keys" => {
            let child = single(&children)?;
            let (key, _) = map_type_of(&child, &lower)?;
            Ok(bound_function(&lower, vec![child], LogicalType::list(key), map_keys))
        }
        "map_values" => {
            let child = single(&children)?;
            let (_, value) = map_type_of(&child, &lower)?;
            Ok(bound_function(
                &lower,
                vec![child],
                LogicalType::list(value),
                map_values,
            ))
        }
        "map_entries" => {
            let child = single(&children)?;
            map_type_of(&child, &lower)?;
            let entry = child.return_type.child_type().expect("an entry type").clone();
            Ok(bound_function(
                &lower,
                vec![child],
                LogicalType::list(entry),
                map_entries,
            ))
        }
        "map_from_entries" => bind_map_from_entries(children),
        "hash" => {
            if children.is_empty() {
                return Err(no_match(&lower, &children));
            }
            // `PUSH_COMBINABLE_COLLATIONS`: the arguments hash as they compare, all of them with the collations they
            // share (`PushCollations`)
            use crate::planner::collation::{FunctionCollations, apply_collations, extract_collations};
            let mut collations = FunctionCollations::default();
            for child in &children {
                extract_collations(&child.return_type, &mut collations)?;
            }
            let children = children
                .into_iter()
                .map(|child| {
                    let ty = apply_collations(&child.return_type, &collations);
                    let kind = crate::planner::collation::CollationType::CombinableCollations;
                    Ok(crate::planner::collation::push_collation(child, &ty, "", kind)?.0)
                })
                .collect::<Result<Vec<_>>>()?;
            Ok(bound_function("hash", children, LogicalType::UBIGINT, hash_function))
        }
        "repeat" => {
            let [input, times] = children.as_slice() else {
                return Err(no_match("repeat", &children));
            };
            let times = times.clone().cast_to(&LogicalType::BIGINT, false);
            if input.return_type.id() == LogicalTypeId::List {
                let ty = input.return_type.clone();
                return Ok(bound_function("repeat", vec![input.clone(), times], ty, repeat_list));
            }
            let ty = if input.return_type.id() == LogicalTypeId::Blob {
                LogicalType::BLOB
            } else {
                LogicalType::VARCHAR
            };
            let input = input.clone().cast_to(&ty, false);
            Ok(bound_function("repeat", vec![input, times], ty, repeat))
        }
        "range" | "generate_series" => {
            let children = match super::extras::bind_temporal_range(&lower, children)? {
                Ok(bound) => return Ok(bound),
                Err(children) => children,
            };
            // a VARCHAR (not a literal) does not cast to BIGINT implicitly
            let castable = |c: &BoundExpr| {
                !c.return_type.is_nested()
                    && !matches!(
                        super::binder::expression_return_type(c).id(),
                        LogicalTypeId::Varchar | LogicalTypeId::Blob
                    )
            };
            if children.is_empty() || children.len() > 3 || !children.iter().all(castable) {
                return Err(no_match(&lower, &children));
            }
            let children = children
                .iter()
                .map(|c| c.clone().cast_to(&LogicalType::BIGINT, false))
                .collect();
            let list = LogicalType::list(LogicalType::BIGINT);
            if lower == "range" {
                Ok(bound_function("range", children, list, list_range))
            } else {
                Ok(bound_function("generate_series", children, list, list_generate_series))
            }
        }
        "chr" => {
            let child = single(&children)?.cast_to(&LogicalType::INTEGER, false);
            Ok(bound_function("chr", vec![child], LogicalType::VARCHAR, chr))
        }
        "contains" => {
            let [text, needle] = children.as_slice() else {
                return Err(no_match("contains", &children));
            };
            if is_list(&text.return_type) {
                return bind_generic_function("list_contains", children);
            }
            // `ContainsFun`: of a MAP its keys, of an unnamed struct its members
            if text.return_type.id() == LogicalTypeId::Map {
                return super::extras::bind_function("map_contains", &[String::new(), String::new()], children);
            }
            if text.return_type.id() == LogicalTypeId::Tuple {
                return super::extras::bind_function("struct_contains", &[String::new(), String::new()], children);
            }
            if children.iter().all(|c| c.return_type.id() == LogicalTypeId::SqlNull) {
                return Err(binder_error(
                    "Could not choose a best candidate function for the function call \"contains(\"NULL\", \
                     \"NULL\")\". In order to select one, please add explicit type casts.",
                ));
            }
            if !matches!(
                text.return_type.id(),
                LogicalTypeId::Varchar | LogicalTypeId::StringLiteral | LogicalTypeId::SqlNull
            ) {
                return Err(no_match("contains", &children));
            }
            let args = vec![
                text.clone().cast_to(&LogicalType::VARCHAR, false),
                needle.clone().cast_to(&LogicalType::VARCHAR, false),
            ];
            Ok(bound_function("contains", args, LogicalType::BOOLEAN, contains))
        }
        "lpad" | "rpad" => {
            let [text, length, fill] = children.as_slice() else {
                return Err(no_match(&lower, &children));
            };
            // default NULL handling: a NULL constant argument makes the call a NULL constant
            if children.iter().any(|c| {
                c.is_foldable() && crate::execution::expression_executor::evaluate_scalar(c).is_ok_and(|v| v.is_null())
            }) {
                return Ok(BoundExpr::constant(Value::null(LogicalType::VARCHAR)));
            }
            let args = vec![
                text.clone().cast_to(&LogicalType::VARCHAR, false),
                length.clone().cast_to(&LogicalType::INTEGER, false),
                fill.clone().cast_to(&LogicalType::VARCHAR, false),
            ];
            let callback: ScalarCallback = if lower == "lpad" { lpad } else { rpad };
            Ok(bound_function(&lower, args, LogicalType::VARCHAR, callback))
        }
        "greatest" | "least" => {
            if children.is_empty() {
                return Err(no_match(&lower, &children));
            }
            let mut ty = children[0].return_type.clone();
            for child in &children[1..] {
                ty = super::combine_types::try_max_logical_type(&ty, &child.return_type).ok_or_else(|| {
                    Error::new(
                        ErrorKind::NotImplemented,
                        format!(
                            "Cannot combine types {ty} and {} - an explicit cast is required",
                            child.return_type
                        ),
                    )
                })?;
            }
            let ty = normalize_type(&ty);
            let children = children.into_iter().map(|c| c.cast_to(&ty, false)).collect();
            let callback: ScalarCallback = if lower == "greatest" { greatest } else { least };
            Ok(bound_function(&lower, children, ty, callback))
        }
        "signbit" => {
            let child = single(&children)?.cast_to(&LogicalType::DOUBLE, false);
            Ok(bound_function("signbit", vec![child], LogicalType::BOOLEAN, signbit))
        }
        "random" => {
            if !children.is_empty() {
                return Err(no_match("random", &children));
            }
            let mut function = super::ScalarFunction::new("random", Vec::new(), LogicalType::DOUBLE, random);
            function.random = Some(std::sync::Arc::new(parking_lot::Mutex::new(None)));
            Ok(BoundExpr::new(
                BoundExprKind::Function {
                    function: std::sync::Arc::new(function),
                    children,
                    is_operator: false,
                },
                LogicalType::DOUBLE,
            ))
        }
        "sleep_ms" => {
            let child = single(&children)?.cast_to(&LogicalType::BIGINT, false);
            Ok(bound_function("sleep_ms", vec![child], LogicalType::SQLNULL, sleep_ms))
        }
        "setseed" => {
            let child = single(&children)?.cast_to(&LogicalType::DOUBLE, false);
            Ok(bound_function("setseed", vec![child], LogicalType::SQLNULL, setseed))
        }
        "uuid" | "gen_random_uuid" | "uuidv4" | "uuidv7" => {
            if !children.is_empty() {
                return Err(no_match(&lower, &children));
            }
            let function = if lower == "uuidv7" { uuid_v7 } else { uuid };
            Ok(bound_function(&lower, children, LogicalType::UUID, function))
        }
        "printf" | "format" => {
            if children.is_empty() {
                return Err(no_match(&lower, &children));
            }
            let mut children = children;
            children[0] = children[0].clone().cast_to(&LogicalType::VARCHAR, false);
            for child in &mut children[1..] {
                if let Some(target) = printf_argument_type(&child.return_type) {
                    *child = child.clone().cast_to(&target, false);
                }
            }
            Ok(bound_function(
                &lower,
                children,
                LogicalType::VARCHAR,
                format_callback(&lower),
            ))
        }
        other => unreachable!("{other} is not a generic function"),
    }
}

/// `PrintfResolveTypes`. A parameter is left alone, to be bound later.
fn printf_argument_type(ty: &LogicalType) -> Option<LogicalType> {
    use LogicalTypeId as Id;
    Some(match ty.id() {
        Id::Unknown => return None,
        Id::Boolean => LogicalType::BOOLEAN,
        Id::TinyInt | Id::SmallInt | Id::Integer | Id::BigInt => LogicalType::BIGINT,
        Id::UTinyInt | Id::USmallInt | Id::UInteger | Id::UBigInt => LogicalType::UBIGINT,
        Id::HugeInt => LogicalType::HUGEINT,
        Id::UHugeInt => LogicalType::UHUGEINT,
        Id::Float | Id::Double | Id::Decimal => LogicalType::DOUBLE,
        _ => LogicalType::VARCHAR,
    })
}

fn cardinality(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| Ok(Value::ubigint(items_of(&row[0]).len() as u64)))
}

fn upper(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str_to_str(args.column(0), result, args.len(), string_util::append_upper);
    Ok(())
}

fn lower(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_str_to_str(args.column(0), result, args.len(), string_util::append_lower);
    Ok(())
}

/// The bytes of a string, where `length` counts its characters.
fn strlen(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if string_bytes(args, result) {
        return Ok(());
    }
    strict_rows(args, result, |row| match row[0].data() {
        ValueData::Bytes(bytes) => Ok(Value::bigint(bytes.len() as i64)),
        _ => unreachable!("a string"),
    })
}

fn repeat(args: &DataChunk, result: &mut Vector) -> Result<()> {
    let ty = result.logical_type().clone();
    strict_rows(args, result, |row| {
        let times = row[1].as_i128().unwrap_or(0).max(0) as usize;
        let ValueData::Bytes(bytes) = row[0].data() else {
            unreachable!("a string");
        };
        Value::new(ty.clone(), ValueData::Bytes(bytes.repeat(times)))
    })
}

fn octet_length(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if string_bytes(args, result) {
        return Ok(());
    }
    strict_rows(args, result, |row| match row[0].data() {
        ValueData::Bytes(bytes) => Ok(Value::bigint(bytes.len() as i64)),
        _ => unreachable!("bytes"),
    })
}

/// `-interval`.
fn interval_negate(args: &DataChunk, result: &mut Vector) -> Result<()> {
    executor::unary_fallible(args.column(0), result, args.len(), |v: Interval| {
        match (v.months.checked_neg(), v.days.checked_neg(), v.micros.checked_neg()) {
            (Some(months), Some(days), Some(micros)) => Ok(Some(Interval::new(months, days, micros))),
            _ => Err(Error::new(
                ErrorKind::OutOfRange,
                format!("Overflow in negation of interval - interval value {v} is out of range"),
            )),
        }
    })
}

fn double_of(value: &Value) -> f64 {
    match value.data() {
        ValueData::Double(v) => *v,
        _ => unreachable!("a DOUBLE"),
    }
}

/// Whether the argument and the result are DOUBLE vectors, which the rounding functions then work on typed.
fn doubles(args: &DataChunk, result: &Vector) -> bool {
    args.column(0).physical_type() == PhysicalType::Double && result.physical_type() == PhysicalType::Double
}

fn trunc(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if doubles(args, result) {
        executor::unary::<f64, f64>(args.column(0), result, args.len(), f64::trunc);
        return Ok(());
    }
    strict_rows(args, result, |row| Ok(Value::double(double_of(&row[0]).trunc())))
}

fn floor(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if doubles(args, result) {
        executor::unary::<f64, f64>(args.column(0), result, args.len(), f64::floor);
        return Ok(());
    }
    strict_rows(args, result, |row| Ok(Value::double(double_of(&row[0]).floor())))
}

fn ceil(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if doubles(args, result) {
        executor::unary::<f64, f64>(args.column(0), result, args.len(), f64::ceil);
        return Ok(());
    }
    strict_rows(args, result, |row| Ok(Value::double(double_of(&row[0]).ceil())))
}

fn round(args: &DataChunk, result: &mut Vector) -> Result<()> {
    if doubles(args, result) {
        executor::unary::<f64, f64>(args.column(0), result, args.len(), f64::round);
        return Ok(());
    }
    strict_rows(args, result, |row| Ok(Value::double(double_of(&row[0]).round())))
}

/// The overload of `-` for an INTERVAL.
pub(super) fn interval_negation() -> ScalarFunction {
    ScalarFunction::new("-", vec![LogicalType::INTERVAL], LogicalType::INTERVAL, interval_negate)
}

/// One position of a LIKE pattern between two `%`: a byte of the text, or with `None` a character.
type LikeSegment = Vec<Option<u8>>;

/// `LikeOperatorFunction`: a pattern as what is between its `%`. Each segment after the first can
/// start anywhere after the one before, and the first match is the one that leaves the most text.
/// UTF-8 lets literal bytes compare without decoding, as no character starts inside another.
struct LikePattern {
    segments: Vec<LikeSegment>,
    /// per segment, its bytes if it has no `_` (a literal matches only itself)
    literals: Vec<Option<Vec<u8>>>,
    /// per segment, a substring search for its literal, set up once for every text
    finders: Vec<Option<memchr::memmem::Finder<'static>>>,
}

fn is_continuation(byte: u8) -> bool {
    byte & 0xC0 == 0x80
}

impl LikePattern {
    fn new(pattern: &[u8]) -> Self {
        let segment = |part: &[u8]| part.iter().map(|&b| (b != b'_').then_some(b)).collect();
        let segments: Vec<LikeSegment> = pattern.split(|&b| b == b'%').map(segment).collect();
        let literals: Vec<Option<Vec<u8>>> = segments.iter().map(|s| s.iter().copied().collect()).collect();
        let finders = literals
            .iter()
            .map(|literal| {
                literal
                    .as_deref()
                    .map(|literal| memchr::memmem::Finder::new(literal).into_owned())
            })
            .collect();
        Self {
            segments,
            literals,
            finders,
        }
    }

    /// The longest text between two `%` that is without `_`, which every match has: the longest is mostly the rarest.
    fn rarest_literal(&self) -> Option<&memchr::memmem::Finder<'static>> {
        let middle = self.finders.get(1..self.finders.len().saturating_sub(1))?;
        let longest = middle.iter().flatten().max_by_key(|finder| finder.needle().len())?;
        (!longest.needle().is_empty()).then_some(longest)
    }

    /// Where `segment` ends if it matches at the start of `text`.
    fn match_at(segment: &[Option<u8>], text: &[u8]) -> Option<usize> {
        let mut at = 0;
        for position in segment {
            let byte = *text.get(at)?;
            at += 1;
            match position {
                Some(literal) if *literal != byte => return None,
                Some(_) => {}
                None => {
                    while text.get(at).is_some_and(|b| is_continuation(*b)) {
                        at += 1;
                    }
                }
            }
        }
        Some(at)
    }

    fn matches(&self, text: &[u8]) -> bool {
        let (first, rest) = self.segments.split_first().expect("split gives at least one");
        let Some(mut at) = Self::match_at(first, text) else {
            return false;
        };
        let Some((last, middle)) = rest.split_last() else {
            return at == text.len();
        };
        for (index, segment) in middle.iter().enumerate() {
            match Self::find(segment, self.finders[index + 1].as_ref(), &text[at..]) {
                Some(end) => at += end,
                None => return false,
            }
        }
        // only the last one has to end where the text ends
        if let Some(literal) = self.literals[self.segments.len() - 1].as_deref() {
            return text.len() - at >= literal.len() && text.ends_with(literal);
        }
        (at..=text.len())
            .filter(|&start| start == text.len() || !is_continuation(text[start]))
            .any(|start| Self::match_at(last, &text[start..]) == Some(text.len() - start))
    }

    /// Where the first match of `segment` (found by `literal` if it has no `_`) in `text` ends.
    fn find(segment: &[Option<u8>], literal: Option<&memchr::memmem::Finder<'_>>, text: &[u8]) -> Option<usize> {
        if segment.is_empty() {
            return Some(0);
        }
        // a literal is found with a substring search; it starts on a character, as it is valid text
        if let Some(literal) = literal {
            return literal.find(text).map(|start| start + literal.needle().len());
        }
        (0..text.len())
            .filter(|&start| !is_continuation(text[start]))
            .find_map(|start| Self::match_at(segment, &text[start..]).map(|end| start + end))
    }
}

/// [`like_rows`] of texts that can only match where they have `literal`: texts that are one after another in one
/// buffer, as a scan makes them, are searched for it all at once rather than each with a search of its own, and only
/// those that have it are matched.
fn like_rows_with(
    texts: &UnifiedFormat,
    count: usize,
    like: &LikePattern,
    literal: &memchr::memmem::Finder<'_>,
    negated: bool,
    result: &mut Vector,
) {
    let all_valid = texts.validity.all_valid();
    if !all_valid {
        for row in (0..count).filter(|&row| !texts.is_valid(row)) {
            result.set_null(row, true);
        }
    }
    let matched = &mut result.data_mut::<bool>()[..count];
    matched.fill(negated);
    let buffer = texts.str_buffer().unwrap_or_default();
    // where the texts that come in the order of the buffer are in it, and their rows
    let mut spans: Vec<(std::ops::Range<usize>, usize)> = Vec::with_capacity(count);
    let mut last = 0;
    let mut length = 0;
    for (row, matched) in matched.iter_mut().enumerate() {
        if !all_valid && !texts.is_valid(row) {
            continue;
        }
        let text = texts.str_at(row);
        // a text that is not in the buffer, as a short one is not, has an address out of it
        let start = text.as_ptr().addr().wrapping_sub(buffer.as_ptr().addr());
        if start >= last && start < buffer.len() && text.len() <= buffer.len() - start {
            last = start + text.len();
            length += text.len();
            spans.push((start..last, row));
        } else {
            *matched = like.matches(text) != negated;
        }
    }
    let first = spans.first().map_or(0, |(span, _)| span.start);
    // few of the texts of the buffer: each on its own after all
    if length * 2 < last - first {
        for (span, row) in spans {
            matched[row] = like.matches(&buffer[span]) != negated;
        }
        return;
    }
    let mut from = first;
    let mut spans = spans.into_iter().peekable();
    while let Some(found) = literal.find(&buffer[from..last]) {
        let found = from + found;
        // the first text that does not end before it
        while spans.next_if(|(span, _)| span.end <= found).is_some() {}
        let Some((span, row)) = spans.peek() else {
            break;
        };
        if found < span.start || found + literal.needle().len() > span.end {
            // in what is between two texts, or half of it in the next one
            from = found + 1;
            continue;
        }
        matched[*row] = like.matches(&buffer[span.clone()]) != negated;
        from = span.end;
    }
}

fn like_rows(args: &DataChunk, result: &mut Vector, ignore_case: bool, negated: bool) -> Result<()> {
    let count = args.len();
    let (texts, patterns) = (args.column(0).to_unified(count), args.column(1).to_unified(count));
    result.prepare_flat(count.max(1));
    if !ignore_case
        && count > 0
        && matches!(patterns.sel, SelectionVector::Zero)
        && patterns.is_valid(0)
        && let like = LikePattern::new(patterns.str_at(0))
        && let Some(literal) = like.rarest_literal()
    {
        like_rows_with(&texts, count, &like, literal, negated, result);
        return Ok(());
    }
    // the pattern is nearly always a constant
    let mut compiled: Option<(Vec<u8>, LikePattern)> = None;
    for row in 0..count {
        if !texts.is_valid(row) || !patterns.is_valid(row) {
            result.set_null(row, true);
            continue;
        }
        let pattern = patterns.str_at(row);
        if compiled.as_ref().is_none_or(|(bytes, _)| bytes != pattern) {
            let folded = if ignore_case {
                string_util::lower(&String::from_utf8_lossy(pattern)).into_bytes()
            } else {
                pattern.to_vec()
            };
            compiled = Some((pattern.to_vec(), LikePattern::new(&folded)));
        }
        let (_, like) = compiled.as_ref().expect("just compiled");
        let text = texts.str_at(row);
        let matched = if ignore_case {
            like.matches(string_util::lower(&String::from_utf8_lossy(text)).as_bytes())
        } else {
            like.matches(text)
        };
        result.data_mut::<bool>()[row] = matched != negated;
    }
    Ok(())
}

fn like(args: &DataChunk, result: &mut Vector) -> Result<()> {
    like_rows(args, result, false, false)
}

fn not_like(args: &DataChunk, result: &mut Vector) -> Result<()> {
    like_rows(args, result, false, true)
}

fn ilike(args: &DataChunk, result: &mut Vector) -> Result<()> {
    like_rows(args, result, true, false)
}

fn not_ilike(args: &DataChunk, result: &mut Vector) -> Result<()> {
    like_rows(args, result, true, true)
}

fn sign(args: &DataChunk, result: &mut Vector) -> Result<()> {
    strict_rows(args, result, |row| {
        let number = row[0]
            .as_i128()
            .map(|v| v.signum() as f64)
            .unwrap_or_else(|| match row[0].data() {
                ValueData::Double(v) if v.is_nan() => 0.0,
                ValueData::Double(v) if *v == 0.0 => 0.0,
                ValueData::Double(v) => v.signum(),
                _ => 0.0,
            });
        Ok(Value::tinyint(number as i8))
    })
}

/// `to_years` and the like, for a unit of `months`, `days` or `micros`.
fn to_interval(args: &DataChunk, result: &mut Vector, months: i64, days: i64, micros: i64, unit: &str) -> Result<()> {
    // `To*Operator`: "Interval value <n> <unit> out of range"
    let failed = |number: Value| {
        let number = number.try_to_string().unwrap_or_default();
        Error::new(
            ErrorKind::OutOfRange,
            format!("Interval value {number} {unit} out of range"),
        )
    };
    let of_whole = |number: i64| {
        Some(Interval {
            months: i32::try_from(number.checked_mul(months)?).ok()?,
            days: i32::try_from(number.checked_mul(days)?).ok()?,
            micros: number.checked_mul(micros)?,
        })
    };
    let input = args.column(0);
    match input.logical_type().id() {
        LogicalTypeId::Double => executor::unary_fallible(input, result, args.len(), |number: f64| {
            let scaled = |factor: i64| {
                let scaled = (number * factor as f64).round();
                (scaled.is_finite() && scaled.abs() < i64::MAX as f64).then_some(scaled as i64)
            };
            let interval = || {
                Some(Interval {
                    months: i32::try_from(scaled(months)?).ok()?,
                    days: i32::try_from(scaled(days)?).ok()?,
                    micros: scaled(micros)?,
                })
            };
            interval().map(Some).ok_or_else(|| failed(Value::double(number)))
        }),
        LogicalTypeId::Integer => executor::unary_fallible(input, result, args.len(), |number: i32| {
            of_whole(i64::from(number))
                .map(Some)
                .ok_or_else(|| failed(Value::integer(number)))
        }),
        _ => executor::unary_fallible(input, result, args.len(), |number: i64| {
            of_whole(number).map(Some).ok_or_else(|| failed(Value::bigint(number)))
        }),
    }
}

macro_rules! interval_function {
    ($($name:ident: $months:expr, $days:expr, $micros:expr;)*) => {$(
        fn $name(args: &DataChunk, result: &mut Vector) -> Result<()> {
            let unit = stringify!($name).trim_start_matches("to_");
            to_interval(args, result, $months, $days, $micros, unit)
        }
    )*};
}

interval_function! {
    to_millennia: 12_000, 0, 0;
    to_centuries: 1_200, 0, 0;
    to_decades: 120, 0, 0;
    to_years: 12, 0, 0;
    to_quarters: 3, 0, 0;
    to_months: 1, 0, 0;
    to_weeks: 0, 7, 0;
    to_days: 0, 1, 0;
    to_hours: 0, 0, 3_600_000_000;
    to_minutes: 0, 0, 60_000_000;
    to_seconds: 0, 0, 1_000_000;
    to_milliseconds: 0, 0, 1_000;
    to_microseconds: 0, 0, 1;
}

/// The functions of a plain signature.
pub(super) fn generic_functions() -> Vec<ScalarFunctionSet> {
    let (varchar, boolean, bigint, integer, double, interval) = (
        LogicalType::VARCHAR,
        LogicalType::BOOLEAN,
        LogicalType::BIGINT,
        LogicalType::INTEGER,
        LogicalType::DOUBLE,
        LogicalType::INTERVAL,
    );
    let one = |name: &str, argument: &LogicalType, ret: &LogicalType, f: ScalarCallback| {
        (name.to_string(), vec![argument.clone()], ret.clone(), f)
    };
    let two = |name: &str, f: ScalarCallback| {
        (
            name.to_string(),
            vec![varchar.clone(), varchar.clone()],
            boolean.clone(),
            f,
        )
    };
    let mut definitions = vec![
        one("upper", &varchar, &varchar, upper),
        one("ucase", &varchar, &varchar, upper),
        one("lower", &varchar, &varchar, lower),
        one("lcase", &varchar, &varchar, lower),
        one("strlen", &varchar, &bigint, strlen),
        one("error", &varchar, &LogicalType::SQLNULL, error_function),
        one("octet_length", &LogicalType::BLOB, &bigint, octet_length),
        one("trunc", &double, &double, trunc),
        one("floor", &double, &double, floor),
        one("ceil", &double, &double, ceil),
        one("ceiling", &double, &double, ceil),
        one("round", &double, &double, round),
        two("~~", like),
        two("!~~", not_like),
        two("~~*", ilike),
        two("!~~*", not_ilike),
        one("to_millennia", &integer, &interval, to_millennia),
        one("to_centuries", &integer, &interval, to_centuries),
        one("to_decades", &integer, &interval, to_decades),
        one("to_years", &integer, &interval, to_years),
        one("to_quarters", &integer, &interval, to_quarters),
        one("to_months", &integer, &interval, to_months),
        one("to_weeks", &integer, &interval, to_weeks),
        one("to_days", &integer, &interval, to_days),
        one("to_hours", &bigint, &interval, to_hours),
        one("to_minutes", &bigint, &interval, to_minutes),
        one("to_seconds", &double, &interval, to_seconds),
        one("to_milliseconds", &double, &interval, to_milliseconds),
        one("to_microseconds", &bigint, &interval, to_microseconds),
    ];
    for ty in [
        LogicalType::TINYINT,
        LogicalType::SMALLINT,
        LogicalType::INTEGER,
        LogicalType::BIGINT,
        LogicalType::HUGEINT,
        LogicalType::DOUBLE,
    ] {
        definitions.push(one("sign", &ty, &LogicalType::TINYINT, sign));
    }
    let mut sets: Vec<ScalarFunctionSet> = Vec::new();
    for (name, arguments, return_type, callback) in definitions {
        if sets.last().is_none_or(|set| set.name != name) {
            sets.push(ScalarFunctionSet::new(name.clone()));
        }
        sets.last_mut()
            .expect("just pushed")
            .add(ScalarFunction::new(name, arguments, return_type, callback));
    }
    sets
}

#[cfg(test)]
mod like_tests {
    use super::LikePattern;
    use proptest::prelude::*;

    /// The definition, on characters: `%` is any characters and `_` is one.
    fn expected(text: &[char], pattern: &[char]) -> bool {
        let Some((&first, rest)) = pattern.split_first() else {
            return text.is_empty();
        };
        match first {
            '%' => (0..=text.len()).any(|skip| expected(&text[skip..], rest)),
            '_' => !text.is_empty() && expected(&text[1..], rest),
            c => text.first() == Some(&c) && expected(&text[1..], rest),
        }
    }

    fn matches(text: &str, pattern: &str) -> bool {
        LikePattern::new(pattern.as_bytes()).matches(text.as_bytes())
    }

    #[test]
    fn like_matches_pintaildb() {
        for (text, pattern, result) in [
            ("", "", true),
            ("a", "", false),
            ("", "%", true),
            ("", "_", false),
            ("", "%%", true),
            ("abc", "abc", true),
            ("abc", "ab", false),
            ("abc", "a%", true),
            ("abc", "%c", true),
            ("abc", "%b%", true),
            ("abc", "a_c", true),
            ("abc", "___", true),
            ("abc", "____", false),
            ("abcabc", "%abc", true),
            ("abab", "%ab%ab", true),
            ("aXbXc", "a%b%c", true),
            ("ab", "a%b%c", false),
            ("package requests special", "%special%requests%", false),
            ("special packages requests", "%special%requests%", true),
            // `_` is a character, not a byte
            ("é", "_", true),
            ("é", "__", false),
            ("aéb", "a_b", true),
            ("日本語", "%_語", true),
            ("日本語", "_本%", true),
            ("日本語", "%本%", true),
        ] {
            assert_eq!(matches(text, pattern), result, "{text} LIKE {pattern}");
        }
    }

    proptest! {
        #[test]
        fn like_agrees_with_its_definition(text in "[abé日]{0,8}", pattern in "[abé日%_]{0,8}") {
            let characters = |s: &str| s.chars().collect::<Vec<_>>();
            prop_assert_eq!(matches(&text, &pattern), expected(&characters(&text), &characters(&pattern)));
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    fn slice_bound(value: &Value) -> Option<i64> {
        value
            .as_i128()
            .map(|v| v.clamp(i64::MIN as i128, i64::MAX as i128) as i64)
    }

    /// [`array_slice`] a `Value` at a time.
    pub(in crate::function) fn array_slice_by_value(args: &DataChunk, result: &mut Vector) -> Result<()> {
        let ty = result.logical_type().clone();
        row_wise(args, result, |row| {
            // a bound that was left out is an empty list, and a NULL bound makes the result NULL
            if row.iter().any(Value::is_null) {
                return Ok(Value::null(ty.clone()));
            }
            let step = row.get(3).and_then(|s| s.as_i128()).unwrap_or(1) as i64;
            if step == 0 {
                return Err(invalid_input("Slice step cannot be zero"));
            }
            if ty.id() == LogicalTypeId::List {
                let items = items_of(&row[0]);
                // a negative step walks from `begin` down to `end`
                let (lower, upper) = (slice_bound(&row[1]), slice_bound(&row[2]));
                let (lower, upper) = if step < 0 { (upper, lower) } else { (lower, upper) };
                let (begin, end) = clamp_slice(lower, upper, items.len() as i64);
                let (begin, end) = (begin as usize, end as usize);
                let mut picked: Vec<Value> = items[begin..end].to_vec();
                if step < 0 {
                    picked.reverse();
                }
                let picked = picked.into_iter().step_by(step.unsigned_abs() as usize).collect();
                return Value::new(ty.clone(), ValueData::List(picked));
            }
            if step != 1 {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "Slicing with steps is not supported for strings",
                ));
            }
            if ty.id() == LogicalTypeId::Blob {
                // `BlobSliceOperations`: bytes, not characters
                let ValueData::Bytes(bytes) = row[0].data() else {
                    return Ok(Value::null(ty.clone()));
                };
                let (begin, end) = clamp_slice(slice_bound(&row[1]), slice_bound(&row[2]), bytes.len() as i64);
                return Value::new(
                    ty.clone(),
                    ValueData::Bytes(bytes[begin as usize..end as usize].to_vec()),
                );
            }
            let characters: Vec<char> = text_of(&row[0]).chars().collect();
            let (begin, end) = clamp_slice(slice_bound(&row[1]), slice_bound(&row[2]), characters.len() as i64);
            Ok(Value::varchar(
                characters[begin as usize..end as usize].iter().collect::<String>(),
            ))
        })
    }

    /// Slices of texts and blobs are those of a `Value` at a time: characters of one to four bytes, short and long
    /// texts, bounds before, in and past them, left out and NULL.
    #[test]
    fn text_slices_like_each_value() {
        const ROWS: usize = 200;
        let texts = [
            "",
            "a",
            "PintailDB",
            "a text of more than twelve bytes",
            "héß€𝄞x",
            "€€€€€€€€€€",
            "𝄞",
        ];
        for ty in [LogicalType::VARCHAR, LogicalType::BLOB] {
            let mut flat = Vector::new(ty.clone(), ROWS);
            for row in 0..ROWS {
                let text = texts[row % texts.len()].as_bytes().to_vec();
                flat.set_value(row, &Value::new(ty.clone(), ValueData::Bytes(text)).unwrap())
                    .unwrap();
                if row % 13 == 4 {
                    flat.set_null(row, true);
                }
            }
            let mut dictionary = flat.clone();
            let backwards = SelectionVector::from_vec((0..ROWS as u32).rev().collect());
            dictionary.slice(&backwards, ROWS);
            let inputs = [
                flat.clone(),
                dictionary,
                Vector::constant(&flat.get_value(5)),
                Vector::constant_null(ty.clone()),
            ];
            let bounds = slice_bounds(ROWS);
            for (i, input) in inputs.iter().enumerate() {
                for (b, begin) in bounds.iter().enumerate() {
                    for (e, end) in bounds.iter().enumerate() {
                        let args = DataChunk::from_columns(vec![input.clone(), begin.clone(), end.clone()], ROWS);
                        let run = |slice: ScalarCallback| {
                            let mut result = Vector::new(ty.clone(), 1);
                            slice(&args, &mut result).unwrap();
                            (0..ROWS).map(|row| result.get_value(row)).collect::<Vec<_>>()
                        };
                        assert_eq!(
                            run(array_slice),
                            run(array_slice_by_value),
                            "{ty} {i}, bounds {b} and {e}"
                        );
                    }
                }
            }
        }
    }

    /// Vectors of bounds of slices for `rows` rows: left out, constant, NULL, and another in each row.
    pub(in crate::function) fn slice_bounds(rows: usize) -> Vec<Vector> {
        let left_out = Value::new(LogicalType::list(LogicalType::INTEGER), ValueData::List(Vec::new())).unwrap();
        let mut bounds = vec![Vector::constant(&left_out), Vector::constant_null(LogicalType::BIGINT)];
        let some = [1, 2, 3, 0, -1, -2, -4, 5, 100, -100, i64::MAX, i64::MIN];
        bounds.extend([0, 1, 2, 4, 5, 10, 11].map(|i| Vector::constant(&Value::bigint(some[i]))));
        let mut each = Vector::new(LogicalType::BIGINT, rows);
        for row in 0..rows {
            each.set_value(row, &Value::bigint(some[row * 5 % 11 % some.len()]))
                .unwrap();
            if row % 17 == 3 {
                each.set_null(row, true);
            }
        }
        let mut backwards = each.clone();
        backwards.slice(&SelectionVector::from_vec((0..rows as u32).rev().collect()), rows);
        bounds.extend([each, backwards]);
        bounds
    }

    /// `contains` of a constant needle, searched in the words of inlined texts, is a search of their bytes: texts
    /// inlined and not, NULLs, needles of 1 to 12 bytes.
    #[test]
    fn constant_contains_is_that_of_bytes() {
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let alphabet = b"77a7\xe9b";
        for round in 0..400 {
            let count = 1 + (random() % 300) as usize;
            let texts: Vec<Option<Vec<u8>>> = (0..count)
                .map(|_| {
                    (random() % 10 != 0).then(|| {
                        let len = (random() % 26) as usize;
                        (0..len)
                            .map(|_| alphabet[(random() % alphabet.len() as u64) as usize])
                            .collect()
                    })
                })
                .collect();
            let needle_len = 1 + round % 12;
            let needle: Vec<u8> = (0..needle_len)
                .map(|_| alphabet[(random() % alphabet.len() as u64) as usize])
                .collect();
            let mut column = Vector::new(LogicalType::VARCHAR, count);
            for (row, text) in texts.iter().enumerate() {
                match text {
                    Some(text) => column.set_str(row, text),
                    None => column.set_null(row, true),
                }
            }
            let needle_value = Value::varchar(String::from_utf8_lossy(&needle).into_owned());
            let needle_bytes = needle_value.try_to_string().unwrap().into_bytes();
            let args = DataChunk::from_columns(vec![column, Vector::constant(&needle_value)], count);
            let mut result = Vector::new(LogicalType::BOOLEAN, count);
            assert!(super::contains_constant(&args, &mut result) == (needle_bytes.len() <= 12));
            if needle_bytes.len() > 12 {
                continue;
            }
            for (row, text) in texts.iter().enumerate() {
                let expected = text.as_ref().map(|text| {
                    text.windows(needle_bytes.len())
                        .any(|window| window == needle_bytes.as_slice())
                });
                let value = result.get_value(row);
                let got = (!value.is_null()).then(|| value == Value::boolean(true));
                assert_eq!(got, expected, "{text:?} {needle_bytes:?}");
            }
        }
    }

    /// A short text is searched in a word as it is byte by byte: needles of 1 to 6 bytes, at every place, of bytes
    /// with the top bit set or not, in texts of every length to past a word.
    #[test]
    fn short_contains_is_that_of_bytes() {
        let mut seed = 0x853c_49e6_748f_ea9b_u64;
        let mut random = move || {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed
        };
        let alphabet = [b'7', b'a', 0x00, 0x7f, 0x80, 0xff, 0xf7, 0x37];
        for _ in 0..200_000 {
            let len = (random() % 21) as usize;
            let text: Vec<u8> = (0..len).map(|_| alphabet[(random() % 8) as usize]).collect();
            let needle_len = 1 + (random() % 6) as usize;
            let needle: Vec<u8> = (0..needle_len).map(|_| alphabet[(random() % 8) as usize]).collect();
            let expected = text.windows(needle.len()).any(|window| window == needle.as_slice());
            assert_eq!(super::contains_short(&text, &needle), expected, "{text:?} {needle:?}");
        }
    }

    /// `LIKE` of a constant pattern, which searches the texts together, gives what matching each text gives.
    #[test]
    fn texts_searched_together_match_as_one_by_one() {
        let words = [
            "spe",
            "cial",
            "special",
            "requests",
            " ",
            "",
            "ss",
            "é",
            "special requests",
        ];
        let texts: Vec<Option<String>> = (0..5000usize)
            .map(|n| (n % 11 != 0).then(|| (0..n % 6).map(|i| words[(n / 7 + i * n) % words.len()]).collect()))
            .collect();
        // in one buffer, and each on its own
        let (mut bytes, mut ends) = (Vec::new(), Vec::new());
        for text in &texts {
            bytes.extend_from_slice(text.as_deref().unwrap_or("special").as_bytes());
            ends.push(bytes.len());
        }
        let mut adopted = Vector::new(LogicalType::VARCHAR, texts.len());
        adopted.set_strs_owned(bytes, &ends);
        let mut copied = Vector::new(LogicalType::VARCHAR, texts.len());
        for (row, text) in texts.iter().enumerate() {
            match text {
                Some(text) => copied.set_str(row, text.as_bytes()),
                None => {
                    adopted.set_null(row, true);
                    copied.set_null(row, true);
                }
            }
        }
        // every row, rows out of order, and few of them
        let rows = texts.len() as u32;
        let selections: [Vec<u32>; 3] = [
            (0..rows).collect(),
            (0..rows).map(|row| row * 7 % rows / 2 * 2).collect(),
            (0..rows).step_by(9).collect(),
        ];
        for pattern in [
            "%special%",
            "%special%requests%",
            "spe%ss%l",
            "%s_e%cial%",
            "%é%",
            "%",
            "%%",
            "%_%ss%_",
        ] {
            for negated in [false, true] {
                let like = LikePattern::new(pattern.as_bytes());
                for (column, rows) in [&adopted, &copied]
                    .into_iter()
                    .flat_map(|column| selections.iter().map(move |rows| (column, rows)))
                {
                    let mut column = column.clone();
                    column.slice(&SelectionVector::from_vec(rows.clone()), rows.len());
                    let constant = Vector::constant(&Value::varchar(pattern));
                    let args = DataChunk::from_columns(vec![column, constant], rows.len());
                    let mut result = Vector::new(LogicalType::BOOLEAN, rows.len());
                    like_rows(&args, &mut result, false, negated).unwrap();
                    for (at, &row) in rows.iter().enumerate() {
                        let text = &texts[row as usize];
                        let expected = match text {
                            Some(text) => Value::boolean(like.matches(text.as_bytes()) != negated),
                            None => Value::null(LogicalType::BOOLEAN),
                        };
                        assert_eq!(result.get_value(at), expected, "{text:?} LIKE {pattern}");
                    }
                }
            }
        }
    }
}
