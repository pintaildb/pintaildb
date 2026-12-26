//! What a fit needs of its rows: with `z = (x1, ..., xp, y)`, the sum of each `zi` and of each `zi * zj`. All sums are
//! exact, so they are the same in any order of the rows and however these are split between threads.

use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::ExactSum;

use crate::wide::{Parts, Scaled, Wide};

/// The most inputs of a model: the sums of a group then take 32 MB.
pub const MAX_INPUTS: usize = 1000;
/// How many rows are multiplied at once.
pub const BLOCK: usize = 256;
/// Of fewer rows than this, each value is added on its own.
const FEW_ROWS: usize = 8;

/// A sum of products: that of the products as DOUBLEs, and that of what rounding left out of each. What is left out is
/// 2^53 times smaller, so together they have the digits that cancel out where the values are large compared with how much
/// they vary, as those of years or timestamps.
#[derive(Clone, Copy, Default)]
struct ProductSum {
    rounded: ExactSum,
    left_out: ExactSum,
}

impl ProductSum {
    /// Adds `a[i] * b[i]` of a [`BLOCK`] of rows at most.
    fn add(&mut self, a: &[f64], b: &[f64], buffers: &mut Buffers) {
        let (rounded, left_out) = (&mut buffers.products[..a.len()], &mut buffers.left_out[..a.len()]);
        multiply(a, b, rounded, left_out);
        add_to(&mut self.rounded, rounded);
        add_to(&mut self.left_out, left_out);
    }

    fn combine(&mut self, other: &Self) {
        self.rounded.combine(&other.rounded);
        self.left_out.combine(&other.left_out);
    }

    /// With this as the sum of the products of two columns of `rows` rows whose sums are `a` and `b`, `rows * product - a *
    /// b`, rounded once. And, `whole`, `rows * product`.
    fn centred(&self, rows: u64, a: &Parts, b: &Parts, whole: bool) -> Result<(Scaled, Scaled)> {
        let rounded = Parts::of_sum(&self.rounded).ok_or_else(too_large)?;
        let left_out = Parts::of_sum(&self.left_out).ok_or_else(too_large)?;
        let add = |wide: &mut Wide| {
            wide.add_sum(&rounded, rows as i64);
            wide.add_sum(&left_out, rows as i64);
        };
        let mut wide = Wide::new();
        add(&mut wide);
        wide.add_product(a, b, -1);
        let centred = wide.value();
        let mut wide = Wide::new();
        if whole {
            add(&mut wide);
        }
        Ok((centred, wide.value()))
    }
}

/// The sums of a column alone: of its values and of their squares.
#[derive(Clone, Copy, Default)]
pub struct Column {
    sum: ExactSum,
    squares: ProductSum,
}

impl Column {
    /// Adds finite values.
    pub fn add(&mut self, values: &[f64], buffers: &mut Buffers) {
        for values in values.chunks(BLOCK) {
            add_to(&mut self.sum, values);
            self.squares.add(values, values, buffers);
        }
    }

    pub fn combine(&mut self, other: &Self) {
        self.sum.combine(&other.sum);
        self.squares.combine(&other.squares);
    }

    /// The average of its values, of which there are `rows`, more than 0.
    pub fn mean(&self, rows: u64) -> f64 {
        self.sum.value() / rows as f64
    }

    /// The variance of its `rows` values (as they are, not as a sample) times `rows^2`, rounded once.
    pub fn variance_by_rows(&self, rows: u64) -> Result<Scaled> {
        let sum = Parts::of_sum(&self.sum).ok_or_else(too_large)?;
        Ok(self.squares.centred(rows, &sum, &sum, false)?.0)
    }

    /// The variance of its `rows` values, as they are.
    pub fn variance(&self, rows: u64) -> Result<f64> {
        let variance = self.variance_by_rows(rows)?;
        let rows = rows as f64;
        Ok(Scaled::new(variance.mantissa.max(0.0) / rows / rows, variance.exponent).value())
    }
}

/// The sums of a group.
#[derive(Default)]
pub struct Moments {
    /// how many columns: the inputs and y, or 0 before the first row
    columns: usize,
    rows: u64,
    sums: Vec<ExactSum>,
    /// of columns i <= j, at `j * (j + 1) / 2 + i`
    products: Vec<ProductSum>,
}

/// Buffers of [`Moments::add`], which chunks share.
pub struct Buffers {
    products: [f64; BLOCK],
    left_out: [f64; BLOCK],
}

impl Default for Buffers {
    fn default() -> Self {
        Self {
            products: [0.0; BLOCK],
            left_out: [0.0; BLOCK],
        }
    }
}

fn place(i: usize, j: usize) -> usize {
    j * (j + 1) / 2 + i
}

impl Moments {
    pub fn rows(&self) -> u64 {
        self.rows
    }

    /// How many columns its rows have, y among them where there is one; 0 before the first.
    pub fn columns(&self) -> usize {
        self.columns
    }

    /// How many inputs its rows have beside y; `None` before the first.
    pub fn inputs(&self) -> Option<usize> {
        self.columns.checked_sub(1)
    }

    /// The bytes the sums take on the heap.
    pub fn bytes(&self) -> usize {
        self.sums.capacity() * size_of::<ExactSum>() + self.products.capacity() * size_of::<ProductSum>()
    }

    fn start(&mut self, columns: usize) -> Result<()> {
        if self.columns == columns {
            return Ok(());
        }
        if self.columns != 0 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!(
                    "The lists of inputs of a model must all have the same length, got {} and {}",
                    self.columns - 1,
                    columns - 1
                ),
            ));
        }
        self.columns = columns;
        self.sums = vec![ExactSum::default(); columns];
        self.products = vec![ProductSum::default(); columns * (columns + 1) / 2];
        Ok(())
    }

    /// Adds rows given by column: `columns` columns of `values.len() / columns` finite values each.
    pub fn add(&mut self, columns: usize, values: &[f64], buffers: &mut Buffers) -> Result<()> {
        self.start(columns)?;
        let rows = values.len() / columns;
        self.rows += rows as u64;
        for from in (0..rows).step_by(BLOCK) {
            let count = BLOCK.min(rows - from);
            let column = |i: usize| &values[i * rows + from..][..count];
            for (i, sum) in self.sums.iter_mut().enumerate() {
                add_to(sum, column(i));
            }
            let mut products = self.products.iter_mut();
            for j in 0..columns {
                for (i, sum) in products.by_ref().take(j + 1).enumerate() {
                    sum.add(column(i), column(j), buffers);
                }
            }
        }
        Ok(())
    }

    pub fn combine(&mut self, other: &Self) -> Result<()> {
        if other.columns == 0 {
            return Ok(());
        }
        self.start(other.columns)?;
        self.rows += other.rows;
        for (sum, other) in self.sums.iter_mut().zip(&other.sums) {
            sum.combine(other);
        }
        for (sum, other) in self.products.iter_mut().zip(&other.products) {
            sum.combine(other);
        }
        Ok(())
    }

    /// The sum of each column, not rounded.
    pub fn sums(&self) -> Result<Vec<Parts>> {
        self.sums
            .iter()
            .map(|sum| Parts::of_sum(sum).ok_or_else(too_large))
            .collect()
    }

    /// The average of column `i`, of which there must be rows.
    pub fn mean(&self, i: usize) -> f64 {
        self.sums[i].value() / self.rows as f64
    }

    /// Of columns `i <= j`, `rows * sum(zi * zj) - sum(zi) * sum(zj)`, rounded once: their covariance times `rows^2`. And
    /// `rows * sum(zi * zj)`.
    pub fn centred(&self, sums: &[Parts], i: usize, j: usize) -> Result<(Scaled, Scaled)> {
        self.products[place(i, j)].centred(self.rows, &sums[i], &sums[j], i == j)
    }
}

/// The error of values whose products, or what is made of them, are too large for a DOUBLE.
pub fn too_large() -> Error {
    Error::new(
        ErrorKind::OutOfRange,
        "The values of a model are too large to multiply: divide them by a constant first",
    )
}

pub fn add_to(sum: &mut ExactSum, values: &[f64]) {
    if values.len() < FEW_ROWS {
        values.iter().for_each(|&value| sum.add(value));
    } else {
        sum.add_all(values);
    }
}

/// `a * b` into `rounded` and what rounding left out of it into `left_out`: exactly, but for products so small that this
/// has bits below those of a DOUBLE.
fn multiply(a: &[f64], b: &[f64], rounded: &mut [f64], left_out: &mut [f64]) {
    for (((&a, &b), rounded), left_out) in a.iter().zip(b).zip(rounded.iter_mut()).zip(left_out.iter_mut()) {
        *rounded = a * b;
        *left_out = left_out_of(a, b, *rounded);
    }
    // where the halves of [`left_out_of`] don't work: near the ends of what a DOUBLE holds
    if cfg!(not(any(target_arch = "aarch64", target_feature = "fma"))) {
        const LARGE: f64 = 1e290;
        const SMALL: f64 = 1e-280;
        let mut ends = false;
        for ((&a, &b), &rounded) in a.iter().zip(b).zip(rounded.iter()) {
            let small = (rounded.abs() < SMALL) & (a != 0.0) & (b != 0.0);
            ends |= small | (a.abs() > LARGE) | (b.abs() > LARGE) | (rounded.abs() > LARGE);
        }
        if ends {
            for (((&a, &b), &rounded), left_out) in a.iter().zip(b).zip(rounded.iter()).zip(left_out.iter_mut()) {
                *left_out = a.mul_add(b, -rounded);
            }
        }
    }
    // an infinite product: the sum of the products says so
    for (rounded, left_out) in rounded.iter().zip(left_out) {
        if !rounded.is_finite() {
            *left_out = 0.0;
        }
    }
}

/// `a * b - rounded`, where `rounded` is `a * b` rounded: a DOUBLE itself.
#[cfg(any(target_arch = "aarch64", target_feature = "fma"))]
#[inline(always)]
fn left_out_of(a: f64, b: f64, rounded: f64) -> f64 {
    a.mul_add(b, -rounded)
}

/// `a * b - rounded`, where `rounded` is `a * b` rounded. Without an instruction for it `mul_add` is a slow call, so the
/// factors are cut into halves, whose products are exact (Dekker, "A floating-point technique for extending the available
/// precision").
#[cfg(not(any(target_arch = "aarch64", target_feature = "fma")))]
#[inline(always)]
fn left_out_of(a: f64, b: f64, rounded: f64) -> f64 {
    let halves = |value: f64| {
        let scaled = value * 134_217_729.0; // 2^27 + 1
        let high = scaled - (scaled - value);
        (high, value - high)
    };
    let ((a_high, a_low), (b_high, b_low)) = (halves(a), halves(b));
    ((a_high * b_high - rounded) + a_high * b_low + a_low * b_high) + a_low * b_low
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_rounding_left_out_is_that_of_fma() {
        let mut state = 1u64;
        let mut next = || {
            state = state
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            state
        };
        for spread in [4, 300, 1000] {
            let mut value = || {
                let exponent = 1023 - spread / 2 + next() % spread;
                f64::from_bits(next() >> 12 | exponent << 52 | (next() >> 63) << 63)
            };
            let a: Vec<f64> = (0..200).map(|_| value()).collect();
            let b: Vec<f64> = (0..200).map(|_| value()).collect();
            let (mut rounded, mut left_out) = ([0.0; 200], [0.0; 200]);
            multiply(&a, &b, &mut rounded, &mut left_out);
            for i in 0..200 {
                assert_eq!(rounded[i], a[i] * b[i]);
                assert_eq!(left_out[i], a[i].mul_add(b[i], -rounded[i]), "{} * {}", a[i], b[i]);
            }
        }
    }

    #[test]
    fn the_split_of_the_rows_does_not_matter() {
        let rows = 1000;
        let values: Vec<f64> = (0..3 * rows).map(|i| ((i * 7919) % 1009) as f64 * 0.37 + 1e9).collect();
        let mut whole = Moments::default();
        whole.add(3, &values, &mut Buffers::default()).unwrap();
        // a few rows at a time, into two states, from the last
        let mut parts = [Moments::default(), Moments::default()];
        for (i, from) in (0..rows).step_by(7).rev().enumerate() {
            let count = 7.min(rows - from);
            let part: Vec<f64> = (0..3)
                .flat_map(|c| values[c * rows + from..][..count].to_vec())
                .collect();
            parts[i % 2].add(3, &part, &mut Buffers::default()).unwrap();
        }
        let [mut first, second] = parts;
        first.combine(&second).unwrap();
        assert_eq!(first.rows(), whole.rows());
        let (a, b) = (first.sums().unwrap(), whole.sums().unwrap());
        for j in 0..3 {
            for i in 0..=j {
                assert_eq!(first.centred(&a, i, j).unwrap(), whole.centred(&b, i, j).unwrap());
            }
        }
    }

    /// Not a check: prints what a row costs, and what the sums of what rounding left out are of that. For
    /// `cargo test --release -p pintaildb-ml -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn cost_of_a_row() {
        for inputs in [1, 10, 100] {
            let columns = inputs + 1;
            let rows = 2048;
            let values: Vec<f64> = (0..columns * rows).map(|i| (i * 7919 % 10007) as f64 * 0.37).collect();
            let rounds = 40_000 / (columns * columns) + 3;
            let best = |run: &mut dyn FnMut()| {
                let times = (0..7).map(|_| {
                    let start = std::time::Instant::now();
                    (0..rounds).for_each(|_| run());
                    start.elapsed().as_nanos() as f64 / (rounds * rows) as f64
                });
                times.fold(f64::INFINITY, f64::min)
            };
            let mut moments = Moments::default();
            let mut buffers = Buffers::default();
            let both = best(&mut || moments.add(columns, &values, &mut buffers).unwrap());
            let mut sums = vec![ExactSum::default(); columns * (columns + 1) / 2];
            let mut products = [0.0; BLOCK];
            let one = best(&mut || {
                for from in (0..rows).step_by(BLOCK) {
                    let column = |i: usize| &values[i * rows + from..][..BLOCK];
                    let mut sums = sums.iter_mut();
                    for j in 0..columns {
                        for (i, sum) in sums.by_ref().take(j + 1).enumerate() {
                            for ((product, a), b) in products.iter_mut().zip(column(i)).zip(column(j)) {
                                *product = a * b;
                            }
                            add_to(sum, &products);
                        }
                    }
                }
            });
            assert!(moments.rows() > 0 && sums[0].value() >= 0.0);
            println!("{inputs} inputs: {both:.1} ns a row, {one:.1} without what rounding left out");
        }
    }
}
