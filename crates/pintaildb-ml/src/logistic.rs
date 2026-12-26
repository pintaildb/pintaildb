//! `logistic_regression`, `logistic_predict` and `logistic_proba`: how likely a label is TRUE, by the inputs.

use std::sync::Arc;

use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::kept_rows::{KeptRows, KeptRowsReader, RowsBlock};
use pintaildb_core::execution::temporary::current;
use pintaildb_core::function::ExactSum;
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::linear::each_value;
use crate::moments::{Buffers, Column, add_to};
use crate::rows::{
    Lists, Taken, by_state, different_lengths, double, inputs_type, invalid, set_list, state_mut, take_rows,
    working_memory,
};
use crate::solve::solve;

const FIT: &str = "logistic_regression";

/// The penalty where none is given: that of scikit-learn (`C = 1`).
const ALPHA: f64 = 1.0;
/// The most steps of a fit. One takes about 6; it is only where no weights are the best that it takes more.
const MOST_STEPS: usize = 100;
/// A step that changes no weight by more than this part is the last: each step doubles the digits that are right.
const LAST_STEP: f64 = 1e-9;
/// An input of which less than this part is left without those before it follows from them.
const DEPENDENT: f64 = 1e-9;
/// Without a penalty, where the probabilities of all rows together can change by less than this, the inputs tell the labels
/// apart without an error. Then larger weights are always better, and none are the best.
const SEPARATED: f64 = 1e-6;

fn model_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("intercept".to_string(), LogicalType::DOUBLE),
        ("weights".to_string(), inputs_type()),
        ("n".to_string(), LogicalType::BIGINT),
        ("iterations".to_string(), LogicalType::INTEGER),
        ("converged".to_string(), LogicalType::BOOLEAN),
    ])
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let mut fits = Vec::new();
    // (numbers of all types become DOUBLEs without a cast in the query)
    for label in [LogicalType::BOOLEAN, LogicalType::DOUBLE] {
        let numbers = label == LogicalType::DOUBLE;
        for penalty in [false, true] {
            let mut arguments = vec![label.clone(), inputs_type()];
            arguments.extend(penalty.then_some(LogicalType::DOUBLE));
            let fit = Arc::new(LogisticRegression { numbers, penalty });
            fits.push(user_aggregate_function(FIT, arguments, model_type(), fit));
        }
    }
    functions.register_aggregate(user_aggregate_set(FIT, fits))?;
    for (name, probability) in [("logistic_predict", false), ("logistic_proba", true)] {
        functions.register_scalar(ScalarUdfSet {
            name: name.to_string(),
            functions: vec![ScalarUdfOverload {
                name: name.to_string(),
                arguments: vec![model_type(), inputs_type()],
                varargs: None,
                return_type: match probability {
                    true => LogicalType::DOUBLE,
                    false => LogicalType::BOOLEAN,
                },
                special_handling: false,
                volatile: false,
                function: Arc::new(Predict { name, probability }),
            }],
        })?;
    }
    Ok(())
}

/// `logistic_regression(label, x)`, and with `penalty` `logistic_regression(label, x, alpha)`.
struct LogisticRegression {
    /// whether the labels are numbers: 0 for FALSE and 1 for TRUE
    numbers: bool,
    penalty: bool,
}

#[derive(Default)]
struct LogisticState {
    /// the inputs, and the label as 0 or 1
    rows: KeptRows,
    /// whether a fit took the rows
    used: bool,
    alpha: Option<f64>,
}

impl LogisticState {
    fn set_alpha(&mut self, alpha: f64) -> Result<()> {
        if !(alpha >= 0.0 && alpha.is_finite()) {
            return Err(invalid(format!(
                "{FIT}: alpha must be a number that is not negative, got {alpha}"
            )));
        }
        match self.alpha {
            Some(have) if have != alpha => Err(invalid(format!(
                "{FIT}: alpha must be the same for all rows of a model, got {have} and {alpha}"
            ))),
            _ => {
                self.alpha = Some(alpha);
                Ok(())
            }
        }
    }

    /// Checks that rows of `inputs` inputs can join those it has.
    fn check(&self, inputs: usize) -> Result<()> {
        match self.rows.columns() {
            have if have != 0 && have != inputs + 1 => Err(different_lengths(FIT, have - 1, inputs)),
            _ => Ok(()),
        }
    }
}

impl AggregateUdf for LogisticRegression {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(LogisticState::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let count = input.len();
        let labels = input.column(0).to_unified(count);
        let x = Lists::new(input.column(1), count);
        let alpha = self.penalty.then(|| input.column(2).to_unified(count));
        let mut taken = Vec::with_capacity(count);
        for (row, &of) in rows.iter().enumerate().take(count) {
            let Some(values) = x.range(row).filter(|_| labels.is_valid(row)) else {
                continue;
            };
            // (another number most often stands for one of several classes, which would all be TRUE)
            if self.numbers
                && let Some(label) = double(&labels, row).filter(|label| *label != 0.0 && *label != 1.0)
            {
                return Err(invalid(format!(
                    "{FIT}: a label that is a number must be 0 or 1, got {label}; to learn how likely one of several values is, \
                     compare the label with it"
                )));
            }
            if let Some(alpha) = &alpha {
                let Some(alpha) = double(alpha, row) else {
                    continue;
                };
                state_mut::<LogisticState>(states[of])?.set_alpha(alpha)?;
            }
            taken.push(Taken { of, row, values });
        }
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns(FIT, group, &mut values)?;
            values.extend(group.iter().map(|taken| {
                let at = labels.sel.get(taken.row);
                let label = match self.numbers {
                    true => labels.data::<f64>()[at] != 0.0,
                    false => labels.data::<bool>()[at],
                };
                f64::from(u8::from(label))
            }));
            let state = state_mut::<LogisticState>(states[group[0].of])?;
            state.check(inputs)?;
            state.rows.add(inputs + 1, &values)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state_mut::<LogisticState>(source)?, state_mut::<LogisticState>(target)?);
            if source.rows.columns() == 0 {
                continue;
            }
            target.check(source.rows.columns() - 1)?;
            if let Some(alpha) = source.alpha {
                target.set_alpha(alpha)?;
            }
            target.rows.append(&mut source.rows)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<LogisticState>(state)?;
            let alpha = state.alpha.unwrap_or(ALPHA);
            let model = match take_rows(FIT, &mut state.rows, &mut state.used)? {
                Some(rows) => fit(rows, alpha)?,
                None => None,
            };
            let Some(model) = model else {
                result.set_null(row, true);
                continue;
            };
            let [intercept, weights, n, iterations, converged] = result.struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
            };
            intercept.data_mut::<f64>()[row] = model.intercept;
            set_list(weights, row, &model.weights);
            n.data_mut::<i64>()[row] = model.rows as i64;
            iterations.data_mut::<i32>()[row] = model.steps as i32;
            converged.data_mut::<bool>()[row] = model.converged;
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<LogisticState>();
        of.map_or(0, |of| size_of::<LogisticState>() + of.rows.uncounted_bytes())
    }
}

struct LogisticModel {
    intercept: f64,
    weights: Vec<f64>,
    rows: u64,
    steps: usize,
    converged: bool,
}

/// An input as the fit uses it: with a mean of 0 and a standard deviation of 1, so that inputs of all sizes keep their digits.
struct Input {
    /// which column of the rows
    column: usize,
    mean: f64,
    std: f64,
}

/// The model with the least `sum(log loss) + alpha / 2 * sum(weights^2)`; `None` without rows of both labels.
fn fit(rows: KeptRows, alpha: f64) -> Result<Option<LogisticModel>> {
    let reader = rows.into_reader()?;
    let (count, label) = (reader.rows(), reader.columns() - 1);
    let Some((mut inputs, largest)) = measure(&reader)? else {
        return Ok(None);
    };
    // (an input of numbers so small that its penalty is too large for a DOUBLE gets the weight 0, which its own rounds to)
    inputs.retain(|input| (alpha / input.std / input.std).is_finite());
    // Newton's method: each step goes to where the parabola that touches the sum at the weights is lowest
    let mut weights = vec![0.0; inputs.len() + 1];
    let mut before: Option<(Vec<f64>, Sums, Vec<f64>)> = None;
    let (mut steps, mut converged) = (0, false);
    let mut first_rank = 0;
    while steps < MOST_STEPS && !converged {
        steps += 1;
        let sums = sums_at(&reader, &inputs, &weights, largest, alpha)?;
        if let Some((from, sums_before, step)) = &mut before {
            // The sum is convex, so along a step its slope only grows. Where it is clearly up at the end, the step went
            // past the lowest point: half of it is tried then.
            let slope = |sums: &Sums| -> f64 { sums.slope.iter().zip(&*step).map(|(a, b)| a * b).sum() };
            if slope(&sums) > 0.1 * slope(sums_before).abs() {
                step.iter_mut().for_each(|part| *part *= 0.5);
                for ((weight, from), part) in weights.iter_mut().zip(&*from).zip(&*step) {
                    *weight = from + part;
                }
                continue;
            }
        }
        let (step, rank) = sums.step();
        // (an input that says nothing any more, though it did at first, separates some of the rows)
        if rank < first_rank || (alpha == 0.0 && sums.curvature[0] < SEPARATED) {
            break;
        }
        if first_rank == 0 {
            first_rank = rank;
        }
        let from = weights.clone();
        for (weight, part) in weights.iter_mut().zip(&step) {
            *weight += part;
        }
        let size = |values: &[f64]| values.iter().fold(0.0f64, |size, value| size.max(value.abs()));
        converged = size(&step) <= LAST_STEP * size(&weights).max(1.0);
        before = Some((from, sums, step));
    }

    let mut model = LogisticModel {
        intercept: weights[0],
        weights: vec![0.0; label],
        rows: count,
        steps,
        converged,
    };
    for (input, weight) in inputs.iter().zip(&weights[1..]) {
        let weight = weight / input.std;
        model.weights[input.column] = weight;
        model.intercept -= weight * input.mean;
    }
    if !model.intercept.is_finite() || model.weights.iter().any(|weight| !weight.is_finite()) {
        return Err(Error::new(
            ErrorKind::OutOfRange,
            "The weights of a model are too large for a DOUBLE: scale its values first",
        ));
    }
    Ok(Some(model))
}

/// The inputs that vary, and a bound for the size of their values as [`Input`]s; `None` where all labels are the same.
fn measure(reader: &KeptRowsReader) -> Result<Option<(Vec<Input>, f64)>> {
    let label = reader.columns() - 1;
    struct Measured {
        columns: Vec<Column>,
        ends: Vec<(f64, f64)>,
        labelled: u64,
        buffers: Buffers,
    }
    let start = || Measured {
        columns: vec![Column::default(); label],
        ends: vec![(f64::INFINITY, f64::NEG_INFINITY); label],
        labelled: 0,
        buffers: Buffers::default(),
    };
    let parts = reader.read(start, |own, block| {
        for (at, (column, ends)) in own.columns.iter_mut().zip(&mut own.ends).enumerate() {
            let values = block.column(at);
            column.add(values, &mut own.buffers);
            *ends = values
                .iter()
                .fold(*ends, |(low, high), value| (low.min(*value), high.max(*value)));
        }
        own.labelled += block.column(label).iter().filter(|label| **label != 0.0).count() as u64;
        Ok(())
    })?;
    let mut all = start();
    for part in parts {
        for (column, other) in all.columns.iter_mut().zip(&part.columns) {
            column.combine(other);
        }
        for (ends, other) in all.ends.iter_mut().zip(&part.ends) {
            *ends = (ends.0.min(other.0), ends.1.max(other.1));
        }
        all.labelled += part.labelled;
    }
    if all.labelled == 0 || all.labelled == reader.rows() {
        return Ok(None);
    }
    let mut inputs = Vec::with_capacity(label);
    let mut largest = 1.0f64;
    for (column, (sums, (low, high))) in all.columns.iter().zip(&all.ends).enumerate() {
        let mean = sums.mean(reader.rows());
        let std = sums.variance(reader.rows())?.sqrt();
        // one that is constant adds nothing
        if low == high || std == 0.0 {
            continue;
        }
        largest = largest.max((high - mean).abs().max((low - mean).abs()) / std);
        inputs.push(Input { column, mean, std });
    }
    Ok(Some((inputs, largest)))
}

/// Of the sum that the fit makes small, at some weights: how it changes with each weight, and how that changes.
struct Sums {
    slope: Vec<f64>,
    /// the lower half, by row
    curvature: Vec<f64>,
}

impl Sums {
    /// The step to the lowest point of the parabola with this slope and curvature, and how many weights have a say in it.
    fn step(&self) -> (Vec<f64>, usize) {
        // the diagonal brought to 1
        let row = |j: usize| j * (j + 1) / 2;
        let scales: Vec<f64> = (0..self.slope.len())
            .map(|j| self.curvature[row(j) + j].sqrt())
            .map(|root| if root > 0.0 { 1.0 / root } else { 0.0 })
            .collect();
        let mut matrix = self.curvature.clone();
        for (j, scale) in scales.iter().enumerate() {
            for (value, other) in matrix[row(j)..=row(j) + j].iter_mut().zip(&scales) {
                *value *= scale * other;
            }
        }
        let target: Vec<f64> = self
            .slope
            .iter()
            .zip(&scales)
            .map(|(slope, scale)| -slope * scale)
            .collect();
        let (step, rank) = solve(&matrix, &target, DEPENDENT);
        let step = step.iter().zip(&scales).map(|(step, scale)| step * scale).collect();
        (step, rank)
    }
}

/// The sums at `weights`, the intercept first. `largest` is a bound for the size of the inputs.
fn sums_at(reader: &KeptRowsReader, inputs: &[Input], weights: &[f64], largest: f64, alpha: f64) -> Result<Sums> {
    let size = weights.len();
    let start = || Pass {
        slope: vec![ExactSum::default(); size],
        curvature: vec![ExactSum::default(); size * (size + 1) / 2],
        columns: Vec::new(),
        likely: Vec::new(),
        errors: Vec::new(),
        changes: Vec::new(),
        products: Vec::new(),
    };
    // products are a quarter of this at most
    let grid = Grid::for_values(largest * largest);
    let threads = current().threads();
    let _held = working_memory(threads.saturating_add(1) * (size + size * (size + 1) / 2) * size_of::<ExactSum>())?;
    let label = reader.columns() - 1;
    let parts = reader.read(start, |own, block| {
        own.add(block, inputs, weights, label, &grid);
        Ok(())
    })?;
    let mut all = start();
    for part in &parts {
        for (sum, other) in all.slope.iter_mut().zip(&part.slope) {
            sum.combine(other);
        }
        for (sum, other) in all.curvature.iter_mut().zip(&part.curvature) {
            sum.combine(other);
        }
    }
    let mut slope: Vec<f64> = all.slope.iter().map(ExactSum::value).collect();
    let mut curvature: Vec<f64> = all.curvature.iter().map(ExactSum::value).collect();
    // the penalty is on the weights of the inputs as they came
    for (j, input) in inputs.iter().enumerate().map(|(j, input)| (j + 1, input)) {
        let penalty = alpha / input.std / input.std;
        slope[j] += penalty * weights[j];
        curvature[j * (j + 1) / 2 + j] += penalty;
    }
    Ok(Sums { slope, curvature })
}

/// What a thread adds up, and its buffers.
struct Pass {
    slope: Vec<ExactSum>,
    curvature: Vec<ExactSum>,
    /// the inputs of a block
    columns: Vec<f64>,
    likely: Vec<f64>,
    errors: Vec<f64>,
    changes: Vec<f64>,
    products: Vec<f64>,
}

impl Pass {
    fn add(&mut self, block: RowsBlock<'_>, inputs: &[Input], weights: &[f64], label: usize, grid: &Grid) {
        let rows = block.rows;
        self.columns.clear();
        self.likely.clear();
        self.likely.resize(rows, weights[0]);
        for (input, weight) in inputs.iter().zip(&weights[1..]) {
            let from = self.columns.len();
            let values = block.column(input.column).iter();
            self.columns
                .extend(values.map(|value| (value - input.mean) / input.std));
            for (likely, value) in self.likely.iter_mut().zip(&self.columns[from..]) {
                *likely += weight * value;
            }
        }
        // of each row, by how much the probability is wrong, and how much it changes
        self.errors.clear();
        self.changes.clear();
        for (likely, label) in self.likely.iter().zip(block.column(label)) {
            let odds = exp_of_negative(-likely.abs());
            let (less, more) = (odds / (1.0 + odds), 1.0 / (1.0 + odds));
            let (yes, no) = if *likely < 0.0 { (less, more) } else { (more, less) };
            // (1 - yes has lost digits where yes is close to 1, and no has them)
            self.errors.push(if *label != 0.0 { -no } else { yes });
            self.changes.push(yes * no);
        }
        add_to(&mut self.slope[0], &self.errors);
        self.curvature[0].add(grid.sum(self.changes.iter().copied()));
        let mut at = 1;
        for j in 0..inputs.len() {
            let column = &self.columns[j * rows..][..rows];
            self.products.clear();
            self.products.extend(self.errors.iter().zip(column).map(|(a, b)| a * b));
            add_to(&mut self.slope[j + 1], &self.products);
            self.products.clear();
            self.products
                .extend(self.changes.iter().zip(column).map(|(a, b)| a * b));
            self.curvature[at].add(grid.sum(self.products.iter().copied()));
            at += 1;
            for other in self.columns.chunks_exact(rows).take(j + 1) {
                self.curvature[at].add(grid.sum(self.products.iter().zip(other).map(|(a, b)| a * b)));
                at += 1;
            }
        }
    }
}

/// Sums of a block that are the same however rows are split into blocks: each value is rounded to a multiple of one number,
/// so coarse that no sum of these is rounded. That keeps 41 bits below the largest value, enough for the curvature, which only
/// says how far to go: the slope, which says where the fit ends, is summed exactly.
struct Grid {
    /// so large that adding it to a value rounds that to the multiple
    shift: f64,
}

impl Grid {
    /// For values up to `largest`, 2048 of them at most.
    fn for_values(largest: f64) -> Self {
        // a power of two that is larger
        let bound = f64::from_bits(((largest.to_bits() >> 52) + 1) << 52);
        Self {
            shift: 1.5 * 2048.0 * bound,
        }
    }

    fn sum(&self, values: impl Iterator<Item = f64>) -> f64 {
        values.map(|value| (value + self.shift) - self.shift).sum()
    }
}

/// `exp(x)` for x of 0 or less, right to about the last bit. In plain arithmetic, without a branch: the same on every
/// machine, and compilers make it a vector loop.
#[inline]
pub fn exp_of_negative(x: f64) -> f64 {
    const SHIFT: f64 = 6755399441055744.0; // 1.5 * 2^52
    // ln(2) in two parts, the first with zeros at its end, for its products to be exact
    const LN2_HIGH: f64 = 6.931_471_803_691_238e-1;
    const LN2_LOW: f64 = 1.908_214_929_270_587_7e-10;
    // (below this it is too small to matter)
    let x = x.max(-700.0);
    let shifted = x * std::f64::consts::LOG2_E + SHIFT;
    let whole = shifted - SHIFT;
    let r = (x - whole * LN2_HIGH) - whole * LN2_LOW;
    // the Taylor series, for |r| up to ln(2) / 2
    let mut sum = 1.0 / 6227020800.0;
    for divisor in [
        479001600.0,
        39916800.0,
        3628800.0,
        362880.0,
        40320.0,
        5040.0,
        720.0,
        120.0,
        24.0,
        6.0,
        2.0,
        1.0,
        1.0,
    ] {
        sum = sum * r + 1.0 / divisor;
    }
    sum * f64::from_bits(shifted.to_bits().wrapping_add(1023) << 52)
}

/// `logistic_predict(model, x)`, whether the label is more likely TRUE than FALSE, and with `probability`
/// `logistic_proba(model, x)`, how likely it is TRUE.
struct Predict {
    name: &'static str,
    probability: bool,
}

impl ScalarUdf for Predict {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self { ..*self }))
    }
}

impl ScalarUdfExecutor for Predict {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        result.prepare_flat(arguments.len().max(1));
        each_value(self.name, arguments, true, |row, value| {
            match value {
                None => result.set_null(row, true),
                Some(value) if value.is_nan() => {
                    return Err(invalid(format!(
                        "{}: the inputs are too large for the model",
                        self.name
                    )));
                }
                Some(value) if self.probability => {
                    let odds = exp_of_negative(-value.abs());
                    let likely = if value < 0.0 { odds } else { 1.0 };
                    result.data_mut::<f64>()[row] = likely / (1.0 + odds);
                }
                Some(value) => result.data_mut::<bool>()[row] = value >= 0.0,
            }
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exp_is_right_to_the_last_bits() {
        for i in 0..200_000 {
            let x = -f64::from(i) * 0.0035;
            let (got, expected) = (exp_of_negative(x), x.exp());
            assert!(
                (got - expected).abs() <= 4.0 * f64::EPSILON * expected,
                "exp({x}): {got}, not {expected}"
            );
        }
        assert_eq!(exp_of_negative(0.0), 1.0);
        assert!(exp_of_negative(f64::NEG_INFINITY) < 1e-300);
    }

    #[test]
    fn sums_on_the_grid_do_not_depend_on_the_order() {
        let values: Vec<f64> = (0..2048).map(|i| (f64::from(i) * 0.7).sin() * 90.0).collect();
        let grid = Grid::for_values(90.0);
        let sum = grid.sum(values.iter().copied());
        assert_eq!(sum, grid.sum(values.iter().rev().copied()));
        let parts: f64 = values.chunks(77).map(|part| grid.sum(part.iter().copied())).sum();
        assert_eq!(sum, parts);
        let exact: f64 = values.iter().sum();
        assert!((sum - exact).abs() < 90.0 * 2f64.powi(-30));
    }
}
