//! `a OR b OR ...` as a filter: a bit for each row says whether a part has taken it. A comparison of a column of
//! numbers with constants tests all rows where they are, which takes less time than a copy of the rows that are left;
//! any other part sees only the rows that no part before it took, as it may take long or fail on them. The ANDs inside
//! an OR work the same way, and the rows come out in order.

use super::expression_executor::{select, select_column_constant, select_column_pair, slice_rows};
use super::join_filter::{mark_blocks, mask_of, push_rows};
use crate::planner::expression::{BoundExpr, BoundExprKind};
use crate::stack;
use pintaildb_common::types::NativeType;
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use pintaildb_common::{Result, executor};
use pintaildb_parser::ast::ComparisonOp;

/// What a test of each value of a column gives.
pub(super) trait Keep {
    type Kept;
    /// The rows of `values[0..count]` that are not NULL and pass `test`.
    fn keep<T: NativeType>(self, values: &Vector, count: usize, test: impl Fn(T) -> bool) -> Self::Kept;
}

/// The rows that pass, as a selection and its length.
pub(super) struct AsSelection;

impl Keep for AsSelection {
    type Kept = (SelectionVector, usize);
    #[inline]
    fn keep<T: NativeType>(self, values: &Vector, count: usize, test: impl Fn(T) -> bool) -> Self::Kept {
        executor::select::<T>(values, count, test)
    }
}

/// A bit for each row, 64 to a word, set where the row passes. The bits past the last row are 0.
pub(super) struct AsMarks;

impl Keep for AsMarks {
    type Kept = Vec<u64>;
    #[inline]
    fn keep<T: NativeType>(self, values: &Vector, count: usize, test: impl Fn(T) -> bool) -> Self::Kept {
        let mut marks = vec![0; count.div_ceil(64)];
        mark_blocks::<T>(&values.to_unified(count), count, &mut marks, |block| {
            mask_of(&block.map(&test))
        });
        marks
    }
}

/// Whether the parts of an AND or OR are evaluated one after the other, each on the rows that those before it left
/// open. An OR that compares one computed input with constants is not: its input is evaluated once, for all rows as its
/// first part does.
pub(super) fn part_by_part(and: bool, children: &[BoundExpr]) -> bool {
    children.len() > 1 && (and || !compares_one_input(children))
}

/// Whether each of `children` is `x = constant` with the same `x`, which is not a column itself. The filter operator has
/// made a lookup of most of those when it was made ([`super::in_list::equals_with_lookup`]). This runs for each chunk, so
/// that the texts of the inputs, which take longer, are compared only where nothing else tells them apart.
fn compares_one_input(children: &[BoundExpr]) -> bool {
    let mut inputs = Vec::with_capacity(children.len());
    for child in children {
        match &child.kind {
            BoundExprKind::Comparison { left, .. }
                if is_equal_to_constant(child) && !matches!(left.kind, BoundExprKind::Reference(_)) =>
            {
                inputs.push(left.as_ref());
            }
            _ => return false,
        }
    }
    let (first, others) = inputs.split_first().expect("a part");
    if !others.iter().all(|other| may_be_same(first, other)) {
        return false;
    }
    let first = format!("{first:?}");
    others.iter().all(|other| format!("{other:?}") == first)
}

/// Whether two expressions have the same shape, on the same columns.
fn may_be_same(a: &BoundExpr, b: &BoundExpr) -> bool {
    let same = match (&a.kind, &b.kind) {
        (BoundExprKind::Reference(a), BoundExprKind::Reference(b)) => a == b,
        (BoundExprKind::Function { function: a, .. }, BoundExprKind::Function { function: b, .. }) => a.name == b.name,
        (a, b) => std::mem::discriminant(a) == std::mem::discriminant(b),
    };
    let (a, b) = (a.children(), b.children());
    same && a.len() == b.len() && a.into_iter().zip(b).all(|(a, b)| may_be_same(a, b))
}

/// Whether `expr` is `.. = constant`.
pub(super) fn is_equal_to_constant(expr: &BoundExpr) -> bool {
    matches!(&expr.kind, BoundExprKind::Comparison { op: ComparisonOp::Equal, right, .. }
        if matches!(right.kind, BoundExprKind::Constant(_)))
}

/// The rows of `input` for which one of `children` is true (`SelectOr`).
pub(super) fn select_or(children: &[BoundExpr], input: &DataChunk) -> Result<(SelectionVector, usize)> {
    let count = input.len();
    let mut all = vec![u64::MAX; count.div_ceil(64)];
    if let Some(last) = all.last_mut() {
        *last >>= (64 - count % 64) % 64;
    }
    let rows = rows_of(&conjunction(false, children, input, &all)?);
    let count = rows.len();
    Ok((SelectionVector::from_vec(rows), count))
}

/// The marks of the rows `among` those given for which the AND or OR of `children` is true.
fn conjunction(and: bool, children: &[BoundExpr], input: &DataChunk, among: &[u64]) -> Result<Vec<u64>> {
    // the rows the parts so far leave open: those that all of an AND kept, and those that none of an OR took
    let mut open = among.to_vec();
    for child in children {
        if open.iter().all(|&word| word == 0) {
            break;
        }
        let kept = part(child, input, &open)?;
        if and {
            open = kept;
        } else {
            open.iter_mut().zip(&kept).for_each(|(open, kept)| *open &= !kept);
        }
    }
    if !and {
        open.iter_mut()
            .zip(among)
            .for_each(|(open, among)| *open = among & !*open);
    }
    Ok(open)
}

/// The marks of the rows `among` those given for which `expr` is true.
fn part(expr: &BoundExpr, input: &DataChunk, among: &[u64]) -> Result<Vec<u64>> {
    if let BoundExprKind::Conjunction { and, children } = &expr.kind
        && part_by_part(*and, children)
    {
        return stack::ensure(|| conjunction(*and, children, input, among));
    }
    if let Some(mut marks) = column_marks(expr, input)? {
        marks.iter_mut().zip(among).for_each(|(mark, among)| *mark &= among);
        return Ok(marks);
    }
    let mut marks = vec![0; among.len()];
    let mut mark = |row: u32| marks[row as usize / 64] |= 1 << (row % 64);
    let rows = rows_of(among);
    let all = rows.len() == input.len();
    if let Some(kept) = select_column_pair(expr, input, (!all).then_some(&rows)) {
        kept.into_iter().for_each(&mut mark);
        return Ok(marks);
    }
    let (kept, count) = if all {
        select(expr, input)?
    } else {
        select(expr, &slice_rows(input, &rows))?
    };
    (0..count).for_each(|at| mark(rows[kept.get(at)]));
    Ok(marks)
}

/// The marks of all rows for which `expr` is true, if it is a test of a column of numbers against constants, which
/// takes little time and cannot fail.
fn column_marks(expr: &BoundExpr, input: &DataChunk) -> Result<Option<Vec<u64>>> {
    if let BoundExprKind::InList { child, list } = &expr.kind {
        return Ok(match child.kind {
            BoundExprKind::Reference(column) => list.marks(input.column(column), input.len()),
            _ => None,
        });
    }
    select_column_constant(expr, input, AsMarks)
}

/// The rows marked, in order.
fn rows_of(marks: &[u64]) -> Vec<u32> {
    // room for the 64 rows that `push_rows` writes before it cuts them back
    let count: usize = marks.iter().map(|word| word.count_ones() as usize).sum();
    let mut rows = Vec::with_capacity(count + 64);
    for (at, &word) in marks.iter().enumerate() {
        push_rows(word, at as u32 * 64, &mut rows);
    }
    rows
}

#[cfg(test)]
mod tests;
