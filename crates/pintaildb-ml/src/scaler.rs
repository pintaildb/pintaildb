//! `fit_scaler` and `scale`: inputs brought to a mean of 0 and a standard deviation of 1.

use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::columns::Columns;
use crate::moments::Buffers;
use crate::rows::{Lists, Taken, by_state, inputs_type, invalid, set_list, state_mut};
use crate::wide::Scaled;

/// What `fit_scaler` gives: the mean and the standard deviation (of the rows as they are, not as a sample) of each input.
fn scaler_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("mean".to_string(), inputs_type()),
        ("std".to_string(), inputs_type()),
    ])
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let fit = user_aggregate_function("fit_scaler", vec![inputs_type()], scaler_type(), Arc::new(FitScaler));
    functions.register_aggregate(user_aggregate_set("fit_scaler", vec![fit]))?;
    functions.register_scalar(ScalarUdfSet {
        name: "scale".to_string(),
        functions: vec![ScalarUdfOverload {
            name: "scale".to_string(),
            arguments: vec![scaler_type(), inputs_type()],
            varargs: None,
            return_type: inputs_type(),
            special_handling: false,
            volatile: false,
            function: Arc::new(Scale),
        }],
    })
}

/// `fit_scaler(x)`. As the regressions do, it leaves out rows with a NULL.
struct FitScaler;

impl AggregateUdf for FitScaler {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(Columns::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let count = input.len();
        let x = Lists::new(input.column(0), count);
        let rows = rows.iter().enumerate().take(count);
        let mut taken: Vec<Taken> = rows
            .filter_map(|(row, &of)| x.range(row).map(|values| Taken { of, row, values }))
            .collect();
        let mut buffers = Buffers::default();
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns("fit_scaler", group, &mut values)?;
            state_mut::<Columns>(states[group[0].of])?.add("fit_scaler", inputs, &values, &mut buffers)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            state_mut::<Columns>(target)?.combine("fit_scaler", state_mut(source)?)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        let (mut mean, mut std) = (Vec::new(), Vec::new());
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<Columns>(state)?;
            if state.inputs() == 0 {
                result.set_null(row, true);
                continue;
            }
            mean.clear();
            std.clear();
            let rows = state.rows() as f64;
            for input in 0..state.inputs() {
                mean.push(state.mean(input));
                let centred = state.variance_by_rows(input)?;
                let odd = centred.exponent.rem_euclid(2);
                let root = (centred.mantissa * f64::from(1 + odd)).max(0.0).sqrt();
                std.push(Scaled::new(root / rows, (centred.exponent - odd) / 2).value());
            }
            let [means, stds] = result.struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a scaler has two fields"));
            };
            set_list(means, row, &mean);
            set_list(stds, row, &std);
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<Columns>();
        of.map_or(0, |of| size_of::<Columns>() + of.bytes())
    }
}

/// `scale(scaler, x)`: `(x - mean) / std` of each input, 0 where `std` is 0 and NULL where the input is NULL.
struct Scale;

impl ScalarUdf for Scale {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self))
    }
}

impl ScalarUdfExecutor for Scale {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let count = arguments.len();
        let mut scalers = arguments.column(0).clone();
        scalers.flatten(count);
        let [means, stds] = scalers.struct_children() else {
            return Err(Error::new(ErrorKind::Internal, "a scaler has two fields"));
        };
        let (means, stds) = (Lists::new(means, count), Lists::new(stds, count));
        let inputs = Lists::new(arguments.column(1), count);

        *result = Vector::new(inputs_type(), count.max(1));
        let (mut values, mut nulls) = (Vec::new(), Vec::new());
        for row in 0..count {
            let scaler = scalers.validity().is_valid(row);
            let (true, Some(mean), Some(std), Some(input)) =
                (scaler, means.entry(row), stds.entry(row), inputs.entry(row))
            else {
                result.set_null(row, true);
                continue;
            };
            if mean.len() != input.len() || std.len() != input.len() {
                return Err(invalid(format!(
                    "scale: the scaler has {} inputs, got {}",
                    mean.len(),
                    input.len()
                )));
            }
            let entry = ListEntry::new(values.len() as u64, input.len() as u64);
            result.data_mut::<ListEntry>()[row] = entry;
            for ((mean, std), input) in mean.zip(std).zip(input) {
                let scaled = match (means.double(mean), stds.double(std), inputs.double(input)) {
                    (Some(_), Some(0.0), Some(_)) => 0.0,
                    (Some(mean), Some(std), Some(input)) => (input - mean) / std,
                    _ => {
                        nulls.push(values.len());
                        0.0
                    }
                };
                values.push(scaled);
            }
        }
        result.set_list_size(values.len());
        let child = result.list_child_mut();
        child.data_mut::<f64>()[..values.len()].copy_from_slice(&values);
        nulls.into_iter().for_each(|at| child.set_null(at, true));
        Ok(())
    }
}
