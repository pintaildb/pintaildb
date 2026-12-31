//! Whether no two rows of a table have the same value in a column, for the passes a proof of that lets do more than a
//! guess from the number of distinct values would. It reads the column, once per state of the table's rows, so ask only
//! where the plan gains more than that costs.

use super::statistics::column_statistics;
use crate::catalog::TableCatalogEntry;
use crate::execution::{interrupt, temporary, workers};
use pintaildb_common::Result;
use pintaildb_common::types::PhysicalType;
use pintaildb_common::value::Value;
use pintaildb_common::vector::Vector;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// The most bits of the range of the values per row: what an INTEGER column takes.
const MAX_BITS_PER_ROW: u64 = 32;
/// How many chunks of rows in memory a thread takes at once.
const CHUNKS: usize = 60;

/// Whether `column` of `table`, of an integer type, has no value in two rows. NULLs don't count: there can be any
/// number. `false` too where that would take too long to tell: of another type, or values so far
/// apart that they need more than `bytes` of memory. Whoever asks keeps others from changing the rows until the query
/// has read them.
pub(super) fn is_unique(table: &Arc<TableCatalogEntry>, column: usize, bytes: usize) -> bool {
    let state = {
        let cached = table.statistics.lock();
        if let Some((state, unique)) = cached.unique.get(&column)
            && *state == cached.state()
        {
            return *unique;
        }
        cached.state()
    };
    // (an interrupt ends the query where it is checked next)
    let unique = read_unique(table, column, bytes).unwrap_or(false);
    let mut cached = table.statistics.lock();
    if cached.state() != state {
        // somebody wrote meanwhile, and it isn't known what this saw of it
        return false;
    }
    cached.unique.insert(column, (state, unique));
    unique
}

fn read_unique(table: &Arc<TableCatalogEntry>, column: usize, bytes: usize) -> Result<bool> {
    let rows = table.row_count() as u64;
    if rows < 2 {
        return Ok(true);
    }
    let Some(statistics) = column_statistics(table, column) else {
        return Ok(false);
    };
    let bound = |value: &Option<Value>| value.as_ref().and_then(Value::as_i128);
    let (Some(min), Some(max)) = (bound(&statistics.min), bound(&statistics.max)) else {
        return Ok(false);
    };
    let Some(seen) = Seen::new(min, max, rows.saturating_mul(MAX_BITS_PER_ROW).min(bytes as u64 * 8)) else {
        return Ok(false);
    };
    let threads = temporary::current().threads();
    match table.source_or_rows() {
        Ok(source) => {
            workers::parts(threads, source.group_count(), |group| {
                interrupt::check()?;
                if seen.repeated() {
                    return Ok(());
                }
                let Some(mut vectors) = source.group_vectors(group, &[column.into()])? else {
                    let chunk = source.read_group(group, &[column])?;
                    seen.add(chunk.column(0), chunk.len());
                    return Ok(());
                };
                while let Some(chunk) = vectors.next_chunk()? {
                    seen.add(chunk.column(0), chunk.len());
                }
                Ok(())
            })?;
        }
        Err(rows) => {
            let chunks: Vec<_> = rows.chunks().collect();
            workers::parts(threads, chunks.len().div_ceil(CHUNKS), |part| {
                interrupt::check()?;
                for chunk in chunks.iter().skip(part * CHUNKS).take(CHUNKS) {
                    seen.add(chunk.column(column), chunk.len());
                }
                Ok(())
            })?;
        }
    }
    Ok(!seen.repeated())
}

/// The values that came so far, a bit each, which any number of threads add to.
struct Seen {
    /// the least value, as the bits it has in a 64-bit integer
    min: u64,
    bits: u64,
    words: Vec<AtomicU64>,
    repeated: AtomicBool,
}

impl Seen {
    /// Of values from `min` to `max`, if that takes at most `most` bits.
    fn new(min: i128, max: i128, most: u64) -> Option<Self> {
        let bits = u64::try_from(max.checked_sub(min)?.checked_add(1)?).ok()?;
        if bits > most {
            return None;
        }
        Some(Self {
            min: min as u64,
            bits,
            words: (0..usize::try_from(bits.div_ceil(64)).ok()?)
                .map(|_| AtomicU64::new(0))
                .collect(),
            repeated: AtomicBool::new(false),
        })
    }

    /// Whether a value came twice, or one that this can't tell.
    fn repeated(&self) -> bool {
        self.repeated.load(Ordering::Relaxed)
    }

    fn add(&self, column: &Vector, count: usize) {
        let format = column.to_unified(count);
        macro_rules! add {
            ($t:ty) => {{
                let data = format.data::<$t>();
                self.add_all((0..count).filter_map(|row| {
                    let index = format.sel.get(row);
                    // (the bits of the value in a 64-bit integer, with its sign)
                    format.validity.is_valid(index).then(|| data[index] as u64)
                }))
            }};
        }
        let unique = match column.physical_type() {
            PhysicalType::Int8 => add!(i8),
            PhysicalType::Int16 => add!(i16),
            PhysicalType::Int32 => add!(i32),
            PhysicalType::Int64 => add!(i64),
            PhysicalType::UInt8 => add!(u8),
            PhysicalType::UInt16 => add!(u16),
            PhysicalType::UInt32 => add!(u32),
            PhysicalType::UInt64 => add!(u64),
            _ => false,
        };
        if !unique {
            self.repeated.store(true, Ordering::Relaxed);
        }
    }

    /// Whether none of `values` came before. The bits of values next to each other go into their word at once.
    fn add_all(&self, values: impl Iterator<Item = u64>) -> bool {
        let (mut word, mut mask) = (0, 0u64);
        for value in values {
            let place = value.wrapping_sub(self.min);
            if place >= self.bits {
                return false;
            }
            let (at, bit) = ((place / 64) as usize, 1u64 << (place % 64));
            if at != word {
                if self.words[word].fetch_or(mask, Ordering::Relaxed) & mask != 0 {
                    return false;
                }
                (word, mask) = (at, 0);
            }
            if mask & bit != 0 {
                return false;
            }
            mask |= bit;
        }
        self.words[word].fetch_or(mask, Ordering::Relaxed) & mask == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pintaildb_common::types::{LogicalType, NativeType};

    fn unique<T: NativeType + Into<i128> + Default>(ty: LogicalType, values: &[Option<T>]) -> bool {
        let numbers = || values.iter().flatten().map(|v| (*v).into());
        let seen = Seen::new(numbers().min().unwrap(), numbers().max().unwrap(), u64::MAX).unwrap();
        // two values at a time, as chunks of a table
        for chunk in values.chunks(2) {
            let mut column = Vector::new(ty.clone(), chunk.len());
            for (row, value) in chunk.iter().enumerate() {
                column.data_mut::<T>()[row] = value.unwrap_or_default();
                if value.is_none() {
                    column.validity_mut().set_invalid(row);
                }
            }
            seen.add(&column, chunk.len());
        }
        !seen.repeated()
    }

    #[test]
    fn a_value_that_comes_twice_is_found() {
        let some = |values: &[i8]| values.iter().map(|v| Some(*v)).collect::<Vec<_>>();
        let nulls = [Some(-3), Some(100), None, Some(0), None, Some(64), Some(63)];
        assert!(unique::<i8>(LogicalType::TINYINT, &nulls));
        // in another chunk, in the same one, and in another word
        for values in [
            &[-3, 100, 5, 0, -3][..],
            &[1, 1],
            &[1, 120, 120, 1],
            &[0, 64, 1, 127, 64],
        ] {
            assert!(!unique::<i8>(LogicalType::TINYINT, &some(values)));
            let wide: Vec<_> = some(values).iter().map(|v| v.map(i64::from)).collect();
            assert!(!unique::<i64>(LogicalType::BIGINT, &wide));
        }
        let least = [Some(i64::MIN), Some(i64::MIN + 200), Some(i64::MIN + 64)];
        assert!(unique::<i64>(LogicalType::BIGINT, &least));
        let greatest = [Some(u64::MAX), Some(u64::MAX - 70), Some(u64::MAX - 1)];
        assert!(unique::<u64>(LogicalType::UBIGINT, &greatest));
        assert!(!unique::<u64>(LogicalType::UBIGINT, &[greatest, greatest].concat()));
    }

    #[test]
    fn values_too_far_apart_are_not_told() {
        assert!(Seen::new(0, 1000, 1000).is_none());
        assert!(Seen::new(0, 999, 1000).is_some());
        assert!(Seen::new(i128::from(i64::MIN), i128::from(u64::MAX), u64::MAX).is_none());
    }
}
