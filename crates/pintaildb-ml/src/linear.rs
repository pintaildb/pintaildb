//! `linear_regression`, `ridge_regression` and `linear_predict`.

use std::sync::Arc;

use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::moments::{Buffers, Moments};
use crate::rows::{Lists, Taken, by_state, double, inputs_type, invalid, not_finite, set_list, state_mut};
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

impl Regression {
    fn name(&self) -> &'static str {
        if self.ridge {
            "ridge_regression"
        } else {
            "linear_regression"
        }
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
        let mut taken = Vec::with_capacity(count);
        for (row, &of) in rows.iter().enumerate().take(count) {
            let Some(values) = x.range(row).filter(|_| y.is_valid(row)) else {
                continue;
            };
            if let Some(alpha) = &alpha {
                let Some(alpha) = double(alpha, row) else {
                    continue;
                };
                state_mut::<RegressionState>(states[of])?.set_alpha(alpha)?;
            }
            taken.push(Taken { of, row, values });
        }
        let mut buffers = Buffers::default();
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            // by column, y as the last
            let inputs = x.columns(self.name(), group, &mut values)?;
            for taken in group {
                let value = y.data::<f64>()[y.sel.get(taken.row)];
                if !value.is_finite() {
                    return Err(not_finite(self.name(), None, value));
                }
                values.push(value);
            }
            state_mut::<RegressionState>(states[group[0].of])?
                .moments
                .add(inputs + 1, &values, &mut buffers)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (
                state_mut::<RegressionState>(source)?,
                state_mut::<RegressionState>(target)?,
            );
            if let Some(alpha) = source.alpha {
                target.set_alpha(alpha)?;
            }
            target.moments.combine(&source.moments)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, of) in states.iter_mut().enumerate() {
            let of = state_mut::<RegressionState>(of)?;
            let Some(model) = fit(&of.moments, of.alpha.unwrap_or(0.0))? else {
                result.set_null(row, true);
                continue;
            };
            let [intercept, weights, n, rank, r2] = result.struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
            };
            intercept.data_mut::<f64>()[row] = model.intercept;
            set_list(weights, row, &model.weights);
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
        result.prepare_flat(arguments.len().max(1));
        each_value("linear_predict", arguments, false, |row, value| {
            match value {
                Some(value) => result.data_mut::<f64>()[row] = value,
                None => result.set_null(row, true),
            }
            Ok(())
        })
    }
}

/// `intercept + weights · x` for each row of `(model, x)`, `None` where any of these is NULL. The first two fields of the model
/// are its intercept and weights; `function` is for errors. An input that is NaN or infinite gives a value that is.
pub fn each_value(
    function: &str,
    arguments: &DataChunk,
    inputs_have_to_be_finite: bool,
    mut give: impl FnMut(usize, Option<f64>) -> Result<()>,
) -> Result<()> {
    let count = arguments.len();
    let mut models = arguments.column(0).clone();
    models.flatten(count);
    let [intercepts, weights, ..] = models.struct_children() else {
        return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
    };
    let intercepts = intercepts.to_unified(count);
    let weights = Lists::new(weights, count);
    let inputs = Lists::new(arguments.column(1), count);
    for row in 0..count {
        let model = double(&intercepts, row).filter(|_| models.validity().is_valid(row));
        let (Some(intercept), Some(weights_at), Some(inputs_at)) = (model, weights.range(row), inputs.range(row))
        else {
            give(row, None)?;
            continue;
        };
        if weights_at.len() != inputs_at.len() {
            return Err(invalid(format!(
                "{function}: the model has {} inputs, got {}",
                weights_at.len(),
                inputs_at.len()
            )));
        }
        let products = weights_at
            .zip(inputs_at.clone())
            .map(|(w, x)| weights.value(w) * inputs.value(x));
        let value = intercept + products.sum::<f64>();
        if !value.is_finite() && inputs_have_to_be_finite {
            let mut inputs = inputs_at.map(|at| inputs.value(at)).enumerate();
            if let Some((at, input)) = inputs.find(|(_, input)| !input.is_finite()) {
                return Err(invalid(format!("{function}: input {} is {input}", at + 1)));
            }
        }
        give(row, Some(value))?;
    }
    Ok(())
}
