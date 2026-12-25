//! `linear_regression`, `ridge_regression` and `linear_predict`.

use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::moments::{Buffers, MAX_INPUTS, Moments};
use crate::solve::fit;

/// What the regressions give: the model.
fn model_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("intercept".to_string(), LogicalType::DOUBLE),
        ("weights".to_string(), inputs_type()),
        ("n".to_string(), LogicalType::BIGINT),
        ("rank".to_string(), LogicalType::INTEGER),
        ("r2".to_string(), LogicalType::DOUBLE),
    ])
}

fn inputs_type() -> LogicalType {
    LogicalType::list(LogicalType::DOUBLE)
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let numbers = || vec![LogicalType::DOUBLE, inputs_type()];
    let linear = Arc::new(Regression { ridge: false });
    let linear = user_aggregate_function("linear_regression", numbers(), model_type(), linear);
    functions.register_aggregate(user_aggregate_set("linear_regression", vec![linear]))?;
    let mut arguments = numbers();
    arguments.push(LogicalType::DOUBLE);
    let ridge = Arc::new(Regression { ridge: true });
    let ridge = user_aggregate_function("ridge_regression", arguments, model_type(), ridge);
    functions.register_aggregate(user_aggregate_set("ridge_regression", vec![ridge]))?;
    functions.register_scalar(ScalarUdfSet {
        name: "linear_predict".to_string(),
        functions: vec![ScalarUdfOverload {
            name: "linear_predict".to_string(),
            arguments: vec![model_type(), inputs_type()],
            varargs: None,
            return_type: LogicalType::DOUBLE,
            special_handling: false,
            volatile: false,
            function: Arc::new(Predict),
        }],
    })
}

fn invalid(message: String) -> Error {
    Error::new(ErrorKind::InvalidInput, message)
}

/// The lists of DOUBLEs of a vector, by row.
struct Lists {
    entries: UnifiedFormat,
    values: UnifiedFormat,
    /// whether no value of any list is NULL
    all_valid: bool,
}

impl Lists {
    fn new(vector: &Vector, count: usize) -> Self {
        let mut vector = vector.clone();
        vector.flatten(count);
        let size = vector.list_size();
        let values = vector.list_child().to_unified(size);
        let all_valid = (0..size).all(|at| values.is_valid(at));
        Self {
            entries: vector.to_unified(count),
            values,
            all_valid,
        }
    }

    /// Where the values of the list of `row` are; `None` where it is NULL or has a NULL.
    fn range(&self, row: usize) -> Option<std::ops::Range<usize>> {
        if !self.entries.is_valid(row) {
            return None;
        }
        let entry = self.entries.data::<ListEntry>()[self.entries.sel.get(row)];
        let range = entry.offset as usize..(entry.offset + entry.length) as usize;
        (self.all_valid || range.clone().all(|at| self.values.is_valid(at))).then_some(range)
    }

    fn value(&self, at: usize) -> f64 {
        self.values.data::<f64>()[self.values.sel.get(at)]
    }
}

/// The DOUBLE of `row`, `None` where it is NULL.
fn double(values: &UnifiedFormat, row: usize) -> Option<f64> {
    values.is_valid(row).then(|| values.data::<f64>()[values.sel.get(row)])
}

/// `linear_regression(y, x)`, and with `ridge` `ridge_regression(y, x, alpha)`.
struct Regression {
    ridge: bool,
}

#[derive(Default)]
struct RegressionState {
    moments: Moments,
    alpha: Option<f64>,
}

impl RegressionState {
    fn set_alpha(&mut self, alpha: f64) -> Result<()> {
        if !(alpha >= 0.0 && alpha.is_finite()) {
            return Err(invalid(format!(
                "ridge_regression: alpha must be a number that is not negative, got {alpha}"
            )));
        }
        match self.alpha {
            Some(have) if have != alpha => Err(invalid(format!(
                "ridge_regression: alpha must be the same for all rows of a model, got {have} and {alpha}"
            ))),
            _ => {
                self.alpha = Some(alpha);
                Ok(())
            }
        }
    }
}

fn state(state: &mut UdfState) -> Result<&mut RegressionState> {
    state
        .downcast_mut()
        .ok_or_else(|| Error::new(ErrorKind::Internal, "a state of another aggregate"))
}

impl Regression {
    fn name(&self) -> &'static str {
        if self.ridge {
            "ridge_regression"
        } else {
            "linear_regression"
        }
    }

    /// An error unless a model can have `inputs` inputs.
    fn check_inputs(&self, inputs: usize) -> Result<()> {
        match inputs {
            0 => Err(invalid(format!("{}: the list of inputs is empty", self.name()))),
            1..=MAX_INPUTS => Ok(()),
            _ => Err(invalid(format!(
                "{}: a model can have {MAX_INPUTS} inputs at most, got {inputs}",
                self.name()
            ))),
        }
    }

    fn not_finite(&self, input: Option<usize>, value: f64) -> Error {
        let what = input.map_or("y".to_string(), |input| format!("input {}", input + 1));
        invalid(format!(
            "{}: {what} is {value}; leave such rows out, for example with FILTER (WHERE isfinite(...))",
            self.name()
        ))
    }
}

impl AggregateUdf for Regression {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(RegressionState::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let count = input.len();
        let y = input.column(0).to_unified(count);
        let x = Lists::new(input.column(1), count);
        let alpha = self.ridge.then(|| input.column(2).to_unified(count));
        // the rows that count, of each state together: (state, row, first value)
        let mut taken: Vec<(usize, usize, std::ops::Range<usize>)> = Vec::with_capacity(count);
        for (row, &of) in rows.iter().enumerate().take(count) {
            let Some(values) = x.range(row).filter(|_| y.is_valid(row)) else {
                continue;
            };
            if let Some(alpha) = &alpha {
                let Some(alpha) = double(alpha, row) else {
                    continue;
                };
                state(states[of])?.set_alpha(alpha)?;
            }
            taken.push((of, row, values));
        }
        if !taken.is_sorted_by_key(|&(of, ..)| of) {
            taken.sort_by_key(|&(of, ..)| of);
        }
        let mut buffers = Buffers::default();
        let mut values = Vec::new();
        for group in taken.chunk_by(|a, b| a.0 == b.0) {
            let inputs = group[0].2.len();
            self.check_inputs(inputs)?;
            // by column, y as the last
            values.clear();
            values.resize((inputs + 1) * group.len(), 0.0);
            for (at, (_, row, range)) in group.iter().enumerate() {
                if range.len() != inputs {
                    return Err(invalid(format!(
                        "{}: the lists of inputs of a model must all have the same length, got {inputs} and {}",
                        self.name(),
                        range.len()
                    )));
                }
                for (input, from) in range.clone().enumerate() {
                    let value = x.value(from);
                    if !value.is_finite() {
                        return Err(self.not_finite(Some(input), value));
                    }
                    values[input * group.len() + at] = value;
                }
                let value = y.data::<f64>()[y.sel.get(*row)];
                if !value.is_finite() {
                    return Err(self.not_finite(None, value));
                }
                values[inputs * group.len() + at] = value;
            }
            state(states[group[0].0])?
                .moments
                .add(inputs + 1, &values, &mut buffers)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state(source)?, state(target)?);
            if let Some(alpha) = source.alpha {
                target.set_alpha(alpha)?;
            }
            target.moments.combine(&source.moments)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, of) in states.iter_mut().enumerate() {
            let of = state(of)?;
            let Some(model) = fit(&of.moments, of.alpha.unwrap_or(0.0))? else {
                result.set_null(row, true);
                continue;
            };
            let [intercept, weights, n, rank, r2] = result.struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
            };
            intercept.data_mut::<f64>()[row] = model.intercept;
            let from = weights.list_size();
            weights.set_list_size(from + model.weights.len());
            weights.list_child_mut().data_mut::<f64>()[from..from + model.weights.len()]
                .copy_from_slice(&model.weights);
            weights.data_mut::<ListEntry>()[row] = ListEntry::new(from as u64, model.weights.len() as u64);
            n.data_mut::<i64>()[row] = model.rows as i64;
            rank.data_mut::<i32>()[row] = model.rank as i32;
            r2.data_mut::<f64>()[row] = model.r2.unwrap_or(0.0);
            if model.r2.is_none() {
                r2.set_null(row, true);
            }
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<RegressionState>();
        of.map_or(0, |of| size_of::<RegressionState>() + of.moments.bytes())
    }
}

/// `linear_predict(model, x)`: `intercept + weights · x`, NULL where any of these is NULL.
struct Predict;

impl ScalarUdf for Predict {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self))
    }
}

impl ScalarUdfExecutor for Predict {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let count = arguments.len();
        let mut models = arguments.column(0).clone();
        models.flatten(count);
        let [intercepts, weights, ..] = models.struct_children() else {
            return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
        };
        let intercepts = intercepts.to_unified(count);
        let weights = Lists::new(weights, count);
        let inputs = Lists::new(arguments.column(1), count);
        result.prepare_flat(count.max(1));
        for row in 0..count {
            let model = double(&intercepts, row).filter(|_| models.validity().is_valid(row));
            let (Some(intercept), Some(weights_at), Some(inputs_at)) = (model, weights.range(row), inputs.range(row))
            else {
                result.set_null(row, true);
                continue;
            };
            if weights_at.len() != inputs_at.len() {
                return Err(invalid(format!(
                    "linear_predict: the model has {} inputs, got {}",
                    weights_at.len(),
                    inputs_at.len()
                )));
            }
            let products = weights_at
                .zip(inputs_at)
                .map(|(w, x)| weights.value(w) * inputs.value(x));
            result.data_mut::<f64>()[row] = intercept + products.sum::<f64>();
        }
        Ok(())
    }
}
