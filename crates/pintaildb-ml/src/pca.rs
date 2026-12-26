//! `pca` and `pca_transform`: principal components, the directions in which rows vary most.

use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::eigen::eigen;
use crate::moments::{Buffers, Moments, too_large};
use crate::rows::{Lists, Taken, add_list, by_state, different_lengths, inputs_type, invalid, set_list, state_mut};
use crate::solve::{check_digits, dot};
use crate::wide::Scaled;

/// What `pca` gives: the mean of each input, and for each component its weights, how much the rows vary along it, and which
/// share of the whole that is.
fn model_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("mean".to_string(), inputs_type()),
        ("components".to_string(), LogicalType::list(inputs_type())),
        ("variance".to_string(), inputs_type()),
        ("ratio".to_string(), inputs_type()),
        ("n".to_string(), LogicalType::BIGINT),
    ])
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let fits = [vec![inputs_type()], vec![inputs_type(), LogicalType::BIGINT]];
    let fits = fits.map(|arguments| user_aggregate_function("pca", arguments, model_type(), Arc::new(Pca)));
    functions.register_aggregate(user_aggregate_set("pca", fits.into()))?;
    functions.register_scalar(ScalarUdfSet {
        name: "pca_transform".to_string(),
        functions: vec![ScalarUdfOverload {
            name: "pca_transform".to_string(),
            arguments: vec![model_type(), inputs_type()],
            varargs: None,
            return_type: inputs_type(),
            special_handling: false,
            volatile: false,
            function: Arc::new(Transform),
        }],
    })
}

/// `pca(x)` and `pca(x, k)`. As the regressions do, it leaves out rows with a NULL.
struct Pca;

#[derive(Default)]
struct PcaState {
    moments: Moments,
    /// how many components it gives, where that was said
    components: Option<i64>,
}

impl PcaState {
    fn set_components(&mut self, components: i64) -> Result<()> {
        if components < 1 {
            return Err(invalid(format!(
                "pca: the number of components must be at least 1, got {components}"
            )));
        }
        match self.components {
            Some(have) if have != components => Err(invalid(format!(
                "pca: the number of components must be the same for all rows of a model, got {have} and {components}"
            ))),
            _ => {
                self.components = Some(components);
                Ok(())
            }
        }
    }

    /// Checks that rows of `inputs` inputs can join those it has.
    fn check(&self, inputs: usize) -> Result<()> {
        match self.moments.columns() {
            have if have != 0 && have != inputs => Err(different_lengths("pca", have, inputs)),
            _ => Ok(()),
        }
    }
}

struct Model {
    mean: Vec<f64>,
    /// one after another
    components: Vec<Vec<f64>>,
    variance: Vec<f64>,
    ratio: Vec<f64>,
}

/// The model of rows, of which there is one at least.
fn fit(moments: &Moments, components: Option<i64>) -> Result<Model> {
    let inputs = moments.columns();
    let count = components.map_or(inputs, |count| usize::try_from(count).unwrap_or(usize::MAX));
    if count > inputs {
        return Err(invalid(format!("pca: {inputs} inputs have no {count} components")));
    }
    let rows = moments.rows();
    let sums = moments.sums()?;
    // the covariances times rows²
    let mut covariances = Vec::with_capacity(inputs * (inputs + 1) / 2);
    for j in 0..inputs {
        for i in 0..=j {
            let (centred, whole) = moments.centred(&sums, i, j)?;
            if i == j {
                check_digits(centred, whole, rows, j)?;
            }
            covariances.push(centred);
        }
    }
    // divided by a power of two that takes the largest to below 1, which rounds nothing
    let largest = (0..inputs).map(|j| covariances[j * (j + 3) / 2]);
    let largest = largest
        .filter(|variance| variance.mantissa > 0.0)
        .map(|variance| variance.exponent);
    let power = largest.max().unwrap_or(0);
    let mut matrix = vec![0.0; inputs * inputs];
    let mut covariances = covariances.into_iter();
    for j in 0..inputs {
        for i in 0..=j {
            let value = covariances.next().unwrap_or(Scaled::ZERO).times_power(-power);
            matrix[i * inputs + j] = value;
            matrix[j * inputs + i] = value;
        }
    }
    let total: f64 = (0..inputs).map(|j| matrix[j * inputs + j]).sum();
    let found = eigen(matrix, inputs)?;
    let mut order: Vec<usize> = (0..inputs).collect();
    order.sort_by(|&a, &b| found.values[b].total_cmp(&found.values[a]));
    order.truncate(count);

    let mut model = Model {
        mean: (0..inputs).map(|input| moments.mean(input)).collect(),
        components: Vec::with_capacity(count),
        variance: Vec::with_capacity(count),
        ratio: Vec::with_capacity(count),
    };
    for at in order {
        let vector = found.vector(at);
        // of a direction and its opposite, that with the largest weight positive; of equal ones, up to rounding, the first
        let largest = vector.iter().fold(0.0f64, |largest, weight| largest.max(weight.abs()));
        let first = vector.iter().find(|weight| weight.abs() >= largest * (1.0 - 1e-9));
        let sign = if first.is_some_and(|weight| *weight < 0.0) {
            -1.0
        } else {
            1.0
        };
        // (+ 0.0 makes -0.0 a plain 0)
        model
            .components
            .push(vector.iter().map(|weight| sign * weight + 0.0).collect());
        // what is below 0 is so by rounding
        let value = found.values[at].max(0.0);
        let pairs = rows as f64 * rows.saturating_sub(1).max(1) as f64;
        let variance = Scaled::new(value, power);
        let variance = Scaled::new(variance.mantissa / pairs, variance.exponent).value();
        // (the squares of the inputs may fit where the variance, that of a sample and of several inputs, does not)
        if !variance.is_finite() {
            return Err(too_large());
        }
        model.variance.push(variance);
        model
            .ratio
            .push(if total > 0.0 { (value / total).min(1.0) } else { 0.0 });
    }
    Ok(model)
}

impl AggregateUdf for Pca {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(PcaState::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let count = input.len();
        let x = Lists::new(input.column(0), count);
        let components = (input.column_count() > 1).then(|| input.column(1).to_unified(count));
        let mut taken = Vec::with_capacity(count);
        for (row, &of) in rows.iter().enumerate().take(count) {
            let Some(values) = x.range(row) else {
                continue;
            };
            if let Some(components) = &components {
                if !components.is_valid(row) {
                    continue;
                }
                let components = components.data::<i64>()[components.sel.get(row)];
                state_mut::<PcaState>(states[of])?.set_components(components)?;
            }
            taken.push(Taken { of, row, values });
        }
        let mut buffers = Buffers::default();
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns("pca", group, &mut values)?;
            let state = state_mut::<PcaState>(states[group[0].of])?;
            state.check(inputs)?;
            state.moments.add(inputs, &values, &mut buffers)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state_mut::<PcaState>(source)?, state_mut::<PcaState>(target)?);
            if source.moments.columns() == 0 {
                continue;
            }
            target.check(source.moments.columns())?;
            if let Some(components) = source.components {
                target.set_components(components)?;
            }
            target.moments.combine(&source.moments)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<PcaState>(state)?;
            if state.moments.rows() == 0 {
                result.set_null(row, true);
                continue;
            }
            let model = fit(&state.moments, state.components)?;
            let [mean, components, variance, ratio, n] = result.struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
            };
            set_list(mean, row, &model.mean);
            let from = add_list(components, row, model.components.len());
            for (at, weights) in model.components.iter().enumerate() {
                set_list(components.list_child_mut(), from + at, weights);
            }
            set_list(variance, row, &model.variance);
            set_list(ratio, row, &model.ratio);
            n.data_mut::<i64>()[row] = state.moments.rows() as i64;
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<PcaState>();
        of.map_or(0, |of| size_of::<PcaState>() + of.moments.bytes())
    }
}

/// `pca_transform(model, x)`: `(x - mean) · component` for each component, NULL where any of these is NULL.
struct Transform;

impl ScalarUdf for Transform {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self))
    }
}

impl ScalarUdfExecutor for Transform {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let count = arguments.len();
        let mut models = arguments.column(0).clone();
        models.flatten(count);
        let [means, components, ..] = models.struct_children() else {
            return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
        };
        let means = Lists::new(means, count);
        let mut components = components.clone();
        components.flatten(count);
        let weights = Lists::new(components.list_child(), components.list_size());
        let components = components.to_unified(count);
        let x = Lists::new(arguments.column(1), count);

        *result = Vector::new(inputs_type(), count.max(1));
        let (mut values, mut centred, mut component) = (Vec::new(), Vec::new(), Vec::new());
        for row in 0..count {
            let valid = models.validity().is_valid(row) && components.is_valid(row);
            let (true, Some(mean), Some(inputs)) = (valid, means.range(row), x.range(row)) else {
                result.set_null(row, true);
                continue;
            };
            if mean.len() != inputs.len() {
                return Err(invalid(format!(
                    "pca_transform: the model has {} inputs, got {}",
                    mean.len(),
                    inputs.len()
                )));
            }
            centred.clear();
            centred.extend(mean.zip(inputs).map(|(mean, input)| x.value(input) - means.value(mean)));
            let entry = components.data::<ListEntry>()[components.sel.get(row)];
            result.data_mut::<ListEntry>()[row] = ListEntry::new(values.len() as u64, entry.length);
            for at in entry.offset..entry.offset + entry.length {
                let range = weights.range(at as usize).filter(|range| range.len() == centred.len());
                let range = range.ok_or_else(|| invalid("pca_transform: this is not a model of pca".to_string()))?;
                component.clear();
                component.extend(range.map(|at| weights.value(at)));
                values.push(dot(&centred, &component));
            }
        }
        result.set_list_size(values.len());
        result.list_child_mut().data_mut::<f64>()[..values.len()].copy_from_slice(&values);
        Ok(())
    }
}
