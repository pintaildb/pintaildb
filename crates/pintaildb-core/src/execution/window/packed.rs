//! Rows sorted by one number each, which has the values of the window's partitions and orders and the row: no sort keys
//! are made where those are columns of integers, decimals, dates or times whose values are near enough to each other.

use super::frame_index::written;
use super::{Sorted, parts_of, per_chunk, sort_entries};
use crate::execution::workers;
use crate::function::aggregates::ordered_as_stored;
use crate::planner::expression::{BoundExprKind, BoundWindow};
use pintaildb_common::Result;
use pintaildb_common::sort_key::{NullOrder, OrderModifiers, OrderType, SortKeys};
use pintaildb_common::types::PhysicalType;
use pintaildb_common::vector::{DataChunk, Vector};

/// The numbers rows are sorted by.
pub(super) trait Word: Copy + Ord + Send + Sync + Default {
    /// The last bits of `bits`.
    fn of(bits: u128) -> Self;
    fn bits(self) -> u128;
    /// This with the bits of `code` from `shift` on, where it has none yet.
    fn with(self, code: u128, shift: u32) -> Self;
}

macro_rules! word {
    ($($t:ty),*) => {$(
        impl Word for $t {
            #[inline]
            fn of(bits: u128) -> Self {
                bits as Self
            }
            #[inline]
            fn bits(self) -> u128 {
                self as u128
            }
            #[inline]
            fn with(self, code: u128, shift: u32) -> Self {
                self | (code as Self) << shift
            }
        }
    )*};
}
word!(u64, u128);

/// Runs `$body` with `$t` as the type `$column` stores its integers as.
macro_rules! with_integer {
    ($column:expr, $t:ident => $body:expr) => {
        with_integer!(@ $column, $t, $body, Int8 => i8, Int16 => i16, Int32 => i32, Int64 => i64, Int128 => i128,
            UInt8 => u8, UInt16 => u16, UInt32 => u32, UInt64 => u64)
    };
    (@ $column:expr, $t:ident, $body:expr, $($physical:ident => $native:ty),*) => {
        match $column.physical_type() {
            $(PhysicalType::$physical => {
                type $t = $native;
                $body
            })*
            other => unreachable!("{other:?} is not one of the integers"),
        }
    };
}

/// The values a column has.
#[derive(Clone, Copy, Default)]
struct Values {
    /// the least and the greatest
    bounds: Option<(i128, i128)>,
    nulls: bool,
}

impl Values {
    fn of(column: &Vector, count: usize) -> Self {
        let validity = column.validity();
        let nulls = !validity.all_valid() && (0..count).any(|row| !validity.is_valid(row));
        let bounds = with_integer!(column, T => {
            let data = &column.data::<T>()[..count];
            if nulls {
                let values = || (0..count).filter(|&row| validity.is_valid(row)).map(|row| data[row]);
                values().min().zip(values().max())
            } else {
                data.iter().copied().min().zip(data.iter().copied().max())
            }
            .map(|(least, greatest)| (least as i128, greatest as i128))
        });
        Self { bounds, nulls }
    }

    fn and(self, other: Self) -> Self {
        let bounds = match (self.bounds, other.bounds) {
            (Some(a), Some(b)) => Some((a.0.min(b.0), a.1.max(b.1))),
            (a, b) => a.or(b),
        };
        Self {
            bounds,
            nulls: self.nulls || other.nulls,
        }
    }
}

/// How the values of a column become numbers from 0 on that order as they do.
#[derive(Clone, Copy)]
struct Codes {
    /// the value whose number is the least
    first: i128,
    descending: bool,
    /// what is added to the numbers of values: 1 where NULL has 0
    base: u128,
    null: u128,
    bits: u32,
    shift: u32,
}

impl Codes {
    /// `None` where the values are too far from each other.
    fn new(values: Values, modifiers: OrderModifiers) -> Option<Self> {
        let (least, greatest) = values.bounds.unwrap_or((0, 0));
        let range = greatest.checked_sub(least)? as u128;
        let last = range + u128::from(values.nulls);
        let nulls_first = values.nulls && modifiers.nulls == NullOrder::NullsFirst;
        let descending = modifiers.order == OrderType::Descending;
        Some(Self {
            first: if descending { greatest } else { least },
            descending,
            base: u128::from(nulls_first),
            null: if nulls_first { 0 } else { last },
            bits: u128::BITS - last.leading_zeros(),
            shift: 0,
        })
    }

    /// Adds the numbers of the first rows of `column` to `entries`.
    fn add<W: Word>(&self, column: &Vector, entries: &mut [W]) {
        if self.bits == 0 {
            return;
        }
        let &Self {
            first,
            descending,
            base,
            null,
            shift,
            ..
        } = self;
        let validity = column.validity();
        with_integer!(column, T => {
            let data = &column.data::<T>()[..entries.len()];
            let code = |value: T| {
                let value = value as i128;
                (if descending { first - value } else { value - first }) as u128 + base
            };
            if validity.all_valid() {
                for (entry, &value) in entries.iter_mut().zip(data) {
                    *entry = entry.with(code(value), shift);
                }
            } else {
                for (row, (entry, &value)) in entries.iter_mut().zip(data).enumerate() {
                    *entry = entry.with(if validity.is_valid(row) { code(value) } else { null }, shift);
                }
            }
        });
    }
}

/// The rows of `window` in order, if its partitions and orders are such columns.
pub(super) fn sorted(
    window: &BoundWindow,
    chunks: &[DataChunk],
    count: usize,
    threads: usize,
) -> Result<Option<Sorted>> {
    let partitions = (window.partitions.iter()).map(|partition| (partition, OrderModifiers::ASC_NULLS_LAST));
    let orders = window.orders.iter().map(|(order, modifiers)| (order, *modifiers));
    let mut columns = Vec::new();
    for (key, modifiers) in partitions.chain(orders) {
        let &BoundExprKind::Reference(column) = &key.kind else {
            return Ok(None);
        };
        // an `i128` has all values of these but those of a UHUGEINT
        if !ordered_as_stored(&key.return_type) || key.return_type.physical_type() == PhysicalType::UInt128 {
            return Ok(None);
        }
        columns.push((column, modifiers));
    }
    let found = per_chunk(chunks, threads, |chunk| {
        let read = columns.iter().map(|&(column, _)| {
            let mut column = chunk.column(column).clone();
            column.flatten(chunk.len());
            let values = Values::of(&column, chunk.len());
            (column, values)
        });
        Ok((chunk.len(), read.collect::<Vec<(Vector, Values)>>()))
    })?;
    // the row takes the last bits, the last order those before it, and the first partition the first ones
    let row_bits = usize::BITS - (count - 1).leading_zeros();
    let mut taken = row_bits;
    let mut order_bits = row_bits;
    let mut codes = Vec::with_capacity(columns.len());
    for (at, &(_, modifiers)) in columns.iter().enumerate().rev() {
        let values = (found.iter()).fold(Values::default(), |values, (_, read)| values.and(read[at].1));
        let Some(code) = Codes::new(values, modifiers) else {
            return Ok(None);
        };
        codes.push(Codes { shift: taken, ..code });
        taken += code.bits;
        if taken > u128::BITS {
            return Ok(None);
        }
        if at >= window.partitions.len() {
            order_bits = taken;
        }
    }
    codes.reverse();
    let bits = Bits {
        row: row_bits,
        order: order_bits,
    };
    if taken <= u64::BITS {
        sort::<u64>(&found, &codes, bits, count, threads).map(Some)
    } else {
        sort::<u128>(&found, &codes, bits, count, threads).map(Some)
    }
}

/// Which of the last bits of a number are of the row, and which of that or the orders.
#[derive(Clone, Copy)]
struct Bits {
    row: u32,
    order: u32,
}

fn sort<W: Word>(
    found: &[(usize, Vec<(Vector, Values)>)],
    codes: &[Codes],
    bits: Bits,
    count: usize,
    threads: usize,
) -> Result<Sorted> {
    let mut entries = vec![W::default(); count];
    let mut rest = entries.as_mut_slice();
    let mut tasks = Vec::new();
    let mut first = 0;
    for chunks in found.chunks(found.len().div_ceil(threads * 4).max(1)) {
        let mut places;
        let len = chunks.iter().map(|(len, _)| len).sum();
        (places, rest) = rest.split_at_mut(len);
        let mut row = first;
        first += len;
        tasks.push(move || {
            for (len, columns) in chunks {
                let entries;
                (entries, places) = std::mem::take(&mut places).split_at_mut(*len);
                for entry in entries.iter_mut() {
                    *entry = W::of(row as u128);
                    row += 1;
                }
                for ((column, _), codes) in columns.iter().zip(codes) {
                    codes.add(column, entries);
                }
            }
            Ok(())
        });
    }
    workers::each(tasks)?;
    let in_order = sort_entries(&mut entries, threads)?;
    let row_mask = !(u128::MAX.checked_shl(bits.row).unwrap_or(0));
    let rows = written(count, threads, |range, rows: &mut [usize]| {
        for (row, entry) in rows.iter_mut().zip(&entries[range]) {
            *row = (entry.bits() & row_mask) as usize;
        }
        Ok(())
    })?;
    // two rows are of one partition, or are peers, where their numbers differ in later bits alone
    let key = |at: usize, last: u32| entries[at].bits().checked_shr(last).unwrap_or(0);
    let parts = parts_of(
        count,
        threads,
        |at| key(at, bits.order) == key(at - 1, bits.order),
        |a, b| key(a, bits.row).cmp(&key(b, bits.row)),
    )?;
    Ok(Sorted {
        rows,
        in_order,
        backwards: false,
        order_keys: SortKeys::default(),
        parts,
    })
}
