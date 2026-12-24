//! `a AND b AND ...` and `a OR b OR ...` as filters: the rows that no part has decided yet are kept as a bit for each row
//! or, once they are few, as a list. A comparison of a column of numbers with constants tests all rows where they are,
//! which takes less time than a copy of the rows left, or those of the list. Any other part sees only the rows left, as
//! it may take long or fail on the others. The rows come out in order.

use super::expression_executor::{select, select_column_constant, select_column_pair, slice_rows};
use super::join_filter::{mark_blocks, mask_of, push_rows};
use crate::planner::expression::{BoundExpr, BoundExprKind};
use crate::stack;
use pintaildb_common::types::NativeType;
use pintaildb_common::vector::{DataChunk, SelectionVector, Vector};
use pintaildb_common::{Result, executor};
use pintaildb_parser::ast::ComparisonOp;
use std::borrow::Cow;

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

/// The rows of a list, ascending, that pass.
struct AtRows<'a>(&'a [u32]);

impl Keep for AtRows<'_> {
    type Kept = Vec<u32>;
    #[inline]
    fn keep<T: NativeType>(self, values: &Vector, count: usize, test: impl Fn(T) -> bool) -> Self::Kept {
        let unified = values.to_unified(count);
        let data = unified.data::<T>();
        let mut kept = vec![0; self.0.len()];
        let mut n = 0;
        // each row written, and kept by counting it
        if unified.validity.all_valid() {
            for &row in self.0 {
                kept[n] = row;
                n += usize::from(test(data[unified.sel.get(row as usize)]));
            }
        } else {
            for &row in self.0 {
                kept[n] = row;
                n += usize::from(unified.is_valid(row as usize) && test(data[unified.sel.get(row as usize)]));
            }
        }
        kept.truncate(n);
        kept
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

/// Some of the rows of a chunk, as the part that gave them had them.
enum Rows {
    /// a bit for each row of the chunk, 64 to a word
    Marks(Vec<u64>),
    /// their positions, ascending
    List(Vec<u32>),
}

/// Of the rows of a chunk, one in this many or fewer are tested one by one, not all rows of the chunk at once.
const FEW: usize = 8;

impl Rows {
    fn all(count: usize) -> Self {
        let mut marks = vec![u64::MAX; count.div_ceil(64)];
        if let Some(last) = marks.last_mut() {
            *last >>= (64 - count % 64) % 64;
        }
        Rows::Marks(marks)
    }

    fn len(&self) -> usize {
        match self {
            Rows::Marks(marks) => marks.iter().map(|word| word.count_ones() as usize).sum(),
            Rows::List(rows) => rows.len(),
        }
    }

    fn list(&self) -> Cow<'_, [u32]> {
        match self {
            Rows::Marks(marks) => Cow::Owned(rows_of(marks)),
            Rows::List(rows) => Cow::Borrowed(rows),
        }
    }

    fn into_list(self) -> Vec<u32> {
        match self {
            Rows::Marks(marks) => rows_of(&marks),
            Rows::List(rows) => rows,
        }
    }

    /// The marks, of a chunk of `count` rows.
    fn into_marks(self, count: usize) -> Vec<u64> {
        match self {
            Rows::Marks(marks) => marks,
            Rows::List(rows) => {
                let mut marks = vec![0; count.div_ceil(64)];
                rows.into_iter()
                    .for_each(|row| marks[row as usize / 64] |= 1 << (row % 64));
                marks
            }
        }
    }

    /// Those of these rows that are marked in `marks`.
    fn and(&self, mut marks: Vec<u64>) -> Self {
        match self {
            Rows::Marks(these) => {
                marks.iter_mut().zip(these).for_each(|(mark, this)| *mark &= this);
                Rows::Marks(marks)
            }
            Rows::List(rows) => {
                let mut kept = vec![0; rows.len()];
                let mut n = 0;
                for &row in rows {
                    kept[n] = row;
                    n += (marks[row as usize / 64] >> (row % 64)) as usize & 1;
                }
                kept.truncate(n);
                Rows::List(kept)
            }
        }
    }
}

/// The rows of `input` for which the AND or OR of `children` is true (`SelectAnd`, `SelectOr`).
pub(super) fn select_parts(and: bool, children: &[BoundExpr], input: &DataChunk) -> Result<(SelectionVector, usize)> {
    let rows = parts(and, children, input, Rows::all(input.len()))?.into_list();
    let count = rows.len();
    Ok((SelectionVector::from_vec(rows), count))
}

/// The rows of `among` for which the AND or OR of `children` is true.
fn parts(and: bool, children: &[BoundExpr], input: &DataChunk, among: Rows) -> Result<Rows> {
    if and {
        // the rows that all parts so far kept
        let mut open = among;
        for child in children {
            let count = open.len();
            if count == 0 {
                break;
            }
            open = part(child, input, &open, count)?;
        }
        return Ok(open);
    }
    let among = match among {
        // fewer rows than words of marks
        Rows::List(rows) if rows.len() * 64 <= input.len() => return any_of_few(children, input, rows),
        among => among.into_marks(input.len()),
    };
    // the rows that no part so far took
    let mut open = Rows::Marks(among.clone());
    for child in children {
        let count = open.len();
        if count == 0 {
            break;
        }
        let taken = part(child, input, &open, count)?.into_marks(input.len());
        let mut left = open.into_marks(input.len());
        left.iter_mut().zip(&taken).for_each(|(left, taken)| *left &= !taken);
        open = Rows::Marks(left);
    }
    let mut taken = open.into_marks(input.len());
    taken
        .iter_mut()
        .zip(&among)
        .for_each(|(open, among)| *open = among & !*open);
    Ok(Rows::Marks(taken))
}

/// The rows of `open`, a few, for which one of `children` is true: without marks, which take the same time however few
/// rows there are.
fn any_of_few(children: &[BoundExpr], input: &DataChunk, mut open: Vec<u32>) -> Result<Rows> {
    let mut taken = Vec::with_capacity(open.len());
    for child in children {
        let count = open.len();
        if count == 0 {
            break;
        }
        let among = Rows::List(open);
        let kept = part(child, input, &among, count)?.into_list();
        open = among.into_list();
        // both ascend
        let mut next = 0;
        open.retain(|row| {
            let is_kept = kept.get(next) == Some(row);
            next += usize::from(is_kept);
            !is_kept
        });
        taken.extend(kept);
    }
    taken.sort_unstable();
    Ok(Rows::List(taken))
}

/// The rows of `among`, `count` of them, for which `expr` is true.
fn part(expr: &BoundExpr, input: &DataChunk, among: &Rows, count: usize) -> Result<Rows> {
    if let BoundExprKind::Conjunction { and, children } = &expr.kind
        && part_by_part(*and, children)
    {
        let among = match among {
            Rows::Marks(marks) => Rows::Marks(marks.clone()),
            Rows::List(rows) => Rows::List(rows.clone()),
        };
        return stack::ensure(|| parts(*and, children, input, among));
    }
    if count * FEW <= input.len() {
        if let Some(kept) = test_column(expr, input, AtRows(&among.list()))? {
            return Ok(Rows::List(kept));
        }
    } else if let Some(marks) = test_column(expr, input, AsMarks)? {
        return Ok(among.and(marks));
    }
    let all = count == input.len();
    let rows = among.list();
    if let Some(kept) = select_column_pair(expr, input, (!all).then_some(&*rows)) {
        return Ok(Rows::List(kept));
    }
    if all {
        let (kept, count) = select(expr, input)?;
        return Ok(Rows::List((0..count).map(|at| kept.get(at) as u32).collect()));
    }
    let (kept, count) = select(expr, &slice_rows(input, &rows))?;
    Ok(Rows::List((0..count).map(|at| rows[kept.get(at)]).collect()))
}

/// The rows for which `expr` is true, if it is a test of a column of numbers against constants, which takes little time
/// and cannot fail.
fn test_column<K: Keep>(expr: &BoundExpr, input: &DataChunk, keep: K) -> Result<Option<K::Kept>> {
    if let BoundExprKind::InList { child, list } = &expr.kind {
        return Ok(match child.kind {
            BoundExprKind::Reference(column) => list.keep(input.column(column), input.len(), keep),
            _ => None,
        });
    }
    select_column_constant(expr, input, keep)
}

/// The rows marked, in order.
pub(super) fn rows_of(marks: &[u64]) -> Vec<u32> {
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
