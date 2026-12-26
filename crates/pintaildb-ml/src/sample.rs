//! Rows chosen at random, and random numbers, that are the same in every run and whatever the order of the rows.

use std::cmp::Ordering;

use pintaildb_common::Result;
use pintaildb_core::execution::kept_rows::{KeptRowsReader, RowsBlock};

/// The order of two rows by their values, of which none is NaN.
pub fn compare(a: &[f64], b: &[f64]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| a.total_cmp(b))
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

/// The values of a row of a block.
pub fn row_of(block: RowsBlock<'_>, row: usize, inputs: usize) -> Vec<f64> {
    (0..inputs).map(|input| block.column(input)[row]).collect()
}

/// Rows in an order that is random but always the same: that of a hash of their values and the seed.
pub struct Sample {
    /// column by column
    pub values: Vec<f64>,
    pub rows: usize,
}

impl Sample {
    /// The `wanted` rows with the lowest hashes, or all.
    pub fn take(reader: &KeptRowsReader, wanted: usize, seed: i64) -> Result<Self> {
        let inputs = reader.columns();
        // the highest hash that is still in the sample
        let mut highest = u64::MAX;
        if reader.rows() > wanted as u64 {
            let mut lowest: Vec<u64> = Vec::new();
            let parts = reader.read(
                || (Vec::new(), Vec::new()),
                |(lowest, hashes): &mut (Vec<u64>, Vec<u64>), block| {
                    hash(block, inputs, seed, hashes);
                    lowest.extend_from_slice(hashes);
                    if lowest.len() > 2 * wanted {
                        lowest.select_nth_unstable(wanted - 1);
                        lowest.truncate(wanted);
                    }
                    Ok(())
                },
            )?;
            for (part, _) in parts {
                lowest.extend(part);
            }
            highest = *lowest.select_nth_unstable(wanted - 1).1;
        }
        // Rows with that hash are the same row many times, and may be too many: one is kept.
        type Found = (Vec<(u64, Vec<f64>)>, Option<Vec<f64>>, Vec<u64>);
        let parts = reader.read(
            || (Vec::new(), None, Vec::new()),
            |(found, last, hashes): &mut Found, block| {
                hash(block, inputs, seed, hashes);
                for (row, &hash) in hashes.iter().enumerate() {
                    if hash < highest || (highest == u64::MAX) {
                        found.push((hash, row_of(block, row, inputs)));
                    } else if hash == highest {
                        let row = row_of(block, row, inputs);
                        if last.as_ref().is_none_or(|last| compare(&row, last).is_lt()) {
                            *last = Some(row);
                        }
                    }
                }
                Ok(())
            },
        )?;
        let (mut found, mut last) = (Vec::new(), None::<Vec<f64>>);
        for (part, other, _) in parts {
            found.extend(part);
            last = match (last, other) {
                (Some(a), Some(b)) => Some(if compare(&b, &a).is_lt() { b } else { a }),
                (a, b) => a.or(b),
            };
        }
        found.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| compare(&a.1, &b.1)));
        let copies = last
            .iter()
            .flat_map(|last| std::iter::repeat_n(last, wanted.saturating_sub(found.len())));
        let rows: Vec<&Vec<f64>> = found.iter().map(|(_, row)| row).chain(copies).collect();
        let mut values = Vec::with_capacity(rows.len() * inputs);
        for input in 0..inputs {
            values.extend(rows.iter().map(|row| row[input]));
        }
        Ok(Self {
            rows: rows.len(),
            values,
        })
    }
}

/// The steps of splitmix64, which spread a number over all bits.
pub fn mix(value: u64) -> u64 {
    let value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

pub const GOLDEN: u64 = 0x9e37_79b9_7f4a_7c15;

/// The hash of each row of a block.
pub fn hash(block: RowsBlock<'_>, inputs: usize, seed: i64, hashes: &mut Vec<u64>) {
    hashes.clear();
    hashes.resize(block.rows, mix((seed as u64).wrapping_add(GOLDEN)));
    for input in 0..inputs {
        for (hash, value) in hashes.iter_mut().zip(block.column(input)) {
            *hash = mix(hash.wrapping_add(GOLDEN) ^ value.to_bits());
        }
    }
}

/// splitmix64
pub struct Random(u64);

impl Random {
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(GOLDEN);
        mix(self.0)
    }

    /// From 0 to below 1.
    pub fn share(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub fn below(&mut self, count: usize) -> usize {
        ((self.share() * count as f64) as usize).min(count - 1)
    }
}
