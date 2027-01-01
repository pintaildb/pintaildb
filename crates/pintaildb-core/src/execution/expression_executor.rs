// Ported from cpp-baseline/src/execution/expression_executor.cpp and
// cpp-baseline/src/execution/expression_executor/execute_{cast,comparison,conjunction,constant,
// function,operator,reference}.cpp @ rust-port-baseline
//
//! Evaluates bound expressions over a chunk of rows, a vector at a time. Filters evaluate
//! their condition and keep the rows where it is true (the C++ baseline's specialized `Select` paths
//! are a later optimization).

use super::conjunction::{self, AsSelection, Keep};
use crate::catalog::SequenceCatalogEntry;
use crate::execution::run_plan;
use crate::function::cast::{CastMode, cast_vector};
use crate::function::operators::DIVISION_BY_ZERO;
use crate::planner::expression::{
    BoundExpr, BoundExprKind, BoundOperator, BoundSubquery, LambdaKind, SequenceOp, SubqueryKind, SubqueryResult,
};
use crate::stack;
use pintaildb_common::comparison::{ComparisonType, DuckOrd};
use pintaildb_common::executor;
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType, SortKeys, create_sort_keys};
use pintaildb_common::types::{Interval, ListEntry, LogicalType, LogicalTypeId, NativeType, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::VectorCache;
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, Vector, VectorType};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_parser::ast::ComparisonOp;
use std::collections::HashSet;
use std::sync::Arc;

fn comparison_type(op: ComparisonOp) -> ComparisonType {
    match op {
        ComparisonOp::Equal => ComparisonType::Equal,
        ComparisonOp::NotEqual => ComparisonType::NotEqual,
        ComparisonOp::LessThan => ComparisonType::LessThan,
        ComparisonOp::GreaterThan => ComparisonType::GreaterThan,
        ComparisonOp::LessThanOrEqual => ComparisonType::LessThanOrEqual,
        ComparisonOp::GreaterThanOrEqual => ComparisonType::GreaterThanOrEqual,
        ComparisonOp::DistinctFrom => ComparisonType::DistinctFrom,
        ComparisonOp::NotDistinctFrom => ComparisonType::NotDistinctFrom,
    }
}

/// Whether both inputs are constant, so the result is a single constant row.
fn all_constant(vectors: &[&Vector]) -> bool {
    vectors.iter().all(|v| v.vector_type() == VectorType::Constant)
}

/// A comparison of two vectors of the same type, row by row. DISTINCT FROM compares NULLs
/// too; the other comparisons are NULL when either side is.
fn compare_typed<T: NativeType + DuckOrd>(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    op: ComparisonType,
) {
    let null_aware = matches!(op, ComparisonType::DistinctFrom | ComparisonType::NotDistinctFrom);
    if !null_aware {
        executor::binary::<T, T, bool>(left, right, result, count, |a, b| {
            op.evaluate(false, false, || a.duck_cmp(&b))
        });
        return;
    }
    let rows = if all_constant(&[left, right]) { 1 } else { count };
    let (lu, ru) = (left.to_unified(count), right.to_unified(count));
    let (ld, rd) = (lu.data::<T>(), ru.data::<T>());
    result.prepare_flat(rows);
    let out = result.data_mut::<bool>();
    for (i, slot) in out.iter_mut().enumerate().take(rows) {
        let (li, ri) = (lu.sel.get(i), ru.sel.get(i));
        let (lnull, rnull) = (!lu.validity.is_valid(li), !ru.validity.is_valid(ri));
        *slot = op.evaluate(lnull, rnull, || ld[li].duck_cmp(&rd[ri]));
    }
    if rows == 1 && count != 1 {
        result.set_constant();
    }
}

fn compare_strings(left: &Vector, right: &Vector, result: &mut Vector, count: usize, op: ComparisonType) {
    let null_aware = matches!(op, ComparisonType::DistinctFrom | ComparisonType::NotDistinctFrom);
    // a column with a constant that is not NULL: on the strings' lengths and leading bytes
    if !null_aware {
        let constant = |v: &Vector| v.vector_type() == VectorType::Constant;
        let sides = match (constant(left), constant(right)) {
            (false, true) => Some((left, right, false)),
            (true, false) => Some((right, left, true)),
            _ => None,
        };
        if let Some((column, value, swapped)) = sides {
            let value = value.to_unified(1);
            if value.is_valid(0) {
                let value = value.str_at(0);
                match op {
                    ComparisonType::Equal | ComparisonType::NotEqual => {
                        executor::equals_str(column, value, result, count, op == ComparisonType::Equal);
                    }
                    _ => executor::order_str(column, value, result, count, |order| {
                        op.evaluate(false, false, || if swapped { order.reverse() } else { order })
                    }),
                }
                return;
            }
        }
    }
    if !null_aware {
        executor::binary_str::<bool>(left, right, result, count, |a, b| {
            op.evaluate(false, false, || a.cmp(b))
        });
        return;
    }
    let rows = if all_constant(&[left, right]) { 1 } else { count };
    let (lu, ru) = (left.to_unified(count), right.to_unified(count));
    result.prepare_flat(rows);
    let out = result.data_mut::<bool>();
    for (i, slot) in out.iter_mut().enumerate().take(rows) {
        let (li, ri) = (lu.sel.get(i), ru.sel.get(i));
        let (lnull, rnull) = (!lu.validity.is_valid(li), !ru.validity.is_valid(ri));
        *slot = op.evaluate(lnull, rnull, || lu.str_at(i).cmp(ru.str_at(i)));
    }
    if rows == 1 && count != 1 {
        result.set_constant();
    }
}

/// A comparison of a dictionary vector with a constant, on the entries of the dictionary rather than
/// on every row (`ExpressionExecutor` on dictionary vectors): the result is a dictionary of booleans.
fn compare_dictionary(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    op: ComparisonType,
) -> Result<bool> {
    use pintaildb_common::vector::VectorType;
    let constant = |v: &Vector| v.vector_type() == VectorType::Constant;
    let (dictionary, left_is_dictionary) = match (left.dictionary(), right.dictionary()) {
        (Some(d), None) if constant(right) => (d, true),
        (None, Some(d)) if constant(left) => (d, false),
        _ => return Ok(false),
    };
    let (sel, child) = dictionary;
    if child.vector_type() != VectorType::Flat {
        return Ok(false);
    }
    let entries = child.capacity();
    if entries >= count {
        return Ok(false);
    }
    let mut on_entries = Vector::new(LogicalType::BOOLEAN, entries);
    if left_is_dictionary {
        compare(child, right, &mut on_entries, entries, op)?;
    } else {
        compare(left, child, &mut on_entries, entries, op)?;
    }
    on_entries.flatten(entries);
    on_entries.slice(sel, count);
    *result = on_entries;
    Ok(true)
}

/// [`compare_dictionary`] of strings of the rows of a join's build side with a constant, which are compared once for
/// all the chunks that have them: the result is a dictionary of booleans by build row.
fn compare_joined_strings(
    left: &Vector,
    right: &Vector,
    result: &mut Vector,
    count: usize,
    op: ComparisonType,
) -> Result<bool> {
    let (input, constant, left_is_input) = match (left.dictionary_hashes(), right.dictionary_hashes()) {
        (Some(input), None) if right.vector_type() == VectorType::Constant => (input, right, true),
        (None, Some(input)) if left.vector_type() == VectorType::Constant => (input, left, false),
        _ => return Ok(false),
    };
    let (sel, child, cache) = input;
    let value = constant.to_unified(1);
    if child.logical_type().id() != LogicalTypeId::Varchar
        || constant.logical_type().id() != LogicalTypeId::Varchar
        || !value.is_valid(0)
        || !cache.worth_deriving(count)
    {
        return Ok(false);
    }
    // the operator and the side, in a byte no name of a type starts with, then the constant
    let mut name = vec![(op as u8) << 1 | u8::from(left_is_input)];
    name.extend_from_slice(value.str_at(0));
    let derived = cache.derived(&name, || {
        let mut values = Vector::new(LogicalType::BOOLEAN, cache.rows().max(1));
        if left_is_input {
            compare_strings(child, constant, &mut values, cache.rows(), op);
        } else {
            compare_strings(constant, child, &mut values, cache.rows(), op);
        }
        Ok(values)
    })?;
    let Some((values, cache)) = derived else {
        return Ok(false);
    };
    *result = values;
    result.slice(sel, count);
    result.set_dictionary_hashes(cache);
    Ok(true)
}

/// A cast of integers of the rows of a join's build side to other integers, done once per build row for all the chunks
/// that have them, so that they still are known by their build row after it (the groups of an aggregate). `None` where it
/// fails for a build row, which may be one that no row asks for: then the rows are cast as they come.
fn cast_joined_integers(source: &Vector, ty: &LogicalType, count: usize, mode: CastMode) -> Result<Option<Vector>> {
    let integer = |ty: &LogicalType| {
        use LogicalTypeId::*;
        matches!(
            ty.id(),
            TinyInt | SmallInt | Integer | BigInt | UTinyInt | USmallInt | UInteger | UBigInt
        )
    };
    let Some((sel, child, cache)) = source.dictionary_hashes() else {
        return Ok(None);
    };
    if !integer(source.logical_type()) || !integer(ty) || !cache.worth_deriving(count) {
        return Ok(None);
    }
    // a byte that no other name starts with, then the mode and the type
    let name = format!("\u{11}{} {ty:?}", matches!(mode, CastMode::Try));
    let derived = cache.derived(name.as_bytes(), || {
        let mut values = Vector::new(ty.clone(), cache.rows().max(1));
        Ok(match cast_vector(child, &mut values, cache.rows(), mode) {
            Ok(()) => values,
            // stands for the failure, so that the next chunk does not try again
            Err(_) => Vector::constant_null(ty.clone()),
        })
    })?;
    Ok(derived
        .filter(|(values, _)| values.vector_type() == VectorType::Flat)
        .map(|(mut values, cache)| {
            values.slice(sel, count);
            values.set_dictionary_hashes(cache);
            values
        }))
}

/// `expr`, a call of `function`, of one column of the rows of a join's build side and constants: the function runs once
/// per build row for all the chunks that have them (`ExecuteFunctionState::output_dictionary`). `None` for other
/// arguments, and for a function that can fail, which must only see the rows that are asked for, or that gives
/// something else each time.
fn function_of_joined_rows(
    expr: &BoundExpr,
    function: &crate::function::ScalarFunction,
    arguments: &DataChunk,
) -> Result<Option<Vector>> {
    let mut input = None;
    for (at, argument) in arguments.columns().iter().enumerate() {
        match argument.dictionary_hashes() {
            Some(joined) if input.is_none() => input = Some((at, joined)),
            None if argument.vector_type() == VectorType::Constant => {}
            _ => return Ok(None),
        }
    }
    let Some((at, (sel, child, cache))) = input else {
        return Ok(None);
    };
    let (count, rows) = (arguments.len(), cache.rows());
    let nested = matches!(
        expr.return_type.physical_type(),
        PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
    );
    if function.bound.is_some()
        || function.random.is_some()
        || function.null_on_zero
        || function.error_on_zero
        || nested
        || !cache.worth_deriving(count)
        || expr.is_volatile()
        || crate::optimizer::rewriter::can_throw(expr)
    {
        return Ok(None);
    }
    // a byte that no other name starts with, then all that the result depends on but the column
    let mut name = format!(
        "\u{10}{:p} {} {at} {:?}",
        function.function as *const (), function.name, expr.return_type
    );
    for (_, constant) in arguments.columns().iter().enumerate().filter(|&(i, _)| i != at) {
        name.push_str(&format!(" {:?} {:?}", constant.logical_type(), constant.get_value(0)));
    }
    let derived = cache.derived(name.as_bytes(), || {
        let mut columns = arguments.columns().to_vec();
        columns[at] = child.clone();
        let mut values = Vector::new(expr.return_type.clone(), rows.max(1));
        (function.function)(&DataChunk::from_columns(columns, rows), &mut values)?;
        values.flatten(rows);
        Ok(values)
    })?;
    Ok(derived.map(|(mut values, cache)| {
        values.slice(sel, count);
        values.set_dictionary_hashes(cache);
        values
    }))
}

fn compare(left: &Vector, right: &Vector, result: &mut Vector, count: usize, op: ComparisonType) -> Result<()> {
    if compare_joined_strings(left, right, result, count, op)? || compare_dictionary(left, right, result, count, op)? {
        return Ok(());
    }
    match left.physical_type() {
        PhysicalType::Bool => compare_typed::<bool>(left, right, result, count, op),
        PhysicalType::Int8 => compare_typed::<i8>(left, right, result, count, op),
        PhysicalType::Int16 => compare_typed::<i16>(left, right, result, count, op),
        PhysicalType::Int32 => compare_typed::<i32>(left, right, result, count, op),
        PhysicalType::Int64 => compare_typed::<i64>(left, right, result, count, op),
        PhysicalType::Int128 => compare_typed::<i128>(left, right, result, count, op),
        PhysicalType::UInt8 => compare_typed::<u8>(left, right, result, count, op),
        PhysicalType::UInt16 => compare_typed::<u16>(left, right, result, count, op),
        PhysicalType::UInt32 => compare_typed::<u32>(left, right, result, count, op),
        PhysicalType::UInt64 => compare_typed::<u64>(left, right, result, count, op),
        PhysicalType::UInt128 => compare_typed::<u128>(left, right, result, count, op),
        PhysicalType::Float => compare_typed::<f32>(left, right, result, count, op),
        PhysicalType::Double => compare_typed::<f64>(left, right, result, count, op),
        PhysicalType::Interval => compare_typed::<pintaildb_common::types::Interval>(left, right, result, count, op),
        // BIT by its bits, VARIANT by what it holds (`variant_comparator`)
        PhysicalType::Varchar if matches!(left.logical_type().id(), LogicalTypeId::Bit | LogicalTypeId::Variant) => {
            return compare_nested(left, right, result, count, op);
        }
        PhysicalType::Varchar => compare_strings(left, right, result, count, op),
        PhysicalType::List | PhysicalType::Struct | PhysicalType::Array => {
            return compare_nested(left, right, result, count, op);
        }
        other => {
            return Err(crate::unported(format!("comparisons of {other} values")));
        }
    }
    Ok(())
}

/// `VectorOperations::NestedEquals` and friends: inside of a nested value NULLs equal each other
/// and sort last, which is what the bytes of a sort key compare like.
fn compare_nested(left: &Vector, right: &Vector, result: &mut Vector, count: usize, op: ComparisonType) -> Result<()> {
    let null_aware = matches!(op, ComparisonType::DistinctFrom | ComparisonType::NotDistinctFrom);
    let modifiers = OrderModifiers {
        order: OrderType::Ascending,
        nulls: NullOrder::NullsLast,
    };
    if !null_aware && left.logical_type().id() == LogicalTypeId::Union && !JOIN_CONDITION.with(|c| c.get()) {
        return compare_unions(left, right, result, count, op);
    }
    let left_keys = create_sort_keys(&[(left, modifiers)], count)?;
    let right_keys = create_sort_keys(&[(right, modifiers)], count)?;
    let (lu, ru) = (left.to_unified(count), right.to_unified(count));
    result.prepare_flat(count.max(1));
    for i in 0..count {
        let (lnull, rnull) = (
            !lu.validity.is_valid(lu.sel.get(i)),
            !ru.validity.is_valid(ru.sel.get(i)),
        );
        if !null_aware && (lnull || rnull) {
            result.set_null(i, true);
            continue;
        }
        result.data_mut::<bool>()[i] = op.evaluate(lnull, rnull, || left_keys[i].cmp(&right_keys[i]));
    }
    Ok(())
}

thread_local! {
    /// Whether a join's condition is being evaluated: joins match UNIONs as the row matcher does,
    /// by the whole value, not with `UnionComparator`'s NULL members.
    static JOIN_CONDITION: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

/// Runs `f` as the evaluation of a join condition.
pub fn as_join_condition<T>(f: impl FnOnce() -> T) -> T {
    let before = JOIN_CONDITION.with(|c| c.replace(true));
    let result = f();
    JOIN_CONDITION.with(|c| c.set(before));
    result
}

/// `UnionComparator` of an SQL comparison: different tags compare as the tags, and the same tag
/// as that member, which is NULL when the member is.
fn compare_unions(left: &Vector, right: &Vector, result: &mut Vector, count: usize, op: ComparisonType) -> Result<()> {
    let modifiers = OrderModifiers {
        order: OrderType::Ascending,
        nulls: NullOrder::NullsLast,
    };
    let (mut left, mut right) = (left.clone(), right.clone());
    left.flatten(count);
    right.flatten(count);
    let (lu, ru) = (left.to_unified(count), right.to_unified(count));
    let (lchildren, rchildren) = (left.struct_children(), right.struct_children());
    let (ltags, rtags) = (lchildren[0].to_unified(count), rchildren[0].to_unified(count));
    // the sort keys of each member on either side, made when a row first needs them
    type MemberKeys = Option<(Vec<Vec<u8>>, Vec<Vec<u8>>)>;
    let mut member_keys: Vec<MemberKeys> = vec![None; lchildren.len()];
    result.prepare_flat(count.max(1));
    for i in 0..count {
        if !lu.validity.is_valid(lu.sel.get(i)) || !ru.validity.is_valid(ru.sel.get(i)) {
            result.set_null(i, true);
            continue;
        }
        let ltag = ltags.data::<u8>()[ltags.sel.get(i)];
        let rtag = rtags.data::<u8>()[rtags.sel.get(i)];
        if ltag != rtag {
            result.data_mut::<bool>()[i] = op.evaluate(false, false, || ltag.cmp(&rtag));
            continue;
        }
        let member = usize::from(ltag) + 1;
        let (lm, rm) = (lchildren[member].to_unified(count), rchildren[member].to_unified(count));
        if !lm.validity.is_valid(lm.sel.get(i)) || !rm.validity.is_valid(rm.sel.get(i)) {
            result.set_null(i, true);
            continue;
        }
        if member_keys[member].is_none() {
            member_keys[member] = Some((
                create_sort_keys(&[(&lchildren[member], modifiers)], count)?,
                create_sort_keys(&[(&rchildren[member], modifiers)], count)?,
            ));
        }
        let (lk, rk) = member_keys[member].as_ref().expect("computed");
        result.data_mut::<bool>()[i] = op.evaluate(false, false, || lk[i].cmp(&rk[i]));
    }
    Ok(())
}

/// Three-valued AND/OR over BOOLEAN vectors (`ExecuteConjunction`).
fn conjunction(children: &[Vector], and: bool, count: usize) -> Vector {
    let refs: Vec<&Vector> = children.iter().collect();
    let rows = if all_constant(&refs) { 1 } else { count };
    let unified: Vec<_> = children.iter().map(|c| c.to_unified(count)).collect();
    let mut result = Vector::new(LogicalType::BOOLEAN, rows.max(1));
    let mut nulls = Vec::new();
    {
        let out = result.data_mut::<bool>();
        for (i, slot) in out.iter_mut().enumerate().take(rows) {
            // AND: false wins over NULL, NULL over true; OR: true wins over NULL, NULL over false
            let mut saw_null = false;
            let mut decided = false;
            for u in &unified {
                let idx = u.sel.get(i);
                if !u.validity.is_valid(idx) {
                    saw_null = true;
                } else if u.data::<bool>()[idx] != and {
                    decided = true;
                    break;
                }
            }
            if decided {
                *slot = !and;
            } else if saw_null {
                nulls.push(i);
            } else {
                *slot = and;
            }
        }
    }
    nulls.into_iter().for_each(|i| result.set_null(i, true));
    if rows == 1 && count != 1 {
        result.set_constant();
    }
    result
}

/// An OR of `x = constant` with the same `x` (how `x IN (...)` binds): `x` is evaluated once and
/// compared with each constant, instead of once per comparison (C++ evaluates `IN` with its input once).
/// A string of at most 15 bytes as one integer: its length in the low byte and its bytes above it, so that two
/// such strings are equal when their integers are.
#[inline]
fn pack_short_string(bytes: &[u8]) -> Option<u128> {
    if bytes.len() > 15 {
        return None;
    }
    let mut word = [0u8; 16];
    word[0] = bytes.len() as u8;
    word[1..=bytes.len()].copy_from_slice(bytes);
    Some(u128::from_le_bytes(word))
}

fn execute_in_list(children: &[BoundExpr], input: &DataChunk, count: usize) -> Result<Option<Vector>> {
    use pintaildb_parser::ast::ComparisonOp;
    if children.len() < 2 {
        return Ok(None);
    }
    let mut left_text: Option<String> = None;
    let mut constants = Vec::with_capacity(children.len());
    for child in children {
        let BoundExprKind::Comparison {
            op: ComparisonOp::Equal,
            left,
            right,
        } = &child.kind
        else {
            return Ok(None);
        };
        let BoundExprKind::Constant(_) = right.kind else {
            return Ok(None);
        };
        if left.is_volatile() || matches!(left.kind, BoundExprKind::Reference(_) | BoundExprKind::Constant(_)) {
            // nothing to save on a column itself
            return Ok(None);
        }
        let text = format!("{left:?}");
        match &left_text {
            Some(first) if *first != text => return Ok(None),
            Some(_) => {}
            None => left_text = Some(text),
        }
        constants.push((right.as_ref(), child.return_type.clone()));
    }
    let BoundExprKind::Comparison { left, .. } = &children[0].kind else {
        return Ok(None);
    };
    let value = execute(left, input)?;
    if value.logical_type().id() == LogicalTypeId::SqlNull {
        return Ok(None);
    }
    if value.physical_type() == PhysicalType::Varchar && value.logical_type().id() == LogicalTypeId::Varchar {
        // strings: each row against the constants, in one pass over the rows
        let mut strings: Vec<Vec<u8>> = Vec::with_capacity(constants.len());
        for (constant, _) in &constants {
            let BoundExprKind::Constant(constant) = &constant.kind else {
                unreachable!("looked at above")
            };
            if constant.is_null() || *constant.logical_type() != *value.logical_type() {
                return Ok(None);
            }
            let vector = Vector::constant(constant);
            match vector.str_at(0) {
                Some(bytes) => strings.push(bytes.to_vec()),
                None => return Ok(None),
            }
        }
        let rows = if all_constant(&[&value]) { 1 } else { count };
        let unified = value.to_unified(rows);
        let mut result = Vector::new(LogicalType::BOOLEAN, rows.max(1));
        let mut nulls = Vec::new();
        // constants of up to 15 bytes as their length and bytes in one integer, which a row's string of that size
        // is compared with: no call to compare bytes for each constant of each row
        let packed: Option<Vec<u128>> = strings.iter().map(|s| pack_short_string(s)).collect();
        {
            let out = result.data_mut::<bool>();
            for (row, slot) in out.iter_mut().enumerate().take(rows) {
                if unified.is_valid(row) {
                    let string = unified.str_at(row);
                    *slot = match (&packed, pack_short_string(string)) {
                        (Some(packed), Some(key)) => packed.contains(&key),
                        // a longer string is none of the constants when they are all short
                        (Some(_), None) => false,
                        (None, _) => strings.iter().any(|s| s.as_slice() == string),
                    };
                } else {
                    nulls.push(row);
                }
            }
        }
        nulls.into_iter().for_each(|row| result.set_null(row, true));
        if rows == 1 && count != 1 {
            result.set_constant();
        }
        return Ok(Some(result));
    }
    let mut results = Vec::with_capacity(constants.len());
    for (constant, return_type) in constants {
        let constant = execute(constant, input)?;
        if constant.logical_type() != value.logical_type() {
            return Ok(None);
        }
        let mut result = Vector::new(return_type, count.max(1));
        compare(&value, &constant, &mut result, count, ComparisonType::Equal)?;
        results.push(result);
    }
    Ok(Some(conjunction(&results, false, count)))
}

/// `IS NULL` / `IS NOT NULL`: never NULL themselves.
fn null_check(input: &Vector, count: usize, is_null: bool) -> Vector {
    let constant = input.vector_type() == VectorType::Constant;
    let rows = if constant { 1 } else { count };
    let u = input.to_unified(count);
    let mut result = Vector::new(LogicalType::BOOLEAN, rows.max(1));
    {
        let out = result.data_mut::<bool>();
        for (i, slot) in out.iter_mut().enumerate().take(rows) {
            *slot = u.validity.is_valid(u.sel.get(i)) != is_null;
        }
    }
    if constant && count != 1 {
        result.set_constant();
    }
    result
}

/// The rows of `input` listed in `rows`.
pub(super) fn slice_rows(input: &DataChunk, rows: &[u32]) -> DataChunk {
    let mut chunk = input.clone();
    if rows.len() != input.len() {
        chunk.slice(&SelectionVector::from_vec(rows.to_vec()), rows.len());
    }
    chunk
}

/// Writes `source[i]` to `result[rows[i]]`.
fn scatter(source: &Vector, rows: &[u32], result: &mut Vector) -> Result<()> {
    if source.logical_type() == result.logical_type()
        && result.vector_type() == pintaildb_common::vector::VectorType::Flat
    {
        let u = source.to_unified(rows.len());
        macro_rules! typed {
            ($t:ty) => {{
                let data = u.data::<$t>();
                if !source.is_constant_null() {
                    let values = result.data_mut::<$t>();
                    match u.sel.indices() {
                        Some(indices) => {
                            for (&row, &index) in rows.iter().zip(&indices[..rows.len()]) {
                                values[row as usize] = data[index as usize];
                            }
                        }
                        None => {
                            for (i, &row) in rows.iter().enumerate() {
                                values[row as usize] = data[u.sel.get(i)];
                            }
                        }
                    }
                }
                if !u.validity.all_valid() {
                    let valid = result.validity_mut().entries_mut();
                    for (i, &row) in rows.iter().enumerate() {
                        let null = u64::from(!u.validity.is_valid(u.sel.get(i)));
                        valid[row as usize / 64] &= !(null << (row % 64));
                    }
                }
                return Ok(());
            }};
        }
        match source.physical_type() {
            PhysicalType::Bool => typed!(bool),
            PhysicalType::Int8 => typed!(i8),
            PhysicalType::Int16 => typed!(i16),
            PhysicalType::Int32 => typed!(i32),
            PhysicalType::Int64 => typed!(i64),
            PhysicalType::Int128 => typed!(i128),
            PhysicalType::UInt8 => typed!(u8),
            PhysicalType::UInt16 => typed!(u16),
            PhysicalType::UInt32 => typed!(u32),
            PhysicalType::UInt64 => typed!(u64),
            PhysicalType::UInt128 => typed!(u128),
            PhysicalType::Float => typed!(f32),
            PhysicalType::Double => typed!(f64),
            PhysicalType::Interval => typed!(Interval),
            PhysicalType::Struct | PhysicalType::Array | PhysicalType::List => {
                return scatter_nested(source, rows, result);
            }
            PhysicalType::Varchar => {
                result.scatter_strs(source, rows);
                return Ok(());
            }
            _ => {}
        }
    }
    for (i, &row) in rows.iter().enumerate() {
        result.set_value(row as usize, &source.get_value(i))?;
    }
    Ok(())
}

/// [`scatter`] of STRUCTs, ARRAYs, LISTs and what is stored as they are (`ExpressionExecutor::FillSwitch`): the fields
/// and elements of the rows that are not NULL are scattered or appended as vectors.
fn scatter_nested(source: &Vector, rows: &[u32], result: &mut Vector) -> Result<()> {
    let mut flat;
    let (sel, base) = match (source.dictionary(), source.vector_type()) {
        (Some((sel, base)), _) if base.vector_type() == VectorType::Flat => (sel, base),
        (None, VectorType::Constant) => (&SelectionVector::Zero, source),
        (None, VectorType::Flat) => (&SelectionVector::Identity, source),
        _ => {
            flat = source.clone();
            flat.flatten(rows.len());
            (&SelectionVector::Identity, &flat)
        }
    };
    // the rows of `base` that are not NULL, and where in `result` they go
    let validity = base.validity();
    let (mut from, mut to) = (Vec::with_capacity(rows.len()), Vec::with_capacity(rows.len()));
    let mut nulls = Vec::new();
    for (i, &row) in rows.iter().enumerate() {
        let at = sel.get(i);
        if validity.is_valid(at) {
            from.push(at as u32);
            to.push(row);
        } else {
            nulls.push(row);
        }
    }
    set_nulls(result, &nulls);
    if to.is_empty() {
        return Ok(());
    }
    match base.physical_type() {
        PhysicalType::Struct => {
            let sel = SelectionVector::from_vec(from);
            for (field, target) in base.struct_children().iter().zip(result.struct_children_mut()) {
                let mut field = field.clone();
                field.slice(&sel, to.len());
                scatter(&field, &to, target)?;
            }
        }
        PhysicalType::Array => {
            let size = base.logical_type().array_size().expect("ARRAY has a size");
            let to = array_elements(&to, size);
            let mut child = base.array_child().clone();
            child.slice(&SelectionVector::from_vec(array_elements(&from, size)), to.len());
            scatter(&child, &to, result.array_child_mut())?;
        }
        _ => scatter_lists(base, &from, &to, result),
    }
    Ok(())
}

/// The places of the elements of the ARRAYs `rows`, `size` for each.
fn array_elements(rows: &[u32], size: u32) -> Vec<u32> {
    let rows = rows.iter();
    rows.flat_map(|&row| row * size..(row + 1) * size).collect()
}

/// Makes `rows` of a flat vector NULL, and with them their fields and the elements of an ARRAY ([`Vector::set_null`]).
fn set_nulls(result: &mut Vector, rows: &[u32]) {
    if rows.is_empty() {
        return;
    }
    let valid = result.validity_mut().entries_mut();
    for &row in rows {
        valid[row as usize / 64] &= !(1 << (row % 64));
    }
    match result.physical_type() {
        PhysicalType::Struct => {
            let fields = result.struct_children_mut().iter_mut();
            fields.for_each(|field| set_nulls(field, rows));
        }
        PhysicalType::Array => {
            let size = result.logical_type().array_size().expect("ARRAY has a size");
            set_nulls(result.array_child_mut(), &array_elements(rows, size));
        }
        _ => {}
    }
}

/// Writes the lists `from[i]` of `base`, none of them NULL, to `result[to[i]]`, their elements after those `result` has.
fn scatter_lists(base: &Vector, from: &[u32], to: &[u32], result: &mut Vector) {
    let entries = base.data::<ListEntry>();
    let (child, size) = (base.list_child(), base.list_size());
    let used: u64 = from.iter().map(|&at| entries[at as usize].length).sum();
    let start = result.list_size();
    // most of the elements are used, or some of them many times: they are taken as they lie, all of them, and shared
    // if they are the first. Otherwise only those in use are copied
    let whole = used as usize >= size / 2;
    if used == 0 {
        // (an entry of no elements may be anywhere)
    } else if whole && start == 0 && child.vector_type() == VectorType::Flat {
        *result.list_child_mut() = child.clone();
        result.set_list_size(size);
    } else if whole {
        result.set_list_size(start + size);
        result
            .list_child_mut()
            .copy_range_from(child, 0, size, start, StringCopy::Reference);
    } else {
        let mut elements = Vec::with_capacity(used as usize);
        for &at in from {
            let entry = entries[at as usize];
            elements.extend(entry.offset as u32..(entry.offset + entry.length) as u32);
        }
        let sel = SelectionVector::from_vec(elements);
        result.set_list_size(start + used as usize);
        let target = result.list_child_mut();
        target.copy_from(child, &sel, used as usize, start, StringCopy::Reference);
    }
    let mut next = start as u64;
    let out = result.data_mut::<ListEntry>();
    for (&at, &row) in from.iter().zip(to) {
        let entry = entries[at as usize];
        out[row as usize] = if entry.length == 0 {
            ListEntry::default()
        } else if whole {
            ListEntry::new(start as u64 + entry.offset, entry.length)
        } else {
            ListEntry::new(next, entry.length)
        };
        next += entry.length;
    }
}

/// `ExecuteExpression(BoundCaseExpression)`: rows go to the first check that holds, and each
/// THEN only sees its own rows.
fn execute_case(
    checks: &[(BoundExpr, BoundExpr)],
    else_expr: &BoundExpr,
    return_type: &LogicalType,
    input: &DataChunk,
) -> Result<Vector> {
    // one condition between columns and constants, which can be read for every row: the rows of the one are written
    // over those of the other
    let simple = |expr: &BoundExpr| {
        matches!(expr.kind, BoundExprKind::Reference(_) | BoundExprKind::Constant(_))
            && expr.return_type == *return_type
    };
    if let [(when, then)] = checks
        && simple(then)
        && simple(else_expr)
        && !matches!(
            return_type.physical_type(),
            PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
        )
    {
        let (selected, count) = select(when, input)?;
        if count == input.len() {
            return execute(then, input);
        }
        let otherwise = execute(else_expr, input)?;
        if count == 0 {
            return Ok(otherwise);
        }
        let mut result = Vector::new(return_type.clone(), input.len());
        result.copy_range_from(&otherwise, 0, input.len(), 0, StringCopy::Reference);
        let rows: Vec<u32> = (0..count).map(|i| selected.get(i) as u32).collect();
        // a value may take the place of a NULL
        if !result.validity().all_valid() {
            rows.iter()
                .for_each(|&row| result.validity_mut().set_valid(row as usize));
        }
        let mut values = execute(then, input)?;
        values.slice(&selected, count);
        scatter(&values, &rows, &mut result)?;
        return Ok(result);
    }
    let mut result = Vector::new(return_type.clone(), input.len().max(1));
    let mut remaining: Vec<u32> = (0..input.len() as u32).collect();
    for (when, then) in checks {
        if remaining.is_empty() {
            break;
        }
        let rows = slice_rows(input, &remaining);
        let (selected, count) = select(when, &rows)?;
        let mut matched = Vec::with_capacity(count);
        let mut positions = Vec::with_capacity(count);
        for i in 0..count {
            matched.push(remaining[selected.get(i)]);
            positions.push(selected.get(i) as u32);
        }
        if !matched.is_empty() {
            let values = execute(then, &slice_rows(&rows, &positions))?;
            if matched.len() == input.len() && values.logical_type() == return_type {
                return Ok(values);
            }
            scatter(&values, &matched, &mut result)?;
            // the rows chosen are at `positions` of `remaining`, in order
            let mut keep = vec![true; remaining.len()];
            for &position in &positions {
                keep[position as usize] = false;
            }
            let mut position = 0;
            remaining.retain(|_| {
                position += 1;
                keep[position - 1]
            });
        }
    }
    if !remaining.is_empty() {
        let values = execute(else_expr, &slice_rows(input, &remaining))?;
        if remaining.len() == input.len() && values.logical_type() == return_type {
            return Ok(values);
        }
        scatter(&values, &remaining, &mut result)?;
    }
    Ok(result)
}

/// The result of a subquery for correlated values with this key, which runs the first time
/// something asks. An error stays too: TRY runs a failed chunk again.
fn subquery_result(subquery: &BoundSubquery, key: &[u8], values: &[Value]) -> Arc<Result<SubqueryResult>> {
    if values.is_empty() {
        // an uncorrelated subquery runs once, while the threads of a parallel pipeline that ask for
        // it at the same time wait. While it runs, this thread must take no other task, which could ask for
        // the same lock (`workers::on_own_threads`)
        let mut results = subquery.results.lock();
        if let Some(result) = results.get(key) {
            return result.clone();
        }
        let threads = crate::execution::temporary::current().threads();
        let result = Arc::new(crate::execution::workers::on_own_threads(threads, || {
            run_subquery(subquery, values)
        }));
        results.insert(key.to_vec(), result.clone());
        return result;
    }
    let cached = !subquery.volatile;
    if cached && let Some(result) = subquery.results.lock().get(key) {
        return result.clone();
    }
    let result = Arc::new(run_subquery(subquery, values));
    if cached {
        subquery.results.lock().insert(key.to_vec(), result.clone());
    }
    result
}

fn run_subquery(subquery: &BoundSubquery, values: &[Value]) -> Result<SubqueryResult> {
    stack::with_levels(subquery.levels, || run_subquery_inner(subquery, values))
}

fn run_subquery_inner(subquery: &BoundSubquery, values: &[Value]) -> Result<SubqueryResult> {
    let mut plan = subquery.plan.clone();
    if !values.is_empty() {
        let columns: Vec<_> = subquery
            .correlated
            .iter()
            .copied()
            .zip(values.iter().cloned())
            .collect();
        plan.substitute_columns(&columns);
    }
    // a subquery that runs once has the threads of the query; one that runs per row does not
    let collection = if values.is_empty() {
        crate::execution::run_plan_on_threads(plan)?
    } else {
        run_plan(plan)?
    };
    let mut result = SubqueryResult {
        rows: collection.len() as u64,
        first: None,
        keys: HashSet::new(),
        bounds: None,
        has_null: false,
        rows_values: Vec::new(),
    };
    let modifiers = OrderModifiers {
        order: OrderType::Ascending,
        nulls: NullOrder::NullsLast,
    };
    for index in 0..collection.chunk_count() {
        let chunk = collection.chunk(index);
        let column = chunk.column(0);
        if result.first.is_none() && !chunk.is_empty() {
            result.first = Some(column.get_value(0));
        }
        if !matches!(subquery.kind, SubqueryKind::Any(_)) {
            continue;
        }
        if subquery.row {
            result
                .rows_values
                .extend((0..chunk.len()).map(|row| column.get_value(row)));
        }
        let u = column.to_unified(chunk.len());
        let keys = create_sort_keys(&[(column, modifiers)], chunk.len())?;
        for (row, key) in keys.into_iter().enumerate() {
            if u.validity.is_valid(u.sel.get(row)) {
                result.keys.insert(key);
            } else {
                result.has_null = true;
            }
        }
    }
    result.bounds = result.keys.iter().min().cloned().zip(result.keys.iter().max().cloned());
    Ok(result)
}

/// `MarkJoinRowComparison::CompareEquality`: whether two rows are equal under SQL's three-valued
/// logic, `None` for unknown: a pair of columns that differs decides, else a NULL leaves it open.
fn row_equals(left: &Value, right: &Value) -> Option<bool> {
    let (ValueData::Struct(left), ValueData::Struct(right)) = (left.data(), right.data()) else {
        return None;
    };
    let mut unknown = false;
    for (l, r) in left.iter().zip(right) {
        if l.is_null() || r.is_null() {
            unknown = true;
        } else if l != r {
            return Some(false);
        }
    }
    (!unknown).then_some(true)
}

/// `row op ANY (...)` of a row subquery, for `=` and `<>`: `None` for NULL.
fn any_row_matches(result: &SubqueryResult, op: ComparisonOp, child: &Value) -> Option<bool> {
    let mut unknown = child.is_null();
    for row in &result.rows_values {
        let equal = if row.is_null() || child.is_null() {
            None
        } else {
            row_equals(child, row)
        };
        match equal.map(|equal| equal == (op == ComparisonOp::Equal)) {
            Some(true) => return Some(true),
            Some(false) => {}
            None => unknown = true,
        }
    }
    (!unknown).then_some(false)
}

/// `x op ANY (...)` for a value with sort key `key`: `None` for NULL.
fn any_matches(result: &SubqueryResult, op: ComparisonOp, key: &[u8]) -> Option<bool> {
    let found = result.bounds.as_ref().is_some_and(|(least, greatest)| match op {
        ComparisonOp::Equal => result.keys.contains(key),
        // one of two different values differs from any
        ComparisonOp::NotEqual => least != greatest || least != key,
        ComparisonOp::LessThan => key < greatest.as_slice(),
        ComparisonOp::LessThanOrEqual => key <= greatest.as_slice(),
        ComparisonOp::GreaterThan => key > least.as_slice(),
        _ => key >= least.as_slice(),
    });
    if found {
        Some(true)
    } else if result.has_null {
        None
    } else {
        Some(false)
    }
}

pub(crate) const MULTIPLE_ROWS: &str = "More than one row returned by a subquery used as an expression - scalar subqueries can \
                             only return a single row.\n\nUse \"SET scalar_subquery_error_on_multiple_rows=false\" to \
                             revert to previous behavior of returning a random row.";

/// What one row of the query gets from a subquery. `key` is the sort key of ANY's child, and
/// `None` if that is NULL.
fn subquery_value(
    subquery: &BoundSubquery,
    result: &SubqueryResult,
    key: Option<&[u8]>,
    return_type: &LogicalType,
) -> Result<Value> {
    Ok(match subquery.kind {
        SubqueryKind::Scalar => {
            if result.rows > 1 && subquery.error_on_multiple_rows {
                return Err(Error::new(ErrorKind::InvalidInput, MULTIPLE_ROWS));
            }
            result.first.clone().unwrap_or_else(|| Value::null(return_type.clone()))
        }
        SubqueryKind::Exists => Value::boolean(result.rows > 0),
        // ANY over nothing is false, even for NULL
        SubqueryKind::Any(_) if result.rows == 0 => Value::boolean(false),
        SubqueryKind::Any(op) => match key.and_then(|key| any_matches(result, op, key)) {
            Some(answer) => Value::boolean(answer),
            None => Value::null(LogicalType::BOOLEAN),
        },
    })
}

/// `PlanSubquery`, for what it computes.
fn execute_subquery(
    subquery: &BoundSubquery,
    child: Option<&BoundExpr>,
    correlated: &[BoundExpr],
    return_type: &LogicalType,
    input: &DataChunk,
) -> Result<Vector> {
    let count = input.len();
    let modifiers = OrderModifiers {
        order: OrderType::Ascending,
        nulls: NullOrder::NullsLast,
    };
    if correlated.is_empty() && child.is_none() {
        let result = subquery_result(subquery, &[], &[]);
        let result = result.as_ref().as_ref().map_err(Clone::clone)?;
        return Ok(Vector::constant(&subquery_value(subquery, result, None, return_type)?));
    }
    if let (true, Some(child), SubqueryKind::Any(op)) = (correlated.is_empty(), child, subquery.kind) {
        return execute_any(subquery, op, child, input);
    }
    let columns = correlated
        .iter()
        .map(|c| execute(c, input))
        .collect::<Result<Vec<_>>>()?;
    let keyed: Vec<_> = columns.iter().map(|c| (c, modifiers)).collect();
    let row_keys = create_sort_keys(&keyed, count)?;
    let child_values = child.map(|c| execute(c, input)).transpose()?;
    let child_keys = child_values
        .as_ref()
        .map(|values| create_sort_keys(&[(values, modifiers)], count))
        .transpose()?;
    let child_format = child_values.as_ref().map(|values| values.to_unified(count));
    let mut output = Vector::new(return_type.clone(), count.max(1));
    output.prepare_flat(count.max(1));
    for (row, key) in row_keys.iter().enumerate() {
        let values: Vec<Value> = columns.iter().map(|c| c.get_value(row)).collect();
        let result = subquery_result(subquery, key, &values);
        let result = result.as_ref().as_ref().map_err(Clone::clone)?;
        let child_key = match (&child_keys, &child_format) {
            (Some(keys), Some(format)) if format.validity.is_valid(format.sel.get(row)) => Some(keys[row].as_slice()),
            _ => None,
        };
        let value = match (subquery.kind, &child_values) {
            (SubqueryKind::Any(op @ (ComparisonOp::Equal | ComparisonOp::NotEqual)), Some(values))
                if subquery.row && result.rows > 0 =>
            {
                match any_row_matches(result, op, &values.get_value(row)) {
                    Some(answer) => Value::boolean(answer),
                    None => Value::null(LogicalType::BOOLEAN),
                }
            }
            _ => subquery_value(subquery, result, child_key, return_type)?,
        };
        output.set_value(row, &value)?;
    }
    Ok(output)
}

/// `child op ANY (...)` of a subquery that runs once for all rows: its result is taken once for the chunk, not for each
/// row, as the threads of the query wait for each other there.
fn execute_any(subquery: &BoundSubquery, op: ComparisonOp, child: &BoundExpr, input: &DataChunk) -> Result<Vector> {
    let count = input.len();
    let values = execute(child, input)?;
    let mut output = Vector::new(LogicalType::BOOLEAN, count.max(1));
    if count == 0 {
        return Ok(output);
    }
    let result = subquery_result(subquery, &[], &[]);
    let result = result.as_ref().as_ref().map_err(Clone::clone)?;
    // ANY over nothing is false, even for NULL
    if result.rows == 0 {
        return Ok(Vector::constant(&Value::boolean(false)));
    }
    let mut unknown = Vec::new();
    let answers = output.data_mut::<bool>();
    let mut answer = |row: usize, answer: Option<bool>| match answer {
        Some(answer) => answers[row] = answer,
        None => unknown.push(row),
    };
    if subquery.row && matches!(op, ComparisonOp::Equal | ComparisonOp::NotEqual) {
        for row in 0..count {
            answer(row, any_row_matches(result, op, &values.get_value(row)));
        }
    } else {
        let format = values.to_unified(count);
        let modifiers = OrderModifiers {
            order: OrderType::Ascending,
            nulls: NullOrder::NullsLast,
        };
        // of two different values, one differs from any
        let all_differ = op == ComparisonOp::NotEqual && result.keys.len() > 1;
        let mut keys = SortKeys::default();
        if !all_differ {
            keys.append(&[(&values, modifiers)], count)?;
        }
        for row in 0..count {
            let valid = format.validity.is_valid(format.sel.get(row));
            answer(
                row,
                match valid {
                    true if all_differ => Some(true),
                    true => any_matches(result, op, &keys[row]),
                    false => None,
                },
            );
        }
    }
    for row in unknown {
        output.set_null(row, true);
    }
    Ok(output)
}

/// `OPERATOR_TRY`: if a chunk fails, each of its rows runs by itself, and those that fail are NULL.
fn execute_try(child: &BoundExpr, return_type: &LogicalType, input: &DataChunk) -> Result<Vector> {
    match execute(child, input) {
        Ok(result) => Ok(result),
        Err(error) if error.kind == ErrorKind::Internal => Err(error),
        Err(_) => {
            let mut result = Vector::new(return_type.clone(), input.len().max(1));
            for row in 0..input.len() {
                match execute(child, &slice_rows(input, &[row as u32])) {
                    Ok(value) => result.set_value(row, &value.get_value(0))?,
                    Err(error) if error.kind == ErrorKind::Internal => return Err(error),
                    Err(_) => result.set_null(row, true),
                }
            }
            Ok(result)
        }
    }
}

/// `OPERATOR_HAS_ERROR`: whether each row's evaluation fails, as TRY finds it.
fn execute_has_error(child: &BoundExpr, input: &DataChunk) -> Result<Vector> {
    let count = input.len();
    let mut result = Vector::new(LogicalType::BOOLEAN, count.max(1));
    match execute(child, input) {
        Ok(_) => {
            for row in 0..count {
                result.set_value(row, &Value::boolean(false))?;
            }
        }
        Err(error) if error.kind == ErrorKind::Internal => return Err(error),
        Err(_) => {
            for row in 0..count {
                let failed = match execute(child, &slice_rows(input, &[row as u32])) {
                    Ok(_) => false,
                    Err(error) if error.kind == ErrorKind::Internal => return Err(error),
                    Err(_) => true,
                };
                result.set_value(row, &Value::boolean(failed))?;
            }
        }
    }
    if count == 0 {
        result.set_value(0, &Value::boolean(false))?;
    }
    Ok(result)
}

/// `OPERATOR_COALESCE`: each argument only sees the rows that are still NULL.
fn execute_coalesce(children: &[BoundExpr], return_type: &LogicalType, input: &DataChunk) -> Result<Vector> {
    let mut result = Vector::new(return_type.clone(), input.len().max(1));
    let mut remaining: Vec<u32> = (0..input.len() as u32).collect();
    for child in children {
        if remaining.is_empty() {
            break;
        }
        let mut values = execute(child, &slice_rows(input, &remaining))?;
        let unified = values.to_unified(remaining.len());
        let (mut found, mut positions, mut next) = (Vec::new(), Vec::new(), Vec::new());
        if unified.validity.all_valid() {
            // no row is left for the arguments after this one
            if remaining.len() == input.len() && values.logical_type() == return_type {
                return Ok(values);
            }
            found = std::mem::take(&mut remaining);
        } else {
            for (i, &row) in remaining.iter().enumerate() {
                if unified.is_valid(i) {
                    found.push(row);
                    positions.push(i as u32);
                } else {
                    next.push(row);
                }
            }
            values.slice(&SelectionVector::from_vec(positions), found.len());
        }
        if !found.is_empty() {
            scatter(&values, &found, &mut result)?;
        }
        remaining = next;
    }
    for row in remaining {
        result.set_null(row as usize, true);
    }
    Ok(result)
}

/// `ExpressionExecutor::Execute`: the expression's value for each of the `input` rows.
/// `ListLambdaBindData` at work: the body runs over chunks of items.
fn execute_lambda(
    kind: LambdaKind,
    list: &BoundExpr,
    initial: Option<&BoundExpr>,
    captures: &[BoundExpr],
    body: &BoundExpr,
    return_type: &LogicalType,
    input: &DataChunk,
) -> Result<Vector> {
    let count = input.len();
    let lists = execute(list, input)?;
    let initial = initial.map(|i| execute(i, input)).transpose()?;
    let captured = captures.iter().map(|c| execute(c, input)).collect::<Result<Vec<_>>>()?;
    let element = list.return_type.child_type().expect("a list").clone();
    let mut types = if kind == LambdaKind::Reduce {
        vec![return_type.clone(), element, LogicalType::BIGINT]
    } else {
        vec![element, LogicalType::BIGINT]
    };
    types.extend(captures.iter().map(|c| c.return_type.clone()));
    let mut result = Vector::new(return_type.clone(), count.max(1));
    let run = |rows: &[Vec<Value>]| -> Result<Vec<Value>> {
        let mut out = Vec::with_capacity(rows.len());
        for batch in rows.chunks(STANDARD_VECTOR_SIZE) {
            let mut chunk = DataChunk::new(&types);
            for row in batch {
                chunk.append_row(row)?;
            }
            let column = execute(body, &chunk)?;
            out.extend((0..batch.len()).map(|at| column.get_value(at)));
        }
        Ok(out)
    };
    for row in 0..count {
        let value = lists.get_value(row);
        let ValueData::List(items) = value.data() else {
            result.set_value(row, &Value::null(return_type.clone()))?;
            continue;
        };
        let capture_values: Vec<Value> = captured.iter().map(|c| c.get_value(row)).collect();
        let parameters = |item: &Value, at: usize, accumulator: Option<&Value>| {
            let mut values = Vec::with_capacity(types.len());
            values.extend(accumulator.cloned());
            values.push(item.clone());
            values.push(Value::bigint(at as i64 + 1));
            values.extend(capture_values.iter().cloned());
            values
        };
        let output = match kind {
            LambdaKind::Reduce => {
                let start = initial.as_ref().map(|i| i.get_value(row));
                let mut rest = items.iter().enumerate();
                let mut accumulator = match start {
                    Some(start) => start,
                    // the first element is the accumulator, of the accumulator's type
                    None => match rest.next() {
                        Some((_, first)) if first.logical_type() == return_type => first.clone(),
                        Some((_, first)) => super::parquet::cast_value(first, return_type)?,
                        None => {
                            return Err(Error::new(
                                ErrorKind::ParameterNotAllowed,
                                "Cannot perform list_reduce on an empty input list",
                            ));
                        }
                    },
                };
                for (at, item) in rest {
                    let step = parameters(item, at, Some(&accumulator));
                    accumulator = run(std::slice::from_ref(&step))?.remove(0);
                }
                accumulator
            }
            LambdaKind::Transform | LambdaKind::Filter => {
                let rows: Vec<Vec<Value>> = items
                    .iter()
                    .enumerate()
                    .map(|(at, item)| parameters(item, at, None))
                    .collect();
                let outputs = run(&rows)?;
                let values = if kind == LambdaKind::Transform {
                    outputs
                } else {
                    items
                        .iter()
                        .zip(outputs)
                        .filter(|(_, keep)| matches!(keep.data(), ValueData::Bool(true)))
                        .map(|(item, _)| item.clone())
                        .collect()
                };
                Value::new(return_type.clone(), ValueData::List(values))?
            }
        };
        result.set_value(row, &output)?;
    }
    Ok(result)
}

/// [`execute`] of an expression whose result, where it is a cast, goes into a buffer of `cache` that is free again
/// (`VectorCache`), with what it held written over, rather than into a new zeroed one: as a projection's casts give
/// a vector per chunk.
pub fn execute_cached(expr: &BoundExpr, input: &DataChunk, cache: &mut VectorCache) -> Result<Vector> {
    if !matches!(expr.kind, BoundExprKind::Cast { .. }) {
        return execute(expr, input);
    }
    let result = cast(expr, input, cache.take(&expr.return_type, input.len().max(1)))?;
    cache.keep(&result);
    Ok(result)
}

/// A cast `expr` of the rows of `input`, into `result`: a flat vector of its type with room for them.
fn cast(expr: &BoundExpr, input: &DataChunk, mut result: Vector) -> Result<Vector> {
    let BoundExprKind::Cast {
        child,
        try_cast,
        location,
    } = &expr.kind
    else {
        unreachable!("not a cast");
    };
    let count = input.len();
    let source = execute(child, input)?;
    let mode = if *try_cast { CastMode::Try } else { CastMode::Strict };
    if let Some(joined) = cast_joined_integers(&source, &expr.return_type, count, mode)? {
        return Ok(joined);
    }
    // `HandleCastError::AssignError`: a cast that fails names the column it casts (`cast_source`), and says
    // where it is (`CastParameters::query_location`)
    cast_vector(&source, &mut result, count, mode).map_err(|mut error| {
        if !cast_error_has_parameters(source.logical_type(), &expr.return_type) {
            return error;
        }
        if error.kind == ErrorKind::Conversion && !child.alias.is_empty() {
            error.message = format!("{} when casting from source column {}", error.message, child.alias);
        }
        match error.position {
            None => location.apply(error),
            Some(_) => error,
        }
    })?;
    Ok(result)
}

pub fn execute(expr: &BoundExpr, input: &DataChunk) -> Result<Vector> {
    match &expr.kind {
        BoundExprKind::Constant(value) => Ok(Vector::constant(value)),
        BoundExprKind::Reference(index) => Ok(input.column(*index).clone()),
        _ => stack::ensure(|| execute_nested(expr, input)),
    }
}

/// [`execute`] of an expression that can have others in it.
fn execute_nested(expr: &BoundExpr, input: &DataChunk) -> Result<Vector> {
    let count = input.len();
    match &expr.kind {
        BoundExprKind::Constant(value) => Ok(Vector::constant(value)),
        // a parameter of a statement being prepared, which binding may evaluate
        BoundExprKind::Parameter { .. } => Ok(Vector::constant(&crate::planner::expression::parameter_null(
            &expr.return_type,
        ))),
        BoundExprKind::JoinFilter {
            child,
            filter,
            keep_null,
        } => {
            let values = execute(child, input)?;
            let Some(kept) = filter.select(&values, count, *keep_null) else {
                return Ok(Vector::constant(&Value::boolean(true)));
            };
            let mut result = Vector::new(LogicalType::BOOLEAN, count);
            result.prepare_flat(count);
            let data = result.data_mut::<bool>();
            for row in kept {
                data[row as usize] = true;
            }
            Ok(result)
        }
        BoundExprKind::TopNFilter { child, filter } => {
            let Some(passes) = filter.expression() else {
                return Ok(Vector::constant(&Value::boolean(true)));
            };
            let values = execute(child, input)?;
            execute(&passes, &DataChunk::from_columns(vec![values], count))
        }
        BoundExprKind::InList { child, list } => Ok(list.execute(&execute(child, input)?, count)),
        BoundExprKind::ListLambda {
            kind,
            list,
            initial,
            captures,
            body,
        } => execute_lambda(
            *kind,
            list,
            initial.as_deref(),
            captures,
            body,
            &expr.return_type,
            input,
        ),
        BoundExprKind::Reference(index) => Ok(input.column(*index).clone()),
        BoundExprKind::ColumnRef { .. } => Err(Error::new(
            ErrorKind::Internal,
            "Attempted to execute an unresolved column reference",
        )),
        BoundExprKind::Sequence {
            op,
            sequence,
            arguments,
            counter_derives_last_value,
        } => execute_sequence(*op, sequence, arguments, *counter_derives_last_value, input),
        BoundExprKind::Cast { .. } => cast(expr, input, Vector::new(expr.return_type.clone(), count.max(1))),
        BoundExprKind::Comparison { op, left, right } => {
            let (l, r) = (execute(left, input)?, execute(right, input)?);
            if l.logical_type().id() == LogicalTypeId::SqlNull {
                // comparing two untyped NULLs
                let op = comparison_type(*op);
                let value = match op {
                    ComparisonType::DistinctFrom => Value::boolean(false),
                    ComparisonType::NotDistinctFrom => Value::boolean(true),
                    _ => Value::null(LogicalType::BOOLEAN),
                };
                return Ok(Vector::constant(&value));
            }
            let mut result = Vector::new(expr.return_type.clone(), count.max(1));
            compare(&l, &r, &mut result, count, comparison_type(*op))?;
            Ok(result)
        }
        BoundExprKind::Conjunction { and, children } => {
            if !*and && let Some(result) = execute_in_list(children, input, count)? {
                return Ok(result);
            }
            let children = children.iter().map(|c| execute(c, input)).collect::<Result<Vec<_>>>()?;
            Ok(conjunction(&children, *and, count))
        }
        BoundExprKind::Between {
            input: value,
            lower,
            upper,
            lower_inclusive,
            upper_inclusive,
        } => {
            let (v, l, u) = (execute(value, input)?, execute(lower, input)?, execute(upper, input)?);
            if v.logical_type().id() == LogicalTypeId::SqlNull {
                return Ok(Vector::constant(&Value::null(LogicalType::BOOLEAN)));
            }
            let (lower_op, upper_op) = (
                if *lower_inclusive {
                    ComparisonType::GreaterThanOrEqual
                } else {
                    ComparisonType::GreaterThan
                },
                if *upper_inclusive {
                    ComparisonType::LessThanOrEqual
                } else {
                    ComparisonType::LessThan
                },
            );
            let mut at_least = Vector::new(LogicalType::BOOLEAN, count.max(1));
            compare(&v, &l, &mut at_least, count, lower_op)?;
            let mut at_most = Vector::new(LogicalType::BOOLEAN, count.max(1));
            compare(&v, &u, &mut at_most, count, upper_op)?;
            Ok(conjunction(&[at_least, at_most], true, count))
        }
        BoundExprKind::Case { checks, else_expr } => execute_case(checks, else_expr, &expr.return_type, input),
        BoundExprKind::Subquery {
            subquery,
            child,
            correlated,
        } => execute_subquery(subquery, child.as_deref(), correlated, &expr.return_type, input),
        BoundExprKind::Operator {
            op: BoundOperator::Coalesce,
            children,
        } => execute_coalesce(children, &expr.return_type, input),
        BoundExprKind::Operator {
            op: BoundOperator::Try,
            children,
        } => execute_try(&children[0], &expr.return_type, input),
        BoundExprKind::Operator {
            op: BoundOperator::HasError,
            children,
        } => execute_has_error(&children[0], input),
        // a volatile input is evaluated once, and compared from a column of its own
        BoundExprKind::Operator {
            op: op @ (BoundOperator::In | BoundOperator::NotIn),
            children,
        } if children[0].is_volatile() => {
            let probe = execute(&children[0], input)?;
            let mut columns = input.columns().to_vec();
            columns.push(probe);
            let extended = DataChunk::from_columns(columns, input.len());
            let mut lowered = children.clone();
            lowered[0] = BoundExpr::new(
                BoundExprKind::Reference(input.column_count()),
                children[0].return_type.clone(),
            );
            execute(
                &crate::planner::expression::in_as_comparisons(*op == BoundOperator::NotIn, &lowered),
                &extended,
            )
        }
        BoundExprKind::Operator {
            op: op @ (BoundOperator::In | BoundOperator::NotIn),
            children,
        } => execute(
            &crate::planner::expression::in_as_comparisons(*op == BoundOperator::NotIn, children),
            input,
        ),
        BoundExprKind::Operator { op, children } => {
            let child = execute(&children[0], input)?;
            Ok(match op {
                BoundOperator::Not => {
                    let mut result = Vector::new(expr.return_type.clone(), count.max(1));
                    // of a test of a string column read with its dictionary, once per entry
                    executor::unary_pure::<bool, bool>(&child, &mut result, count, |b| !b);
                    result
                }
                BoundOperator::IsNull => null_check(&child, count, true),
                BoundOperator::IsNotNull => null_check(&child, count, false),
                BoundOperator::Coalesce
                | BoundOperator::Try
                | BoundOperator::HasError
                | BoundOperator::In
                | BoundOperator::NotIn => {
                    unreachable!("handled above")
                }
            })
        }
        BoundExprKind::Function { function, children, .. } => {
            let mut arguments = children.iter().map(|c| execute(c, input)).collect::<Result<Vec<_>>>()?;
            // `BinaryNumericDivideWrapper<true>`: a row divided by zero is NULL
            if (function.null_on_zero || function.error_on_zero) && arguments.len() == 2 {
                let divisor = &arguments[1];
                let ty = divisor.logical_type().clone();
                let zero = crate::execution::parquet::try_cast_value(&Value::integer(0), &ty);
                let mut nulled = Vector::new(ty.clone(), count.max(1));
                let mut changed = false;
                for row in 0..count {
                    let value = divisor.get_value(row);
                    let is_zero = zero.as_ref().is_some_and(|zero| {
                        crate::optimizer::statistics::compare_values(
                            pintaildb_parser::ast::ComparisonOp::Equal,
                            &value,
                            zero,
                        ) == Some(true)
                    });
                    if is_zero && function.error_on_zero {
                        return Err(Error::new(
                            ErrorKind::InvalidInput,
                            format!(
                                "Division by zero in expression {expr}. Use TRY(...) to return NULL for this \
                                 expression, or SET error_on_division_by_zero=false to return NULL for all divisions \
                                 by zero."
                            ),
                        ));
                    }
                    changed |= is_zero;
                    nulled.set_value(row, &if is_zero { Value::null(ty.clone()) } else { value })?;
                }
                if changed {
                    arguments[1] = nulled;
                }
            }
            let arguments = DataChunk::from_columns(arguments, count);
            let mut result = Vector::new(expr.return_type.clone(), count.max(1));
            // `RandomFunction`: the engine of this call, seeded from the client's when first run
            if let Some(state) = &function.random {
                let mut state = state.lock();
                let engine = state.get_or_insert_with(|| {
                    let mut engine = super::random_engine::RandomEngine::new(0);
                    engine.set_seed(super::random_engine::client_next_seed());
                    engine
                });
                for row in 0..count {
                    result.set_value(row, &Value::double(engine.next_random()))?;
                }
                return Ok(result);
            }
            let callback = |arguments: &DataChunk, result: &mut Vector| match &function.bound {
                Some(bound) => bound(arguments, result),
                None => (function.function)(arguments, result),
            };
            // Constant arguments (the `filename` of a file scan, a literal): every row gives the same, so the
            // function runs on one row and the result is a constant. Functions written row by row (`row_wise`) would
            // otherwise do the same work on every row; `parse_filename(filename)` over 189 M rows took 3.5 s. Not for
            // a call that can give something else each time (`random`, `uuid`, `vector_type`, a volatile user
            // function), and not for one without arguments.
            if count > 1
                && arguments.column_count() > 0
                && arguments
                    .columns()
                    .iter()
                    .all(|v| v.vector_type() == VectorType::Constant)
                && !expr.is_volatile()
            {
                let one = DataChunk::from_columns(arguments.columns().to_vec(), 1);
                let mut value = Vector::new(expr.return_type.clone(), 1);
                callback(&one, &mut value).map_err(|error| division_error(expr, error))?;
                if value.vector_type() != VectorType::Constant {
                    value.flatten(1);
                    value.set_constant();
                }
                return Ok(value);
            }
            if let Some(result) = function_of_joined_rows(expr, function, &arguments)? {
                return Ok(result);
            }
            callback(&arguments, &mut result).map_err(|error| division_error(expr, error))?;
            Ok(result)
        }
    }
}

/// A function's error, with the expression named when it is a division by zero.
fn division_error(expr: &BoundExpr, error: Error) -> Error {
    if error.message == DIVISION_BY_ZERO {
        let message = format!(
            "Division by zero in expression {expr}. Use TRY(...) to return NULL for this expression, or SET \
             error_on_division_by_zero=false to return NULL for all divisions by zero."
        );
        Error::new(ErrorKind::InvalidInput, message)
    } else {
        error
    }
}

/// `NextValFunction`: moves the sequence once per row, in order. A NULL argument gives NULL and
/// leaves the sequence alone.
fn execute_sequence(
    op: SequenceOp,
    sequence: &SequenceCatalogEntry,
    arguments: &[BoundExpr],
    counter_derives_last_value: bool,
    input: &DataChunk,
) -> Result<Vector> {
    let count = input.len();
    let vectors = arguments
        .iter()
        .map(|a| execute(a, input))
        .collect::<Result<Vec<_>>>()?;
    let mut result = Vector::new(LogicalType::BIGINT, count.max(1));
    for row in 0..count {
        let values: Vec<Value> = vectors.iter().map(|v| v.get_value(row)).collect();
        if values.iter().any(Value::is_null) {
            result.set_value(row, &Value::null(LogicalType::BIGINT))?;
            continue;
        }
        let value = match (op, values.as_slice()) {
            (SequenceOp::Next, _) => sequence.next_value(counter_derives_last_value)?,
            (SequenceOp::Current, _) => sequence.current_value()?,
            (SequenceOp::Set, [value]) => {
                sequence.set_value(value.as_i128().unwrap_or(0) as i64, true, counter_derives_last_value)?
            }
            (SequenceOp::Set, [value, is_called]) => sequence.set_value(
                value.as_i128().unwrap_or(0) as i64,
                *is_called == Value::boolean(true),
                counter_derives_last_value,
            )?,
            (SequenceOp::Set, _) => unreachable!("setval takes one or two arguments after the name"),
        };
        result.set_value(row, &Value::bigint(value))?;
    }
    Ok(result)
}

/// `ExpressionExecutor::Select`: the rows of `input` for which a BOOLEAN expression is true.
pub fn select(expr: &BoundExpr, input: &DataChunk) -> Result<(SelectionVector, usize)> {
    // `SelectAnd` and `SelectOr`: a part that may fail sees only the rows the ones before it left open, so that a guard
    // (`json_exists(j, ..) AND json_deserialize_sql(j) ..`, `g LIKE 'ke%' OR CAST(s AS ..) = ..`) keeps it from
    // failing on the others
    if let BoundExprKind::Conjunction { and, children } = &expr.kind
        && conjunction::part_by_part(*and, children)
    {
        return conjunction::select_parts(*and, children, input);
    }
    if let BoundExprKind::JoinFilter {
        child,
        filter,
        keep_null,
    } = &expr.kind
    {
        let values = execute(child, input)?;
        return Ok(match filter.select(&values, input.len(), *keep_null) {
            Some(kept) => {
                let count = kept.len();
                (SelectionVector::from_vec(kept), count)
            }
            None => (
                SelectionVector::from_vec((0..input.len() as u32).collect()),
                input.len(),
            ),
        });
    }
    if let BoundExprKind::InList { child, list } = &expr.kind {
        return Ok(list.select(&execute(child, input)?, input.len()));
    }
    if let BoundExprKind::TopNFilter { child, filter } = &expr.kind {
        let Some(passes) = filter.expression() else {
            return Ok((
                SelectionVector::from_vec((0..input.len() as u32).collect()),
                input.len(),
            ));
        };
        let values = execute(child, input)?;
        return select(&passes, &DataChunk::from_columns(vec![values], input.len()));
    }
    if let Some(selected) = select_column_constant(expr, input, AsSelection)? {
        return Ok(selected);
    }
    if let Some(kept) = select_column_pair(expr, input, None) {
        let count = kept.len();
        return Ok((SelectionVector::from_vec(kept), count));
    }
    let result = execute(expr, input)?;
    Ok(executor::select::<bool>(&result, input.len(), |b| b))
}

/// The rows for which a column of integers or floats compares as asked with a constant, or is between two:
/// what most filters of a scan are. The comparison is known outside the loop over the rows, and no
/// vector of booleans is made. `None` for anything else.
pub(super) fn select_column_constant<K: Keep>(expr: &BoundExpr, input: &DataChunk, keep: K) -> Result<Option<K::Kept>> {
    use pintaildb_parser::ast::ComparisonOp as C;
    let constant = |e: &BoundExpr| matches!(e.kind, BoundExprKind::Constant(_));
    let (column, op, low, high) = match &expr.kind {
        BoundExprKind::Comparison { op, left, right } => match (&left.kind, &right.kind) {
            (BoundExprKind::Reference(column), BoundExprKind::Constant(_)) => (*column, *op, right.as_ref(), None),
            (BoundExprKind::Constant(_), BoundExprKind::Reference(column)) => {
                let flipped = match op {
                    C::LessThan => C::GreaterThan,
                    C::GreaterThan => C::LessThan,
                    C::LessThanOrEqual => C::GreaterThanOrEqual,
                    C::GreaterThanOrEqual => C::LessThanOrEqual,
                    other => *other,
                };
                (*column, flipped, left.as_ref(), None)
            }
            _ => return Ok(None),
        },
        BoundExprKind::Between {
            input: value,
            lower,
            upper,
            lower_inclusive,
            upper_inclusive,
        } => match value.kind {
            BoundExprKind::Reference(column) if constant(lower) && constant(upper) => {
                let op = if *lower_inclusive {
                    C::GreaterThanOrEqual
                } else {
                    C::GreaterThan
                };
                (column, op, lower.as_ref(), Some((upper.as_ref(), *upper_inclusive)))
            }
            _ => return Ok(None),
        },
        _ => return Ok(None),
    };
    let values = input.column(column);
    let count = input.len();
    let low = execute(low, input)?;
    let high = high
        .map(|(high, inclusive)| execute(high, input).map(|high| (high, inclusive)))
        .transpose()?;
    let same_type = |v: &Vector| v.logical_type() == values.logical_type();
    if !same_type(&low) || !high.as_ref().is_none_or(|(high, _)| same_type(high)) {
        return Ok(None);
    }
    fn run<T: NativeType + PartialOrd, K: Keep>(
        keep: K,
        values: &Vector,
        count: usize,
        op: C,
        low: &Vector,
        high: Option<&(Vector, bool)>,
    ) -> Option<K::Kept> {
        let constant = |v: &Vector| {
            let unified = v.to_unified(1);
            let at = unified.sel.get(0);
            unified.validity.is_valid(at).then(|| unified.data::<T>()[at])
        };
        let low = constant(low)?;
        if let Some((high, upper_inclusive)) = high {
            let high = constant(high)?;
            return Some(match (op == C::GreaterThanOrEqual, *upper_inclusive) {
                (true, true) => keep.keep::<T>(values, count, |a| a >= low && a <= high),
                (true, false) => keep.keep::<T>(values, count, |a| a >= low && a < high),
                (false, true) => keep.keep::<T>(values, count, |a| a > low && a <= high),
                (false, false) => keep.keep::<T>(values, count, |a| a > low && a < high),
            });
        }
        Some(match op {
            C::Equal => keep.keep::<T>(values, count, |a| a == low),
            C::NotEqual => keep.keep::<T>(values, count, |a| a != low),
            C::LessThan => keep.keep::<T>(values, count, |a| a < low),
            C::LessThanOrEqual => keep.keep::<T>(values, count, |a| a <= low),
            C::GreaterThan => keep.keep::<T>(values, count, |a| a > low),
            C::GreaterThanOrEqual => keep.keep::<T>(values, count, |a| a >= low),
            _ => return None,
        })
    }
    /// `run` for floats, which order as `duck_cmp` does: NaN above every number, -0 and 0 equal. Plain comparisons
    /// do that for a bound that is a number, but for a NaN that a lower bound keeps; a NaN bound is left to `None`.
    #[allow(clippy::eq_op, reason = "x != x only for NaN")]
    fn run_float<T: NativeType + PartialOrd, K: Keep>(
        keep: K,
        values: &Vector,
        count: usize,
        op: C,
        low: &Vector,
        high: Option<&(Vector, bool)>,
    ) -> Option<K::Kept> {
        let number = |v: &Vector| {
            let unified = v.to_unified(1);
            let at = unified.sel.get(0);
            let value = unified.data::<T>()[at];
            (unified.validity.is_valid(at) && value == value).then_some(value)
        };
        let low = number(low)?;
        if let Some((high, upper_inclusive)) = high {
            // a NaN is above the upper bound, which is a number
            let high = number(high)?;
            return Some(match (op == C::GreaterThanOrEqual, *upper_inclusive) {
                (true, true) => keep.keep::<T>(values, count, |a| a >= low && a <= high),
                (true, false) => keep.keep::<T>(values, count, |a| a >= low && a < high),
                (false, true) => keep.keep::<T>(values, count, |a| a > low && a <= high),
                (false, false) => keep.keep::<T>(values, count, |a| a > low && a < high),
            });
        }
        Some(match op {
            C::Equal => keep.keep::<T>(values, count, |a| a == low),
            C::NotEqual => keep.keep::<T>(values, count, |a| a != low),
            C::LessThan => keep.keep::<T>(values, count, |a| a < low),
            C::LessThanOrEqual => keep.keep::<T>(values, count, |a| a <= low),
            C::GreaterThan => keep.keep::<T>(values, count, |a| a > low || a != a),
            C::GreaterThanOrEqual => keep.keep::<T>(values, count, |a| a >= low || a != a),
            _ => return None,
        })
    }
    let high = high.as_ref();
    Ok(match values.physical_type() {
        PhysicalType::Float => run_float::<f32, K>(keep, values, count, op, &low, high),
        PhysicalType::Double => run_float::<f64, K>(keep, values, count, op, &low, high),
        PhysicalType::Int8 => run::<i8, K>(keep, values, count, op, &low, high),
        PhysicalType::Int16 => run::<i16, K>(keep, values, count, op, &low, high),
        PhysicalType::Int32 => run::<i32, K>(keep, values, count, op, &low, high),
        PhysicalType::Int64 => run::<i64, K>(keep, values, count, op, &low, high),
        PhysicalType::Int128 => run::<i128, K>(keep, values, count, op, &low, high),
        PhysicalType::UInt8 => run::<u8, K>(keep, values, count, op, &low, high),
        PhysicalType::UInt16 => run::<u16, K>(keep, values, count, op, &low, high),
        PhysicalType::UInt32 => run::<u32, K>(keep, values, count, op, &low, high),
        PhysicalType::UInt64 => run::<u64, K>(keep, values, count, op, &low, high),
        _ => None,
    })
}

/// The rows, of `rows` or else of all of `input`, for which two flat columns of integers of the same type without
/// NULLs compare as asked (TPC-H Q12's `l_commitdate < l_receiptdate`): the comparison is known outside the loop over
/// the rows, and no vector of booleans is made. `None` for anything else.
pub(super) fn select_column_pair(expr: &BoundExpr, input: &DataChunk, rows: Option<&[u32]>) -> Option<Vec<u32>> {
    use pintaildb_parser::ast::ComparisonOp as C;
    let BoundExprKind::Comparison { op, left, right } = &expr.kind else {
        return None;
    };
    let (BoundExprKind::Reference(left), BoundExprKind::Reference(right)) = (&left.kind, &right.kind) else {
        return None;
    };
    let (left, right) = (input.column(*left), input.column(*right));
    let count = input.len();
    let flat = |v: &Vector| v.vector_type() == VectorType::Flat && v.validity().count_valid(count) == count;
    if left.logical_type() != right.logical_type() || !flat(left) || !flat(right) {
        return None;
    }
    /// The rows for which `pred` holds of both columns' values: each row's index written, and kept by counting it.
    fn kept<T: NativeType>(a: &[T], b: &[T], rows: Option<&[u32]>, pred: impl Fn(T, T) -> bool) -> Vec<u32> {
        match rows {
            None => {
                let mut kept = vec![0u32; a.len()];
                let mut n = 0;
                for (i, (&a, &b)) in a.iter().zip(b).enumerate() {
                    kept[n] = i as u32;
                    n += usize::from(pred(a, b));
                }
                kept.truncate(n);
                kept
            }
            Some(rows) => {
                let mut kept = vec![0u32; rows.len()];
                let mut n = 0;
                for &row in rows {
                    kept[n] = row;
                    n += usize::from(pred(a[row as usize], b[row as usize]));
                }
                kept.truncate(n);
                kept
            }
        }
    }
    fn run<T: NativeType + PartialOrd>(
        left: &Vector,
        right: &Vector,
        count: usize,
        op: C,
        rows: Option<&[u32]>,
    ) -> Option<Vec<u32>> {
        let (a, b) = (&left.data::<T>()[..count], &right.data::<T>()[..count]);
        Some(match op {
            C::Equal => kept(a, b, rows, |a, b| a == b),
            C::NotEqual => kept(a, b, rows, |a, b| a != b),
            C::LessThan => kept(a, b, rows, |a, b| a < b),
            C::LessThanOrEqual => kept(a, b, rows, |a, b| a <= b),
            C::GreaterThan => kept(a, b, rows, |a, b| a > b),
            C::GreaterThanOrEqual => kept(a, b, rows, |a, b| a >= b),
            _ => return None,
        })
    }
    let op = *op;
    // floats are left out: they order NaN as `duck_cmp` does, which plain comparisons don't
    match left.physical_type() {
        PhysicalType::Int8 => run::<i8>(left, right, count, op, rows),
        PhysicalType::Int16 => run::<i16>(left, right, count, op, rows),
        PhysicalType::Int32 => run::<i32>(left, right, count, op, rows),
        PhysicalType::Int64 => run::<i64>(left, right, count, op, rows),
        PhysicalType::Int128 => run::<i128>(left, right, count, op, rows),
        PhysicalType::UInt8 => run::<u8>(left, right, count, op, rows),
        PhysicalType::UInt16 => run::<u16>(left, right, count, op, rows),
        PhysicalType::UInt32 => run::<u32>(left, right, count, op, rows),
        PhysicalType::UInt64 => run::<u64>(left, right, count, op, rows),
        _ => None,
    }
}

/// `ExpressionExecutor::TryEvaluateScalar`: the value of an expression without columns, or
/// `None` if evaluating it fails.
pub fn try_evaluate_scalar(expr: &BoundExpr) -> Option<Value> {
    evaluate_scalar(expr).ok()
}

/// `ExpressionExecutor::EvaluateScalar`.
pub fn evaluate_scalar(expr: &BoundExpr) -> Result<Value> {
    let input = DataChunk::from_columns(Vec::new(), 1);
    let result = execute(expr, &input)?;
    Ok(result.get_value(0))
}

/// Whether C++ raises the errors of a cast from `source` to `target` with its `CastParameters`, which carry the
/// cast's location and source column. Casts out of a VARIANT throw from `FinalizeErrorMessage`, and casts of strings
/// to BIT from `HandleCastError::AssignError(message, error_message)`, without them, and so say neither where the
/// cast is nor what it casts.
fn cast_error_has_parameters(source: &LogicalType, target: &LogicalType) -> bool {
    let from_variant = source.id() == LogicalTypeId::Variant;
    let string_to_bit = source.id() == LogicalTypeId::Varchar && target.id() == LogicalTypeId::Bit;
    !(from_variant || string_to_bit)
}

#[cfg(test)]
mod tests {
    use super::*;

    const ROWS: usize = 60;

    /// A value of `ty`, a different one for each `i`; some are NULL, at every level.
    fn value(ty: &LogicalType, i: usize) -> Value {
        if i % 7 == 3 {
            return Value::null(ty.clone());
        }
        let data = match ty.id() {
            LogicalTypeId::List => {
                let child = ty.child_type().unwrap();
                ValueData::List((0..i % 4).map(|k| value(child, i + k)).collect())
            }
            LogicalTypeId::Array => {
                let (child, size) = (ty.child_type().unwrap(), ty.array_size().unwrap() as usize);
                ValueData::List((0..size).map(|k| value(child, i + k)).collect())
            }
            LogicalTypeId::Struct => {
                let fields = ty.struct_children().iter().enumerate();
                ValueData::Struct(fields.map(|(k, (_, field))| value(field, i + k)).collect())
            }
            LogicalTypeId::Interval => ValueData::Interval(Interval::new(i as i32, 2, 3)),
            LogicalTypeId::Varchar => return Value::varchar(format!("text {}", "x".repeat(i % 20))),
            _ => return Value::bigint(i as i64),
        };
        Value::new(ty.clone(), data).unwrap()
    }

    fn assert_same_rows(result: &Vector, expected: &[Value], what: &str) {
        for (row, expected) in expected.iter().enumerate() {
            assert_eq!(result.get_value(row), *expected, "{what}, row {row}");
        }
        // what reads the fields and elements by themselves finds those of a NULL row NULL
        for row in (0..expected.len()).filter(|&row| expected[row].is_null()) {
            match result.physical_type() {
                PhysicalType::Struct => assert!(result.struct_children().iter().all(|field| !field.is_valid(row))),
                PhysicalType::Array => assert!(!result.array_child().is_valid(row * 2 + 1)),
                _ => assert_eq!(result.data::<ListEntry>()[row].length, 0),
            }
        }
        if result.physical_type() == PhysicalType::List {
            let size = result.list_size();
            assert!(size <= result.list_child().capacity(), "{what}");
            for entry in &result.data::<ListEntry>()[..expected.len()] {
                assert!((entry.offset + entry.length) as usize <= size, "{what}");
            }
        }
    }

    /// Rows from two vectors, flat, constant and dictionaries of few and of many of their rows, written one after the
    /// other as CASE does, are the values of those rows; the vectors they come from stay as they were.
    #[test]
    fn nested_values_are_scattered() {
        use LogicalType as T;
        let row_type = T::struct_type(vec![
            ("a".to_string(), T::BIGINT),
            ("b".to_string(), T::VARCHAR),
            ("c".to_string(), T::list(T::VARCHAR)),
            ("d".to_string(), T::INTERVAL),
        ]);
        let types = [
            T::list(T::BIGINT),
            T::list(T::VARCHAR),
            T::list(T::INTERVAL),
            T::list(T::list(T::BIGINT)),
            T::list(row_type.clone()),
            T::list(T::array(T::VARCHAR, 2)),
            T::array(T::BIGINT, 2),
            T::array(T::list(T::VARCHAR), 2),
            T::array(row_type.clone(), 2),
            T::struct_type(vec![
                ("x".to_string(), row_type.clone()),
                ("y".to_string(), T::array(T::BIGINT, 2)),
            ]),
            row_type,
        ];
        for ty in types {
            let mut flat = Vector::new(ty.clone(), ROWS);
            for row in 0..ROWS {
                flat.set_value(row, &value(&ty, row)).unwrap();
            }
            let before: Vec<Value> = (0..ROWS).map(|row| flat.get_value(row)).collect();
            let dictionary = |rows: &[usize]| {
                let mut dictionary = flat.clone();
                let sel = rows.iter().map(|&row| row as u32).collect();
                dictionary.slice(&SelectionVector::from_vec(sel), rows.len());
                dictionary
            };
            let half = ROWS / 2;
            let sources = [
                ("flat", flat.clone()),
                (
                    "few rows",
                    dictionary(&(0..half).map(|i| 5 + i % 3 * 20).collect::<Vec<_>>()),
                ),
                ("one short row", dictionary(&vec![1; half])),
                (
                    "other order",
                    dictionary(&(0..half).map(|i| (i * 7 + 2) % ROWS).collect::<Vec<_>>()),
                ),
                ("constant", Vector::constant(&value(&ty, 5))),
                ("constant NULL", Vector::constant_null(ty.clone())),
            ];
            for (first, a) in &sources {
                for (second, b) in &sources {
                    let what = format!("{ty}, {first} and {second}");
                    let mut result = Vector::new(ty.clone(), ROWS);
                    let mut expected = vec![Value::null(ty.clone()); ROWS];
                    // the even rows, and then the odd ones
                    for (part, source) in [a, b].into_iter().enumerate() {
                        let rows: Vec<u32> = (0..half).map(|i| (i * 2 + part) as u32).collect();
                        scatter(source, &rows, &mut result).unwrap();
                        for (i, &row) in rows.iter().enumerate() {
                            expected[row as usize] = source.get_value(i);
                        }
                    }
                    assert_same_rows(&result, &expected, &what);
                }
            }
            for (row, before) in before.iter().enumerate() {
                assert_eq!(flat.get_value(row), *before, "{ty}, the source");
            }
        }
    }
}
