//! `logistic_regression`, `logistic_predict` and `logistic_proba`: how likely a label is TRUE, or each of several classes, by
//! the inputs.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::kept_rows::{KeptRows, KeptRowsReader, RowsBlock};
use pintaildb_core::execution::temporary::current;
use pintaildb_core::function::ExactSum;
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::label::{Classes, Label, write_maps};
use crate::linear::each_value;
use crate::moments::{Buffers, Column, add_to};
use crate::rows::{
    Lists, Taken, add_list, by_state, different_lengths, double, inputs_type, invalid, set_list, state_mut, take_rows,
    working_memory,
};
use crate::solve::solve;

const FIT: &str = "logistic_regression";
const PREDICT: &str = "logistic_predict";
const PROBA: &str = "logistic_proba";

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
/// The most weights that a step can solve for, with the intercepts and without those of one class: a pass over the rows takes
/// time by the square of this, and the step by its cube.
const MOST_WEIGHTS: usize = 2000;

fn model_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("intercept".to_string(), LogicalType::DOUBLE),
        ("weights".to_string(), inputs_type()),
        ("n".to_string(), LogicalType::BIGINT),
        ("iterations".to_string(), LogicalType::INTEGER),
        ("converged".to_string(), LogicalType::BOOLEAN),
    ])
}

/// The model of labels that are texts: `intercept` and `weights` have a place for each class.
fn classes_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("classes".to_string(), LogicalType::list(LogicalType::VARCHAR)),
        ("intercept".to_string(), inputs_type()),
        ("weights".to_string(), LogicalType::list(inputs_type())),
        ("n".to_string(), LogicalType::BIGINT),
        ("iterations".to_string(), LogicalType::INTEGER),
        ("converged".to_string(), LogicalType::BOOLEAN),
    ])
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let mut fits = Vec::new();
    // (numbers of all types become DOUBLEs without a cast in the query)
    for (label, labels, model) in [
        (LogicalType::BOOLEAN, Labels::Booleans, model_type()),
        (LogicalType::DOUBLE, Labels::Numbers, model_type()),
        (LogicalType::VARCHAR, Labels::Texts, classes_type()),
    ] {
        for penalty in [false, true] {
            let mut arguments = vec![label.clone(), inputs_type()];
            arguments.extend(penalty.then_some(LogicalType::DOUBLE));
            let fit = Arc::new(LogisticRegression { labels, penalty });
            fits.push(user_aggregate_function(FIT, arguments, model.clone(), fit));
        }
    }
    functions.register_aggregate(user_aggregate_set(FIT, fits))?;
    for (name, probability) in [(PREDICT, false), (PROBA, true)] {
        let overload = |model, return_type, function| ScalarUdfOverload {
            name: name.to_string(),
            arguments: vec![model, inputs_type()],
            varargs: None,
            return_type,
            special_handling: false,
            volatile: false,
            function,
        };
        let (yes, class) = match probability {
            true => (
                LogicalType::DOUBLE,
                LogicalType::map(LogicalType::VARCHAR, LogicalType::DOUBLE),
            ),
            false => (LogicalType::BOOLEAN, LogicalType::VARCHAR),
        };
        functions.register_scalar(ScalarUdfSet {
            name: name.to_string(),
            functions: vec![
                overload(model_type(), yes, Arc::new(Predict { name, probability })),
                overload(classes_type(), class, Arc::new(Classify { name, probability })),
            ],
        })?;
    }
    Ok(())
}

/// What the labels of a fit are.
#[derive(Clone, Copy, PartialEq)]
enum Labels {
    Booleans,
    /// 0 for FALSE and 1 for TRUE
    Numbers,
    /// classes, of which there can be more than two
    Texts,
}

/// `logistic_regression(label, x)`, and with `penalty` `logistic_regression(label, x, alpha)`.
struct LogisticRegression {
    labels: Labels,
    penalty: bool,
}

#[derive(Default)]
struct LogisticState {
    /// the inputs, and the label as 0 or 1, or the number that stands for it in `classes`
    rows: KeptRows,
    /// of labels that are texts
    classes: Classes,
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
        let (labels, ty) = (input.column(0).to_unified(count), input.column(0).logical_type());
        let x = Lists::new(input.column(1), count);
        let alpha = self.penalty.then(|| input.column(2).to_unified(count));
        let mut taken = Vec::with_capacity(count);
        let mut numbers = vec![0.0; count];
        for (row, &of) in rows.iter().enumerate().take(count) {
            let Some(values) = x.range(row).filter(|_| labels.is_valid(row)) else {
                continue;
            };
            let state = state_mut::<LogisticState>(states[of])?;
            if let Some(alpha) = &alpha {
                let Some(alpha) = double(alpha, row) else {
                    continue;
                };
                state.set_alpha(alpha)?;
            }
            numbers[row] = match self.labels {
                Labels::Booleans => f64::from(u8::from(labels.data::<bool>()[labels.sel.get(row)])),
                // (others would be taken for a class each, and most often are)
                Labels::Numbers => match labels.data::<f64>()[labels.sel.get(row)] {
                    0.0 => 0.0,
                    1.0 => 1.0,
                    label => {
                        return Err(invalid(format!(
                            "{FIT}: a label that is a number must be 0 or 1, got {label}; for other classes, cast the label to \
                             VARCHAR"
                        )));
                    }
                },
                Labels::Texts => state.classes.add(FIT, Label::read(&labels, ty, row))?,
            };
            taken.push(Taken { of, row, values });
        }
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns(FIT, group, &mut values)?;
            values.extend(group.iter().map(|taken| numbers[taken.row]));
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
            target.classes.combine(FIT, &source.classes)?;
            target.rows.append(&mut source.rows)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<LogisticState>(state)?;
            let alpha = state.alpha.unwrap_or(ALPHA);
            let texts = self.labels == Labels::Texts;
            let classes = state.classes.sorted();
            let codes: Vec<f64> = match texts {
                true => classes.iter().map(|(_, code)| *code).collect(),
                false => vec![0.0, 1.0],
            };
            let model = match take_rows(FIT, &mut state.rows, &mut state.used)? {
                Some(rows) if codes.len() > 1 => fit(rows, &codes, alpha)?,
                _ => None,
            };
            let Some(mut model) = model else {
                result.set_null(row, true);
                continue;
            };
            let mut fields = result.struct_children_mut();
            if texts {
                let Some((names, others)) = fields.split_first_mut() else {
                    return Err(Error::new(ErrorKind::Internal, "a model has six fields"));
                };
                state.classes.write(names, row);
                fields = others;
            }
            let [intercept, weights, n, iterations, converged] = fields else {
                return Err(Error::new(ErrorKind::Internal, "a model has five more fields"));
            };
            if texts {
                model.center();
                set_list(intercept, row, &model.intercepts);
                let from = add_list(weights, row, classes.len());
                for (at, of) in model.weights.iter().enumerate() {
                    set_list(weights.list_child_mut(), from + at, of);
                }
            } else {
                intercept.data_mut::<f64>()[row] = model.intercepts[1];
                set_list(weights, row, &model.weights[1]);
            }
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
        of.map_or(0, |of| {
            size_of::<LogisticState>() + of.rows.uncounted_bytes() + of.classes.bytes()
        })
    }
}

struct LogisticModel {
    /// of each class
    intercepts: Vec<f64>,
    weights: Vec<Vec<f64>>,
    rows: u64,
    steps: usize,
    converged: bool,
}

impl LogisticModel {
    /// Adds the same to the numbers of all classes, which changes no probability, so that they add up to 0.
    fn center(&mut self) {
        let classes = self.weights.len() as f64;
        let mean = self.intercepts.iter().sum::<f64>() / classes;
        self.intercepts.iter_mut().for_each(|intercept| *intercept -= mean);
        for input in 0..self.weights[0].len() {
            let mean = self.weights.iter().map(|weights| weights[input]).sum::<f64>() / classes;
            self.weights.iter_mut().for_each(|weights| weights[input] -= mean);
        }
    }
}

/// An input as the fit uses it: with a mean of 0 and a standard deviation of 1, so that inputs of all sizes keep their digits.
struct Input {
    /// which column of the rows
    column: usize,
    mean: f64,
    std: f64,
}

/// The model with the least `sum(log loss) + alpha / 2 * sum(weights^2)`; `None` without rows of two classes. `codes` are the
/// numbers that stand for the classes in the rows.
///
/// Adding the same to the weights of all classes changes no probability. So of two classes, the first has the weights 0. Of
/// more, those of an input add up to 0, where the penalty is least, and in each step those of one class stand still.
fn fit(rows: KeptRows, codes: &[f64], alpha: f64) -> Result<Option<LogisticModel>> {
    let reader = rows.into_reader()?;
    let (count, label) = (reader.rows(), reader.columns() - 1);
    let Some((mut inputs, largest)) = measure(&reader, codes[0])? else {
        return Ok(None);
    };
    // (an input of numbers so small that its penalty is too large for a DOUBLE gets the weight 0, which its own rounds to)
    inputs.retain(|input| (alpha / input.std / input.std).is_finite());
    let (classes, width) = (codes.len(), inputs.len() + 1);
    if classes > 2 && (classes - 1) * width > MOST_WEIGHTS {
        return Err(invalid(format!(
            "{FIT}: {classes} classes with {} inputs are too many for one model: classes - 1 times inputs + 1 can be \
             {MOST_WEIGHTS} at most. Use fewer inputs, for example with pca, or fit a model for each class, with \
             label = 'a class' as its label",
            inputs.len()
        )));
    }
    let mut codes: Vec<(f64, usize)> = codes.iter().copied().zip(0..).collect();
    codes.sort_by(|(a, _), (b, _)| a.total_cmp(b));
    let problem = Problem {
        inputs,
        codes,
        largest,
        alpha,
    };
    // Newton's method: each step goes to where the parabola that touches the sum at the weights is lowest
    let mut weights = vec![0.0; classes * width];
    let mut before: Option<(Vec<f64>, Sums, Vec<f64>)> = None;
    let (mut steps, mut converged) = (0, false);
    let (mut first_rank, mut still) = (0, 0);
    while steps < MOST_STEPS && !converged {
        steps += 1;
        let sums = problem.sums_at(&reader, &weights, still)?;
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
        let (step, rank) = sums.step(classes, still);
        // (an input that says nothing any more, though it did at first, separates some of the rows)
        let least = sums.changes.iter().copied().fold(f64::INFINITY, f64::min);
        if rank < first_rank || (alpha == 0.0 && least < SEPARATED) {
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
        if classes > 2 {
            // Beside a class that is told apart almost without an error, the others look as if they depended on each other:
            // it must not be the one that stands still
            still = (0..classes).fold(0, |best, class| {
                if sums.changes[class] > sums.changes[best] {
                    class
                } else {
                    best
                }
            });
        }
        before = Some((from, sums, step));
    }

    let mut model = LogisticModel {
        intercepts: Vec::with_capacity(classes),
        weights: vec![vec![0.0; label]; classes],
        rows: count,
        steps,
        converged,
    };
    for (of, weights) in model.weights.iter_mut().zip(weights.chunks_exact(width)) {
        let mut intercept = weights[0];
        for (input, weight) in problem.inputs.iter().zip(&weights[1..]) {
            let weight = weight / input.std;
            of[input.column] = weight;
            intercept -= weight * input.mean;
        }
        model.intercepts.push(intercept);
    }
    if !model
        .intercepts
        .iter()
        .chain(model.weights.iter().flatten())
        .all(|weight| weight.is_finite())
    {
        return Err(Error::new(
            ErrorKind::OutOfRange,
            "The weights of a model are too large for a DOUBLE: scale its values first",
        ));
    }
    Ok(Some(model))
}

/// The inputs that vary, and a bound for the size of their values as [`Input`]s; `None` where all labels are the
/// same. `first` stands for one of the classes.
fn measure(reader: &KeptRowsReader, first: f64) -> Result<Option<(Vec<Input>, f64)>> {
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
        own.labelled += block.column(label).iter().filter(|label| **label != first).count() as u64;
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
    /// class by class, the intercept first
    slope: Vec<f64>,
    /// of the weights of the classes that move: the lower half, by row
    curvature: Vec<f64>,
    /// how much the probabilities of each class can change, in all rows together; one number for two classes, as both change
    /// by the same
    changes: Vec<f64>,
}

/// Where a row begins in the lower half of a matrix.
fn row_at(row: usize) -> usize {
    row * (row + 1) / 2
}

/// The classes but the one that stands still.
fn moving(classes: usize, still: usize) -> impl Iterator<Item = usize> + Clone {
    (0..classes).filter(move |class| *class != still)
}

impl Sums {
    /// The step to the lowest point of the parabola with this slope and curvature, and how many weights have a say in it.
    fn step(&self, classes: usize, still: usize) -> (Vec<f64>, usize) {
        let width = self.slope.len() / classes;
        let slope = moving(classes, still).flat_map(|class| &self.slope[class * width..][..width]);
        // the diagonal brought to 1
        let scales: Vec<f64> = (0..(classes - 1) * width)
            .map(|j| self.curvature[row_at(j) + j].sqrt())
            .map(|root| if root > 0.0 { 1.0 / root } else { 0.0 })
            .collect();
        let mut matrix = self.curvature.clone();
        for (j, scale) in scales.iter().enumerate() {
            for (value, other) in matrix[row_at(j)..=row_at(j) + j].iter_mut().zip(&scales) {
                *value *= scale * other;
            }
        }
        let target: Vec<f64> = slope.zip(&scales).map(|(slope, scale)| -slope * scale).collect();
        let (solved, rank) = solve(&matrix, &target, DEPENDENT);
        let mut step = vec![0.0; classes * width];
        let places = moving(classes, still).flat_map(|class| class * width..(class + 1) * width);
        for (at, (part, scale)) in places.zip(solved.iter().zip(&scales)) {
            step[at] = part * scale;
        }
        if classes > 2 {
            for j in 0..width {
                let mean = (0..classes).map(|class| step[class * width + j]).sum::<f64>() / classes as f64;
                (0..classes).for_each(|class| step[class * width + j] -= mean);
            }
        }
        (step, rank)
    }
}

/// What a fit makes small.
struct Problem {
    inputs: Vec<Input>,
    /// the numbers that stand for the classes in the rows, in order, each with its class
    codes: Vec<(f64, usize)>,
    /// a bound for the size of the inputs
    largest: f64,
    alpha: f64,
}

impl Problem {
    /// The sums at `weights`, class by class, the intercept first. The curvature is without that of the class `still`.
    fn sums_at(&self, reader: &KeptRowsReader, weights: &[f64], still: usize) -> Result<Sums> {
        let (classes, width) = (self.codes.len(), self.inputs.len() + 1);
        let (moves, pairs) = ((classes - 1) * width, row_at(classes - 1));
        // (of two classes, the first has the weights 0, and what its probabilities change by is in the curvature)
        let (first, changing) = if classes == 2 { (1, 0) } else { (0, classes) };
        let start = || Pass {
            slope: vec![ExactSum::default(); (classes - first) * width],
            curvature: vec![ExactSum::default(); pairs * row_at(width)],
            changed: vec![ExactSum::default(); changing],
            ..Pass::default()
        };
        // products are a quarter of this at most
        let grid = Grid::for_values(self.largest * self.largest);
        let threads = current().threads();
        let sums = classes * (width + 1) + pairs * row_at(width);
        // (the curvature is there three times while a step is solved, and once more from the step before)
        let matrices = if classes > 2 {
            4 * row_at(moves) * size_of::<f64>()
        } else {
            0
        };
        let _held = working_memory(threads.saturating_add(1) * sums * size_of::<ExactSum>() + matrices)?;
        let parts = reader.read(start, |own, block| {
            own.add(block, self, weights, still, &grid);
            Ok(())
        })?;
        let mut all = start();
        for part in &parts {
            for (sums, others) in [
                (&mut all.slope, &part.slope),
                (&mut all.curvature, &part.curvature),
                (&mut all.changed, &part.changed),
            ] {
                sums.iter_mut().zip(others).for_each(|(sum, other)| sum.combine(other));
            }
        }
        let mut slope = vec![0.0; first * width];
        slope.extend(all.slope.iter().map(ExactSum::value));
        let mut changes: Vec<f64> = all.changed.iter().map(ExactSum::value).collect();
        if classes == 2 {
            changes.push(all.curvature[0].value());
        }
        // from the lower half for each pair of classes to that of the whole
        let mut curvature = vec![0.0; row_at(moves)];
        for class in 0..classes - 1 {
            for other in 0..=class {
                let from = &all.curvature[(row_at(class) + other) * row_at(width)..][..row_at(width)];
                for j in 0..width {
                    let to = &mut curvature[row_at(class * width + j) + other * width..];
                    let columns = if class == other { j + 1 } else { width };
                    for (i, to) in to[..columns].iter_mut().enumerate() {
                        *to = from[row_at(i.max(j)) + i.min(j)].value();
                    }
                }
            }
        }
        // The penalty is on the weights of the inputs as they came. Of more than two classes, it is on how far they are from
        // their mean
        let share = if classes > 2 { 1.0 / classes as f64 } else { 0.0 };
        for (j, input) in self.inputs.iter().enumerate().map(|(j, input)| (j + 1, input)) {
            let penalty = self.alpha / input.std / input.std;
            let mean = share * (0..classes).map(|class| weights[class * width + j]).sum::<f64>();
            for class in 0..classes {
                slope[class * width + j] += penalty * (weights[class * width + j] - mean);
            }
            for class in 0..classes - 1 {
                let row = &mut curvature[row_at(class * width + j)..];
                row[class * width + j] += penalty * (1.0 - share);
                (0..class).for_each(|other| row[other * width + j] -= penalty * share);
            }
        }
        Ok(Sums {
            slope,
            curvature,
            changes,
        })
    }
}

/// What a thread adds up, and its buffers.
#[derive(Default)]
struct Pass {
    /// class by class; with two classes, only of the second
    slope: Vec<ExactSum>,
    /// for each pair of the classes that move, a class with itself and those before it, the lower half by row
    curvature: Vec<ExactSum>,
    changed: Vec<ExactSum>,
    /// the inputs of a block
    columns: Vec<f64>,
    /// class by class, as `errors` and `changes`; with two classes, only of the second
    likely: Vec<f64>,
    errors: Vec<f64>,
    changes: Vec<f64>,
    products: Vec<f64>,
    /// of each row, the class, the most likely one, and the sum of the others in parts of it
    labels: Vec<usize>,
    best: Vec<usize>,
    highest: Vec<f64>,
    rest: Vec<f64>,
}

impl Pass {
    fn add(&mut self, block: RowsBlock<'_>, problem: &Problem, weights: &[f64], still: usize, grid: &Grid) {
        let rows = block.rows;
        let inputs = &problem.inputs;
        let (classes, width) = (problem.codes.len(), inputs.len() + 1);
        // (of two classes, the first has the weights 0)
        let first = usize::from(classes == 2);
        self.columns.clear();
        for input in inputs {
            let values = block.column(input.column).iter();
            self.columns
                .extend(values.map(|value| (value - input.mean) / input.std));
        }
        self.likely.clear();
        for weights in weights.chunks_exact(width).skip(first) {
            let from = self.likely.len();
            self.likely.resize(from + rows, weights[0]);
            for (weight, column) in weights[1..].iter().zip(self.columns.chunks_exact(rows)) {
                for (likely, value) in self.likely[from..].iter_mut().zip(column) {
                    *likely += weight * value;
                }
            }
        }
        // of each row and class, by how much the probability is wrong, and how much it changes
        self.errors.clear();
        self.changes.clear();
        let labels = block.column(label_column(&block));
        if classes == 2 {
            let yes = problem
                .codes
                .iter()
                .find(|(_, class)| *class == 1)
                .map_or(1.0, |(code, _)| *code);
            self.two(labels, yes);
        } else {
            self.several(labels, &problem.codes);
        }
        for (slope, errors) in self.slope.chunks_exact_mut(width).zip(self.errors.chunks_exact(rows)) {
            add_to(&mut slope[0], errors);
            for (sum, column) in slope[1..].iter_mut().zip(self.columns.chunks_exact(rows)) {
                self.products.clear();
                self.products.extend(errors.iter().zip(column).map(|(a, b)| a * b));
                add_to(sum, &self.products);
            }
        }
        if classes == 2 {
            curve(
                &mut self.curvature,
                &self.changes,
                &self.columns,
                &mut self.products,
                grid,
            );
            return;
        }
        let of = |class: usize| class * rows..(class + 1) * rows;
        for class in 0..classes {
            self.changed[class].add(grid.sum(self.changes[of(class)].iter().copied()));
        }
        let mut sums = self.curvature.chunks_exact_mut(row_at(width));
        for class in moving(classes, still) {
            for other in moving(classes, still).take_while(|other| *other <= class) {
                let Some(sums) = sums.next() else { return };
                if other == class {
                    curve(sums, &self.changes[of(class)], &self.columns, &mut self.products, grid);
                    continue;
                }
                // (`likely` has the probabilities now)
                self.highest.clear();
                let both = self.likely[of(class)].iter().zip(&self.likely[of(other)]);
                self.highest.extend(both.map(|(a, b)| -(a * b)));
                curve(sums, &self.highest, &self.columns, &mut self.products, grid);
            }
        }
    }

    /// The errors and changes of two classes, for the second, for which `yes` stands.
    fn two(&mut self, labels: &[f64], yes_label: f64) {
        for (likely, label) in self.likely.iter().zip(labels) {
            let odds = exp_of_negative(-likely.abs());
            let (less, more) = (odds / (1.0 + odds), 1.0 / (1.0 + odds));
            let (yes, no) = if *likely < 0.0 { (less, more) } else { (more, less) };
            // (1 - yes has lost digits where yes is close to 1, and no has them)
            self.errors.push(if *label == yes_label { -no } else { yes });
            self.changes.push(yes * no);
        }
    }

    /// The errors and changes of each of several classes, and their probabilities in place of `likely`.
    fn several(&mut self, labels: &[f64], codes: &[(f64, usize)]) {
        let rows = labels.len();
        self.labels.clear();
        self.labels.extend(labels.iter().map(|label| {
            let at = codes.partition_point(|(code, _)| code < label);
            codes.get(at).map_or(0, |(_, class)| *class)
        }));
        self.best.clear();
        self.best.resize(rows, 0);
        self.highest.clear();
        self.highest.extend_from_slice(&self.likely[..rows]);
        for (class, likely) in self.likely.chunks_exact(rows).enumerate().skip(1) {
            for ((highest, best), likely) in self.highest.iter_mut().zip(&mut self.best).zip(likely) {
                if *likely > *highest {
                    (*highest, *best) = (*likely, class);
                }
            }
        }
        self.rest.clear();
        self.rest.resize(rows, 0.0);
        for (class, likely) in self.likely.chunks_exact_mut(rows).enumerate() {
            for (likely, highest) in likely.iter_mut().zip(&self.highest) {
                *likely = exp_of_negative(*likely - highest);
            }
            for ((rest, best), likely) in self.rest.iter_mut().zip(&self.best).zip(&*likely) {
                *rest += if *best == class { 0.0 } else { *likely };
            }
        }
        for (class, likely) in self.likely.chunks_exact_mut(rows).enumerate() {
            let of_rows = self.rest.iter().zip(&self.best).zip(&self.labels);
            for (likely, ((rest, best), label)) in likely.iter_mut().zip(of_rows) {
                let total = 1.0 + rest;
                // (1 - yes has lost digits where yes is close to 1, and this has them)
                let no = if *best == class { *rest } else { 1.0 + (rest - *likely) } / total;
                let yes = *likely / total;
                self.errors.push(if *label == class { -no } else { yes });
                self.changes.push(yes * no);
                *likely = yes;
            }
        }
    }
}

/// Which column of a block has the labels: the last.
fn label_column(block: &RowsBlock<'_>) -> usize {
    block.values.len() / block.rows - 1
}

/// Adds the products of each two inputs, and of each alone, times `by`, to `sums`: the lower half of a matrix, by row, of which
/// the first is the sum of `by`.
fn curve(sums: &mut [ExactSum], by: &[f64], columns: &[f64], products: &mut Vec<f64>, grid: &Grid) {
    let rows = by.len();
    sums[0].add(grid.sum(by.iter().copied()));
    let mut at = 1;
    for (j, column) in columns.chunks_exact(rows).enumerate() {
        products.clear();
        products.extend(by.iter().zip(column).map(|(a, b)| a * b));
        sums[at].add(grid.sum(products.iter().copied()));
        at += 1;
        for other in columns.chunks_exact(rows).take(j + 1) {
            sums[at].add(grid.sum(products.iter().zip(other).map(|(a, b)| a * b)));
            at += 1;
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

/// `logistic_predict` and `logistic_proba` for a model of texts: the most likely class, and with `probability` a map from each
/// class to how likely it is.
struct Classify {
    name: &'static str,
    probability: bool,
}

impl ScalarUdf for Classify {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self { ..*self }))
    }
}

/// A model of texts made ready to be used on many rows.
struct Prepared {
    /// where its labels are
    classes: Range<usize>,
    /// for each class, the intercept and the weights
    weights: Vec<f64>,
    width: usize,
}

/// The models of a chunk.
struct Models {
    labels: UnifiedFormat,
    classes: UnifiedFormat,
    intercepts: Lists,
    /// the lists of a model, each of a list of weights
    weights: UnifiedFormat,
    weight_lists: Lists,
}

/// Where the lists of a model are: rows with the same have the same model.
type Place = [(u64, u64); 3];

impl Models {
    fn new(models: &Vector, count: usize) -> Result<Self> {
        let [classes, intercepts, weights, ..] = models.struct_children() else {
            return Err(Error::new(ErrorKind::Internal, "a model has six fields"));
        };
        let flat = |vector: &Vector| {
            let mut vector = vector.clone();
            vector.flatten(count);
            vector
        };
        let [classes, weights] = [flat(classes), flat(weights)];
        Ok(Self {
            labels: classes.list_child().to_unified(classes.list_size()),
            classes: classes.to_unified(count),
            intercepts: Lists::new(intercepts, count),
            weight_lists: Lists::new(weights.list_child(), weights.list_size()),
            weights: weights.to_unified(count),
        })
    }

    /// `None` where a field of the model is NULL.
    fn place(&self, row: usize) -> Option<Place> {
        let entry = |lists: &UnifiedFormat| {
            let entry = lists
                .is_valid(row)
                .then(|| lists.data::<ListEntry>()[lists.sel.get(row)])?;
            Some((entry.offset, entry.length))
        };
        let intercepts = self.intercepts.entry(row)?;
        let intercepts = (intercepts.start as u64, intercepts.len() as u64);
        Some([entry(&self.classes)?, intercepts, entry(&self.weights)?])
    }

    /// The model at `place`; `None` if it is not one that `logistic_regression` can give.
    fn prepare(&self, place: Place) -> Option<Prepared> {
        let [classes, intercepts, lists] = place.map(|(offset, length)| offset as usize..(offset + length) as usize);
        let all = !classes.is_empty() && classes.clone().all(|at| self.labels.is_valid(at));
        if !all || intercepts.len() != classes.len() || lists.len() != classes.len() {
            return None;
        }
        let width = self.weight_lists.range(lists.start)?.len() + 1;
        let mut weights = Vec::with_capacity(classes.len() * width);
        for (intercept, list) in intercepts.zip(lists) {
            let list = self.weight_lists.range(list).filter(|list| list.len() + 1 == width)?;
            weights.push(self.intercepts.double(intercept)?);
            weights.extend(list.map(|at| self.weight_lists.value(at)));
        }
        Some(Prepared {
            classes,
            weights,
            width,
        })
    }
}

impl ScalarUdfExecutor for Classify {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let count = arguments.len();
        let mut structs = arguments.column(0).clone();
        structs.flatten(count);
        let models = Models::new(&structs, count)?;
        let x = Lists::new(arguments.column(1), count);

        *result = Vector::new(result.logical_type().clone(), count.max(1));
        let mut prepared: Vec<Prepared> = Vec::new();
        let mut places: HashMap<Place, usize> = HashMap::new();
        let mut last: Option<(Place, usize)> = None;
        let mut scores = Vec::new();
        // of the maps: for each value, where its label is, and the probability
        let mut values: Vec<(usize, f64)> = Vec::new();
        for row in 0..count {
            let place = models.place(row).filter(|_| structs.validity().is_valid(row));
            let (Some(place), Some(range)) = (place, x.range(row)) else {
                result.set_null(row, true);
                continue;
            };
            let at = match last {
                Some((have, at)) if have == place => at,
                _ => match places.get(&place) {
                    Some(&at) => at,
                    None => {
                        let model = models.prepare(place);
                        prepared.push(
                            model.ok_or_else(|| invalid(format!("{}: this is not a model of {FIT}", self.name)))?,
                        );
                        places.insert(place, prepared.len() - 1);
                        prepared.len() - 1
                    }
                },
            };
            last = Some((place, at));
            let model = &prepared[at];
            if range.len() + 1 != model.width {
                return Err(invalid(format!(
                    "{}: the model has {} inputs, got {}",
                    self.name,
                    model.width - 1,
                    range.len()
                )));
            }
            scores.clear();
            scores.extend(model.weights.chunks_exact(model.width).map(|weights| {
                let products = weights[1..].iter().zip(range.clone()).map(|(w, at)| w * x.value(at));
                weights[0] + products.sum::<f64>()
            }));
            if scores.iter().any(|score| !score.is_finite()) {
                let mut inputs = range.map(|at| x.value(at)).enumerate();
                return Err(invalid(match inputs.find(|(_, input)| !input.is_finite()) {
                    Some((at, input)) => format!("{}: input {} is {input}", self.name, at + 1),
                    None => format!("{}: the inputs are too large for the model", self.name),
                }));
            }
            let best = scores.iter().enumerate().fold(
                0,
                |best, (class, score)| if *score > scores[best] { class } else { best },
            );
            if !self.probability {
                Label::read(&models.labels, &LogicalType::VARCHAR, model.classes.start + best).write(result, row);
                continue;
            }
            // parts of the most likely one first, which can't be too large
            let highest = scores[best];
            scores
                .iter_mut()
                .for_each(|score| *score = exp_of_negative(*score - highest));
            let total: f64 = scores.iter().sum();
            result.data_mut::<ListEntry>()[row] = ListEntry::new(values.len() as u64, scores.len() as u64);
            let labels = model.classes.clone();
            values.extend(labels.zip(&scores).map(|(label, score)| (label, score / total)));
        }
        if self.probability {
            write_maps(result, &models.labels, &LogicalType::VARCHAR, &values)?;
        }
        Ok(())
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
