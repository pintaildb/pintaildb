//! The values of an input put into at most 256 bins, for trees: they look for the best split between bins only.

use pintaildb_common::Result;
use pintaildb_core::execution::kept_rows::KeptRowsReader;

use crate::rows::working_memory;
use crate::sample::Sample;

pub const MAX_BINS: usize = 256;
/// The bins are chosen by so many rows, or fewer where these have more than so many values, which take 25 MB while they are
/// chosen. This can't depend on `memory_limit`, or the trees would.
const SAMPLE_ROWS: std::ops::RangeInclusive<usize> = 1 << 12..=1 << 16;
const SAMPLE_VALUES: usize = 1 << 20;

/// The bins of one input.
pub struct Bins {
    /// The largest value of each bin but the last.
    edges: Vec<f64>,
    /// Where each bin has one value: that. Otherwise empty.
    values: Vec<f64>,
}

impl Bins {
    /// The bins of the first `inputs` columns.
    pub fn choose(reader: &KeptRowsReader, inputs: usize) -> Result<Vec<Self>> {
        let columns = reader.columns();
        let wanted = (SAMPLE_VALUES / columns).clamp(*SAMPLE_ROWS.start(), *SAMPLE_ROWS.end());
        let _held = working_memory(3 * wanted.min(reader.rows() as usize) * columns * size_of::<f64>())?;
        let mut sample = Sample::take(reader, wanted, 0)?;
        let rows = sample.rows;
        let columns = sample.values.chunks_exact_mut(rows).take(inputs);
        Ok(columns.map(Self::of).collect())
    }

    fn of(column: &mut [f64]) -> Self {
        column.sort_unstable_by(f64::total_cmp);
        let mut values = Vec::new();
        for value in column.iter() {
            if values.last() != Some(value) {
                values.push(*value);
                if values.len() > MAX_BINS {
                    break;
                }
            }
        }
        if values.len() <= MAX_BINS {
            let edges = values.windows(2).map(|pair| middle(pair[0], pair[1])).collect();
            return Self { edges, values };
        }
        // about as many rows in each
        let mut edges = Vec::with_capacity(MAX_BINS - 1);
        for bin in 1..MAX_BINS {
            let last = column[bin * column.len() / MAX_BINS];
            let next = column.partition_point(|value| *value <= last);
            if next < column.len() {
                edges.push(middle(last, column[next]));
            }
        }
        edges.dedup();
        Self {
            edges,
            values: Vec::new(),
        }
    }

    pub fn count(&self) -> usize {
        self.edges.len() + 1
    }

    pub fn bin(&self, value: f64) -> usize {
        self.edges.partition_point(|edge| *edge < value)
    }

    /// The largest value that goes to the left, where the rows of a node in bins up to `last` do, and those from `next` on,
    /// the next bin with any, don't: halfway between the two.
    pub fn threshold(&self, last: usize, next: usize) -> f64 {
        match self.values.is_empty() {
            true => middle(self.edges[last], self.edges[next - 1]),
            false => middle(self.values[last], self.values[next]),
        }
    }
}

/// Halfway from `a` to `b`, which is not less; less than `b` if `a` is.
fn middle(a: f64, b: f64) -> f64 {
    let middle = (a / 2.0 + b / 2.0).max(a);
    if middle < b { middle } else { a }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn thresholds_split_as_the_bins_do() {
        let few: Vec<f64> = (0..900).map(|i| f64::from(i * 7 % 13) * 0.1).collect();
        let many: Vec<f64> = (0..9000).map(|i| (f64::from(i) * 0.37).sin().powi(3)).collect();
        let near = vec![1.0, 1.0f64.next_up(), 1.0f64.next_up().next_up()];
        let mut heavy: Vec<f64> = (0..5000).map(|i| f64::from((i - 4000).max(0))).collect();
        heavy.push(-1.0);
        for column in [few, many, near, heavy, vec![5.0], vec![-1e308, 1e308]] {
            let bins = Bins::of(&mut column.clone());
            assert!(bins.count() <= MAX_BINS);
            let of: Vec<usize> = column.iter().map(|value| bins.bin(*value)).collect();
            for last in 0..bins.count() {
                for next in last + 1..bins.count().min(last + 4) {
                    let threshold = bins.threshold(last, next);
                    for (value, bin) in column.iter().zip(&of) {
                        assert!(*bin > last || *value <= threshold);
                        assert!(*bin < next || *value > threshold);
                    }
                }
            }
        }
    }
}
