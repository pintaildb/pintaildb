//! Rows that arrive in the order of their window or in the opposite one, such as those of a table filled as time went
//! on: they need no sort, and no keys to sort by.

use super::frame_index::written;
use super::{Part, Peers, Sorted, per_chunk};
use crate::function::aggregates::ordered_as_stored;
use crate::planner::expression::{BoundExprKind, BoundWindow};
use pintaildb_common::Result;
use pintaildb_common::sort_key::{OrderType, SortKeys};
use pintaildb_common::types::{NativeType, PhysicalType};
use pintaildb_common::vector::{DataChunk, Vector};
use std::cmp::Ordering;

/// The rows of a window that is ordered by a column alone, stored as a number, if each comes after the one before it, or
/// each before it.
/// `None` for the others, with NULLs or equal rows among them, which the sort keys tell apart; in most cases the first
/// rows do tell.
pub(super) fn sorted(
    window: &BoundWindow,
    chunks: &[DataChunk],
    count: usize,
    threads: usize,
) -> Result<Option<Sorted>> {
    let ([], [(order, modifiers)]) = (window.partitions.as_slice(), window.orders.as_slice()) else {
        return Ok(None);
    };
    let &BoundExprKind::Reference(column) = &order.kind else {
        return Ok(None);
    };
    if !ordered_as_stored(&order.return_type) {
        return Ok(None);
    }
    let next = match modifiers.order {
        OrderType::Ascending => Ordering::Less,
        OrderType::Descending => Ordering::Greater,
    };
    macro_rules! direction {
        ($($physical:ident => $t:ty),*) => {
            match order.return_type.physical_type() {
                $(PhysicalType::$physical => direction::<$t>(chunks, column, threads)?,)*
                _ => None,
            }
        };
    }
    let direction = direction!(
        Int8 => i8, Int16 => i16, Int32 => i32, Int64 => i64, Int128 => i128,
        UInt8 => u8, UInt16 => u16, UInt32 => u32, UInt64 => u64, UInt128 => u128
    );
    let Some(direction) = direction else {
        return Ok(None);
    };
    let backwards = direction != next;
    let rows = written(count, threads, |range, rows: &mut [usize]| {
        for (row, position) in rows.iter_mut().zip(range) {
            *row = if backwards { count - 1 - position } else { position };
        }
        Ok(())
    })?;
    Ok(Some(Sorted {
        rows,
        in_order: !backwards,
        backwards,
        order_keys: SortKeys::default(),
        parts: vec![Part {
            range: 0..count,
            partitions: vec![(0, count)],
            peers: Peers::Each,
        }],
    }))
}

/// How each value of a column compares with the one after it, if all do alike, none is equal and none is NULL.
fn direction<T: NativeType + Ord + Send>(
    chunks: &[DataChunk],
    column: usize,
    threads: usize,
) -> Result<Option<Ordering>> {
    // the first and the last value of each chunk that has rows, and how its values compare if it has more than one
    let ends = per_chunk(chunks, threads, |chunk| {
        let count = chunk.len();
        if count == 0 {
            return Ok(Some(None));
        }
        let mut values: Vector = chunk.column(column).clone();
        values.flatten(count);
        if !(0..count).all(|row| values.is_valid(row)) {
            return Ok(None);
        }
        let values = &values.data::<T>()[..count];
        let own = values.get(1).map(|second| values[0].cmp(second));
        let alike = values.windows(2).all(|pair| Some(pair[0].cmp(&pair[1])) == own);
        Ok(alike.then_some(Some((values[0], values[count - 1], own))))
    })?;
    let Some(ends) = ends.into_iter().collect::<Option<Vec<_>>>() else {
        return Ok(None);
    };
    let ends: Vec<(T, T, Option<Ordering>)> = ends.into_iter().flatten().collect();
    let between = ends.windows(2).map(|pair| pair[0].1.cmp(&pair[1].0));
    let mut all = ends.iter().filter_map(|(_, _, own)| *own).chain(between);
    // a row alone is in any order
    let first = all.next().unwrap_or(Ordering::Less);
    Ok((first.is_ne() && all.all(|compared| compared == first)).then_some(first))
}
