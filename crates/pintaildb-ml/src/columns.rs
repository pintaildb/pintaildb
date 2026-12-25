//! The sums of each input alone, without those of pairs: for what needs only the mean and the variance of inputs.

use pintaildb_common::Result;

use crate::moments::{Buffers, Moments};
use crate::rows::different_lengths;
use crate::wide::Scaled;

/// The sums of a group: of each input, and of its square.
#[derive(Default)]
pub struct Columns {
    inputs: Vec<Moments>,
}

impl Columns {
    /// How many inputs its rows have, 0 before the first.
    pub fn inputs(&self) -> usize {
        self.inputs.len()
    }

    pub fn rows(&self) -> u64 {
        self.inputs.first().map_or(0, Moments::rows)
    }

    /// Adds rows given by column: `inputs` columns of finite values. `function` is for errors.
    pub fn add(&mut self, function: &str, inputs: usize, values: &[f64], buffers: &mut Buffers) -> Result<()> {
        self.start(function, inputs)?;
        for (moments, values) in self.inputs.iter_mut().zip(values.chunks(values.len() / inputs)) {
            moments.add(1, values, buffers)?;
        }
        Ok(())
    }

    pub fn combine(&mut self, function: &str, other: &Self) -> Result<()> {
        if other.inputs.is_empty() {
            return Ok(());
        }
        self.start(function, other.inputs.len())?;
        for (target, source) in self.inputs.iter_mut().zip(&other.inputs) {
            target.combine(source)?;
        }
        Ok(())
    }

    fn start(&mut self, function: &str, inputs: usize) -> Result<()> {
        if self.inputs.is_empty() {
            self.inputs.resize_with(inputs, Moments::default);
        }
        match self.inputs.len() {
            have if have != inputs => Err(different_lengths(function, have, inputs)),
            _ => Ok(()),
        }
    }

    /// The mean of input `i`, of which there must be rows.
    pub fn mean(&self, i: usize) -> f64 {
        self.inputs[i].mean(0)
    }

    /// The variance of input `i` (of the rows as they are, not as a sample) times the square of their number.
    pub fn variance_by_rows(&self, i: usize) -> Result<Scaled> {
        let moments = &self.inputs[i];
        Ok(moments.centred(&moments.sums()?, 0, 0)?.0)
    }

    /// The variance of input `i`, of the rows as they are.
    pub fn variance(&self, i: usize) -> Result<f64> {
        let rows = self.rows() as f64;
        let variance = self.variance_by_rows(i)?;
        Ok(Scaled::new(variance.mantissa.max(0.0) / rows / rows, variance.exponent).value())
    }

    /// The bytes the sums take on the heap.
    pub fn bytes(&self) -> usize {
        self.inputs.capacity() * size_of::<Moments>() + self.inputs.iter().map(Moments::bytes).sum::<usize>()
    }
}
