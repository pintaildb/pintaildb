//! Rows that arrive in the order of their window, such as those of a table filled as time went on: they need no sort,
//! and no keys to sort by.

use super::frame_index::written;
use super::{Part, Sorted, per_chunk};
use crate::function::aggregates::ordered_as_stored;
use crate::planner::expression::{BoundExprKind, BoundWindow};
use pintaildb_common::Result;
use pintaildb_common::sort_key::{OrderType, SortKeys};
use pintaildb_common::types::{NativeType, PhysicalType};
use pintaildb_common::vector::{DataChunk, Vector};
use std::cmp::Ordering;

/// The rows of a window that is ordered by a column alone, stored as a number, if each comes after the one before it.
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
    macro_rules! rises {
        ($($physical:ident => $t:ty),*) => {
            match order.return_type.physical_type() {
                $(PhysicalType::$physical => rises::<$t>(chunks, column, next, threads)?,)*
                _ => false,
            }
        };
    }
    let rises = rises!(
        Int8 => i8, Int16 => i16, Int32 => i32, Int64 => i64, Int128 => i128,
        UInt8 => u8, UInt16 => u16, UInt32 => u32, UInt64 => u64, UInt128 => u128
    );
    if !rises {
        return Ok(None);
    }
    let rows = written(count, threads, |range, rows: &mut [usize]| {
        rows.iter_mut().zip(range).for_each(|(row, position)| *row = position);
        Ok(())
    })?;
    let peers = written(count, threads, |range, peers: &mut [(usize, usize)]| {
        (peers.iter_mut().zip(range)).for_each(|(peers, position)| *peers = (position, position + 1));
        Ok(())
    })?;
    Ok(Some(Sorted {
        rows,
        in_order: true,
        order_keys: SortKeys::default(),
        parts: vec![Part {
            range: 0..count,
            partitions: vec![(0, count)],
            peers,
        }],
    }))
}

/// Whether each value of a column compares as `next` with the one after it, and none is NULL.
fn rises<T: NativeType + Ord + Send>(
    chunks: &[DataChunk],
    column: usize,
    next: Ordering,
    threads: usize,
) -> Result<bool> {
    // the first and the last value of each chunk that has rows and whose own are in order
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
        let rises = values.windows(2).all(|pair| pair[0].cmp(&pair[1]) == next);
        Ok(rises.then_some(Some((values[0], values[count - 1]))))
    })?;
    let Some(ends) = ends.into_iter().collect::<Option<Vec<_>>>() else {
        return Ok(false);
    };
    let ends: Vec<(T, T)> = ends.into_iter().flatten().collect();
    Ok(ends.windows(2).all(|pair| pair[0].1.cmp(&pair[1].0) == next))
}
