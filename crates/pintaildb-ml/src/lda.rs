//! `lda`, `lda_predict`, `lda_proba` and `lda_transform`: linear discriminant analysis, which takes the inputs of each
//! class to follow a normal distribution with a mean of its own and covariances that all classes share.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::eigen::eigen;
use crate::label::{Label, write_maps};
use crate::moments::{Buffers, Moments, too_large};
use crate::rows::{Lists, Taken, add_list, by_state, different_lengths, inputs_type, invalid, set_list, state_mut};
use crate::solve::{check_digits, dot};
use crate::wide::{Parts, Scaled, Wide};

/// The most classes of a model: more is most likely an id given as the label.
const MAX_CLASSES: usize = 1000;
/// A direction along which the rows of a class vary less than this part of what each input does adds nothing, as the other
/// inputs give it (the square of scikit-learn's `tol`).
const LEAST_WITHIN: f64 = 1e-8;
/// A direction along which the classes differ less than this part of the largest is no component.
const LEAST_BETWEEN: f64 = 1e-8;

const FIT: &str = "lda";
const PREDICT: &str = "lda_predict";
const PROBA: &str = "lda_proba";
const TRANSFORM: &str = "lda_transform";

fn lists() -> LogicalType {
    LogicalType::list(inputs_type())
}

/// What `lda` gives: the classes in order, their rows and means, the mean that the classes have by their shares, for each
/// class the weights and the bias of its score (that for inputs at the mean), and the directions that tell the classes apart, with the share of each.
fn model_type(label: &LogicalType) -> LogicalType {
    LogicalType::struct_type(vec![
        ("classes".to_string(), LogicalType::list(label.clone())),
        ("n".to_string(), LogicalType::list(LogicalType::BIGINT)),
        ("mean".to_string(), lists()),
        ("center".to_string(), inputs_type()),
        ("weights".to_string(), lists()),
        ("bias".to_string(), inputs_type()),
        ("components".to_string(), lists()),
        ("ratio".to_string(), inputs_type()),
    ])
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let labels = [LogicalType::VARCHAR, LogicalType::BIGINT, LogicalType::BOOLEAN];
    let fits = labels.iter().map(|label| {
        let arguments = vec![label.clone(), inputs_type()];
        user_aggregate_function(FIT, arguments, model_type(label), Arc::new(Lda))
    });
    functions.register_aggregate(user_aggregate_set(FIT, fits.collect()))?;
    let overload = |name: &str, label: &LogicalType, return_type, function| ScalarUdfOverload {
        name: name.to_string(),
        arguments: vec![model_type(label), inputs_type()],
        varargs: None,
        return_type,
        special_handling: false,
        volatile: false,
        function,
    };
    for name in [PREDICT, PROBA, TRANSFORM] {
        let overloads = labels.iter().map(|label| {
            let (return_type, function): (_, Arc<dyn ScalarUdf>) = match name {
                PREDICT => (label.clone(), Arc::new(Classify { probabilities: false })),
                PROBA => (
                    LogicalType::map(label.clone(), LogicalType::DOUBLE),
                    Arc::new(Classify { probabilities: true }),
                ),
                _ => (inputs_type(), Arc::new(Transform)),
            };
            overload(name, label, return_type, function)
        });
        functions.register_scalar(ScalarUdfSet {
            name: name.to_string(),
            functions: overloads.collect(),
        })?;
    }
    Ok(())
}

/// `lda(label, x)`. As the regressions do, it leaves out rows with a NULL.
struct Lda;

#[derive(Default)]
struct LdaState {
    /// the classes in order, each with its place in `sums`
    classes: Vec<(Label<'static>, usize)>,
    sums: Vec<Moments>,
    /// how many inputs the rows have, 0 before the first
    inputs: usize,
}

impl LdaState {
    /// The place in `sums` of the class `label`.
    fn class(&mut self, label: Label<'_>) -> Result<usize> {
        match self.classes.binary_search_by(|(have, _)| have.cmp(&label)) {
            Ok(at) => Ok(self.classes[at].1),
            Err(_) if self.classes.len() == MAX_CLASSES => Err(invalid(format!(
                "{FIT}: a model can have {MAX_CLASSES} classes at most; is the label an id?"
            ))),
            Err(at) => {
                self.classes.insert(at, (label.into_owned(), self.sums.len()));
                self.sums.push(Moments::default());
                Ok(self.sums.len() - 1)
            }
        }
    }

    /// Checks that rows of `inputs` inputs can join those it has.
    fn check(&mut self, inputs: usize) -> Result<()> {
        if self.inputs != 0 && self.inputs != inputs {
            return Err(different_lengths(FIT, self.inputs, inputs));
        }
        self.inputs = inputs;
        Ok(())
    }

    fn bytes(&self) -> usize {
        self.classes.capacity() * size_of::<(Label<'static>, usize)>()
            + self.classes.iter().map(|(label, _)| label.bytes()).sum::<usize>()
            + self.sums.capacity() * size_of::<Moments>()
            + self.sums.iter().map(Moments::bytes).sum::<usize>()
    }
}

struct Model {
    mean: Vec<Vec<f64>>,
    center: Vec<f64>,
    weights: Vec<Vec<f64>>,
    bias: Vec<f64>,
    components: Vec<Vec<f64>>,
    ratio: Vec<f64>,
}

/// `value / by`, rounded once more.
fn divided(value: Scaled, by: f64) -> f64 {
    Scaled::new(value.mantissa / by, value.exponent).value()
}

/// `a + b`.
fn add(a: Scaled, b: Scaled) -> Scaled {
    if a.mantissa == 0.0 {
        return b;
    }
    if b.mantissa == 0.0 {
        return a;
    }
    let exponent = a.exponent.max(b.exponent);
    Scaled::new(a.times_power(-exponent) + b.times_power(-exponent), exponent)
}

/// The square root of a number above 0 as a number and a power of two.
fn root(value: Scaled) -> (f64, i32) {
    let odd = value.exponent.rem_euclid(2);
    let mantissa = value.mantissa * f64::from(1 << odd);
    (mantissa.sqrt(), (value.exponent - odd) / 2)
}

/// The model of the classes of a state, of which there is one at least.
fn fit(state: &LdaState) -> Result<Model> {
    let inputs = state.inputs;
    let classes: Vec<&Moments> = state.classes.iter().map(|(_, at)| &state.sums[*at]).collect();
    let rows: u64 = classes.iter().map(|sums| sums.rows()).sum();
    let sums = classes
        .iter()
        .map(|class| class.sums())
        .collect::<Result<Vec<Vec<Parts>>>>()?;

    // the sums of the products of what each row differs from the mean of its class, the lower half by row
    let mut within = vec![Scaled::ZERO; inputs * (inputs + 1) / 2];
    for (class, sums) in classes.iter().zip(&sums) {
        let n = class.rows();
        let mut within = within.iter_mut();
        for j in 0..inputs {
            for i in 0..=j {
                let (centred, whole) = class.centred(sums, i, j)?;
                if i == j {
                    check_digits(centred, whole, n, j)?;
                }
                let part = Scaled::new(centred.mantissa / n as f64, centred.exponent);
                if let Some(sum) = within.next() {
                    *sum = add(*sum, part);
                }
            }
        }
    }

    // the spread of each input within its class, and 0 for one that is constant in every class
    let diagonal = |j: usize| within[j * (j + 3) / 2];
    let spread: Vec<Option<(f64, i32)>> = (0..inputs)
        .map(|j| (diagonal(j).mantissa > 0.0).then(|| root(diagonal(j))))
        .collect();
    // the correlations within classes: their size does not depend on the unit of an input
    let mut matrix = vec![0.0; inputs * inputs];
    for j in 0..inputs {
        for i in 0..=j {
            let (Some((a, up)), Some((b, over))) = (spread[i], spread[j]) else {
                continue;
            };
            let value = match i == j {
                true => 1.0,
                false => (within[j * (j + 1) / 2 + i].times_power(-(up + over)) / (a * b)).clamp(-1.0, 1.0),
            };
            matrix[i * inputs + j] = value;
            matrix[j * inputs + i] = value;
        }
    }
    let found = eigen(matrix, inputs)?;
    let kept: Vec<usize> = (0..inputs).filter(|&at| found.values[at] > LEAST_WITHIN).collect();

    // `whiten[a]` turns a difference of inputs into its place along direction `a`, in which the rows of a class vary by 1
    let whiten: Vec<Vec<f64>> = kept
        .iter()
        .map(|&at| {
            let vector = found.vector(at);
            let by = (rows as f64 / found.values[at]).sqrt();
            vector
                .iter()
                .zip(&spread)
                .map(|(&weight, spread)| {
                    spread.map_or(0.0, |(root, power)| Scaled::new(weight * by / root, -power).value())
                })
                .collect()
        })
        .collect();

    // the mean of all rows, and what the mean of each class differs from it: from the exact sums, rounded at the end
    let center: Vec<f64> = (0..inputs)
        .map(|input| {
            let mut wide = Wide::new();
            sums.iter().for_each(|sums| wide.add_sum(&sums[input], 1));
            divided(wide.value(), rows as f64)
        })
        .collect();
    let differences: Vec<Vec<f64>> = classes
        .iter()
        .zip(&sums)
        .map(|(class, own)| {
            let n = class.rows();
            (0..inputs)
                .map(|input| {
                    let mut wide = Wide::new();
                    wide.add_sum(&own[input], rows as i64);
                    sums.iter().for_each(|sums| wide.add_sum(&sums[input], -(n as i64)));
                    divided(wide.value(), n as f64 * rows as f64)
                })
                .collect()
        })
        .collect();

    let shares: Vec<f64> = classes.iter().map(|class| class.rows() as f64 / rows as f64).collect();
    let places: Vec<Vec<f64>> = differences
        .iter()
        .map(|difference| whiten.iter().map(|whiten| dot(whiten, difference)).collect())
        .collect();
    let turned = |place: &[f64]| -> Vec<f64> {
        (0..inputs)
            .map(|input| {
                place
                    .iter()
                    .zip(&whiten)
                    .map(|(at, whiten)| at * whiten[input])
                    .sum::<f64>()
                    + 0.0
            })
            .collect()
    };
    let weights: Vec<Vec<f64>> = places.iter().map(|place| turned(place)).collect();
    let bias: Vec<f64> = places
        .iter()
        .zip(&shares)
        .map(|(place, share)| share.ln() - 0.5 * dot(place, place))
        .collect();
    if bias
        .iter()
        .chain(weights.iter().flatten())
        .any(|value| !value.is_finite())
    {
        return Err(too_large());
    }
    let (components, ratio) = components(&places, &shares, &turned)?;
    Ok(Model {
        mean: classes
            .iter()
            .map(|class| (0..inputs).map(|input| class.mean(input)).collect())
            .collect(),
        center,
        weights,
        bias,
        components,
        ratio,
    })
}

/// The directions along which the classes differ most, from the place of the mean of each, and the share of each
/// direction. There is one less than classes at most.
fn components(
    places: &[Vec<f64>],
    shares: &[f64],
    turned: &dyn Fn(&[f64]) -> Vec<f64>,
) -> Result<(Vec<Vec<f64>>, Vec<f64>)> {
    let size = places.first().map_or(0, Vec::len);
    let mut matrix = vec![0.0; size * size];
    for (place, share) in places.iter().zip(shares) {
        for i in 0..size {
            for j in 0..size {
                matrix[i * size + j] += share * (place[i] * place[j]);
            }
        }
    }
    let largest = (0..size).map(|i| matrix[i * size + i]).fold(0.0, f64::max);
    if !largest.is_finite() {
        return Err(too_large());
    }
    if largest == 0.0 {
        return Ok((Vec::new(), Vec::new()));
    }
    matrix.iter_mut().for_each(|value| *value /= largest);
    let found = eigen(matrix, size)?;
    let mut order: Vec<usize> = (0..size).collect();
    order.sort_by(|&a, &b| found.values[b].total_cmp(&found.values[a]));
    let first = order.first().map_or(0.0, |&at| found.values[at]);
    order.truncate(places.len().saturating_sub(1));
    order.retain(|&at| found.values[at] > LEAST_BETWEEN * first);
    let total: f64 = order.iter().map(|&at| found.values[at]).sum();
    let mut components = Vec::with_capacity(order.len());
    let mut ratio = Vec::with_capacity(order.len());
    for at in order {
        let mut component = turned(found.vector(at));
        // of a direction and its opposite, that with the largest weight positive; of equal ones, up to rounding, the first
        let most = component.iter().fold(0.0f64, |most, weight| most.max(weight.abs()));
        let first = component.iter().find(|weight| weight.abs() >= most * (1.0 - 1e-9));
        if first.is_some_and(|weight| *weight < 0.0) {
            component.iter_mut().for_each(|weight| *weight = -*weight + 0.0);
        }
        components.push(component);
        ratio.push(found.values[at] / total);
    }
    Ok((components, ratio))
}

impl AggregateUdf for Lda {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(LdaState::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let count = input.len();
        let (labels, ty) = (input.column(0).to_unified(count), input.column(0).logical_type());
        let x = Lists::new(input.column(1), count);
        let mut taken = Vec::with_capacity(count);
        for (row, &of) in rows.iter().enumerate().take(count) {
            let Some(values) = x.range(row).filter(|_| labels.is_valid(row)) else {
                continue;
            };
            let class = state_mut::<LdaState>(states[of])?.class(Label::read(&labels, ty, row))?;
            // the state and the class in one number, for the rows of a class to come together
            let of = of * MAX_CLASSES + class;
            taken.push(Taken { of, row, values });
        }
        let mut buffers = Buffers::default();
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns(FIT, group, &mut values)?;
            let state = state_mut::<LdaState>(states[group[0].of / MAX_CLASSES])?;
            state.check(inputs)?;
            state.sums[group[0].of % MAX_CLASSES].add(inputs, &values, &mut buffers)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state_mut::<LdaState>(source)?, state_mut::<LdaState>(target)?);
            if source.inputs == 0 {
                continue;
            }
            target.check(source.inputs)?;
            for (label, at) in &source.classes {
                let class = target.class(label.clone())?;
                target.sums[class].combine(&source.sums[*at])?;
            }
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<LdaState>(state)?;
            if state.inputs == 0 {
                result.set_null(row, true);
                continue;
            }
            let model = fit(state)?;
            let [classes, n, mean, center, weights, bias, components, ratio] = result.struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a model has eight fields"));
            };
            let count = state.classes.len();
            let from = add_list(classes, row, count);
            let rows = add_list(n, row, count);
            for (place, (label, at)) in state.classes.iter().enumerate() {
                label.write(classes.list_child_mut(), from + place);
                n.list_child_mut().data_mut::<i64>()[rows + place] = state.sums[*at].rows() as i64;
            }
            for (field, lists) in [
                (mean, &model.mean),
                (weights, &model.weights),
                (components, &model.components),
            ] {
                let from = add_list(field, row, lists.len());
                for (place, values) in lists.iter().enumerate() {
                    set_list(field.list_child_mut(), from + place, values);
                }
            }
            set_list(center, row, &model.center);
            set_list(bias, row, &model.bias);
            set_list(ratio, row, &model.ratio);
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<LdaState>();
        of.map_or(0, |of| size_of::<LdaState>() + of.bytes())
    }
}

/// The models of a chunk.
struct Models {
    /// whether the model itself is not NULL
    valid: Vector,
    /// of the labels in the lists of classes
    ty: LogicalType,
    labels: UnifiedFormat,
    classes: UnifiedFormat,
    center: Lists,
    /// the lists of a model, each of a list of inputs
    weights: UnifiedFormat,
    weight_lists: Lists,
    bias: Lists,
    components: UnifiedFormat,
    component_lists: Lists,
}

/// Where the values of a model are: rows with the same have the same model.
type Place = [(u64, u64); 5];

impl Models {
    fn new(models: &Vector, count: usize) -> Result<Self> {
        let mut valid = models.clone();
        valid.flatten(count);
        let [classes, _, _, center, weights, bias, components, _] = valid.struct_children() else {
            return Err(Error::new(ErrorKind::Internal, "a model has eight fields"));
        };
        let flat = |vector: &Vector| {
            let mut vector = vector.clone();
            vector.flatten(count);
            vector
        };
        let [classes, weights, components] = [flat(classes), flat(weights), flat(components)];
        let [center, bias] = [Lists::new(center, count), Lists::new(bias, count)];
        Ok(Self {
            ty: classes.list_child().logical_type().clone(),
            labels: classes.list_child().to_unified(classes.list_size()),
            classes: classes.to_unified(count),
            center,
            weight_lists: Lists::new(weights.list_child(), weights.list_size()),
            weights: weights.to_unified(count),
            bias,
            component_lists: Lists::new(components.list_child(), components.list_size()),
            components: components.to_unified(count),
            valid,
        })
    }

    /// `None` where the model or a field of it that is used is NULL.
    fn place(&self, row: usize) -> Option<Place> {
        if !self.valid.validity().is_valid(row) {
            return None;
        }
        let entry = |lists: &UnifiedFormat| {
            let entry = lists
                .is_valid(row)
                .then(|| lists.data::<ListEntry>()[lists.sel.get(row)])?;
            Some((entry.offset, entry.length))
        };
        let plain = |lists: &Lists| {
            let range = lists.entry(row)?;
            Some((range.start as u64, range.len() as u64))
        };
        Some([
            entry(&self.classes)?,
            plain(&self.center)?,
            entry(&self.weights)?,
            plain(&self.bias)?,
            entry(&self.components)?,
        ])
    }
}

fn range((offset, length): (u64, u64)) -> Range<usize> {
    offset as usize..(offset + length) as usize
}

/// The values at `range`; `None` if one of them is NULL or not finite.
fn finite(lists: &Lists, range: Range<usize>) -> Option<Vec<f64>> {
    range
        .map(|at| lists.double(at).filter(|value| value.is_finite()))
        .collect()
}

/// The lists of `lists` at `range`, each of `inputs` numbers, one after another.
fn rows_of(lists: &Lists, range: Range<usize>, inputs: usize) -> Option<Vec<f64>> {
    let mut values = Vec::with_capacity(range.len() * inputs);
    for at in range {
        let list = lists.range(at).filter(|list| list.len() == inputs)?;
        values.extend(finite(lists, list)?);
    }
    Some(values)
}

/// The inputs of `row` less the center of a model, into `centred`.
fn centred(name: &str, x: &Lists, inputs: Range<usize>, center: &[f64], centred: &mut Vec<f64>) -> Result<()> {
    if inputs.len() != center.len() {
        return Err(invalid(format!(
            "{name}: the model has {} inputs, got {}",
            center.len(),
            inputs.len()
        )));
    }
    centred.clear();
    for (place, (at, center)) in inputs.zip(center).enumerate() {
        let value = x.value(at);
        if !value.is_finite() {
            return Err(invalid(format!("{name}: input {} is {value}", place + 1)));
        }
        centred.push(value - center);
    }
    Ok(())
}

/// An error where the inputs, finite as they are, make sums with the weights of a model that are not: of those no class
/// could be told, nor a place.
fn check_size(name: &str, sums: &[f64]) -> Result<()> {
    match sums.iter().all(|sum| sum.is_finite()) {
        true => Ok(()),
        false => Err(invalid(format!("{name}: the inputs are too large for the model"))),
    }
}

/// A model made ready to be used on many rows.
struct Prepared {
    /// where its labels are
    classes: Range<usize>,
    center: Vec<f64>,
    /// of each class, or of each component, one after another
    weights: Vec<f64>,
    /// of each class
    bias: Vec<f64>,
}

/// The models of a chunk as they are first used.
#[derive(Default)]
struct Seen {
    prepared: Vec<Prepared>,
    places: HashMap<Place, usize>,
}

impl Seen {
    /// The model at `place`, for scores or with `transform` for the components.
    fn get(&mut self, name: &str, models: &Models, place: Place, transform: bool) -> Result<&Prepared> {
        let at = match self.places.get(&place) {
            Some(&at) => at,
            None => {
                let [classes, center, weights, bias, components] = place.map(range);
                let prepare = || -> Option<Prepared> {
                    let center = finite(&models.center, center)?;
                    let inputs = center.len();
                    let (weights, bias) = match transform {
                        true => (rows_of(&models.component_lists, components, inputs)?, Vec::new()),
                        false => {
                            if classes.is_empty() || weights.len() != classes.len() || bias.len() != classes.len() {
                                return None;
                            }
                            let bias = finite(&models.bias, bias)?;
                            (rows_of(&models.weight_lists, weights, inputs)?, bias)
                        }
                    };
                    let labels = classes.clone().all(|at| models.labels.is_valid(at));
                    (inputs > 0 && labels).then_some(Prepared {
                        classes,
                        center,
                        weights,
                        bias,
                    })
                };
                let model = prepare().ok_or_else(|| invalid(format!("{name}: this is not a model of {FIT}")))?;
                self.prepared.push(model);
                self.places.insert(place, self.prepared.len() - 1);
                self.prepared.len() - 1
            }
        };
        Ok(&self.prepared[at])
    }
}

/// `lda_predict(model, x)`, the most likely class, and with `probabilities` `lda_proba(model, x)`, a map from each class to
/// how likely it is.
struct Classify {
    probabilities: bool,
}

impl ScalarUdf for Classify {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self {
            probabilities: self.probabilities,
        }))
    }
}

impl ScalarUdfExecutor for Classify {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let name = if self.probabilities { PROBA } else { PREDICT };
        let count = arguments.len();
        let models = Models::new(arguments.column(0), count)?;
        let x = Lists::new(arguments.column(1), count);

        *result = Vector::new(result.logical_type().clone(), count.max(1));
        let mut seen = Seen::default();
        let (mut inputs, mut scores) = (Vec::new(), Vec::new());
        // of the maps: for each value, where its label is, and the probability
        let mut values: Vec<(usize, f64)> = Vec::new();
        for row in 0..count {
            let (Some(place), Some(given)) = (models.place(row), x.range(row)) else {
                result.set_null(row, true);
                continue;
            };
            let model = seen.get(name, &models, place, false)?;
            centred(name, &x, given, &model.center, &mut inputs)?;
            scores.clear();
            scores.extend(
                model
                    .bias
                    .iter()
                    .zip(model.weights.chunks(inputs.len()))
                    .map(|(bias, weights)| bias + dot(weights, &inputs)),
            );
            check_size(name, &scores)?;
            let best = scores.iter().enumerate().fold(
                0,
                |best, (class, score)| if *score > scores[best] { class } else { best },
            );
            if !self.probabilities {
                Label::read(&models.labels, &models.ty, model.classes.start + best).write(result, row);
                continue;
            }
            // shares of the most likely one first, which can't be too large
            let highest = scores[best];
            scores.iter_mut().for_each(|score| *score = (*score - highest).exp());
            let total: f64 = scores.iter().sum();
            result.data_mut::<ListEntry>()[row] = ListEntry::new(values.len() as u64, scores.len() as u64);
            values.extend(
                model
                    .classes
                    .clone()
                    .zip(&scores)
                    .map(|(label, score)| (label, score / total)),
            );
        }
        if self.probabilities {
            write_maps(result, &models.labels, &models.ty, &values)?;
        }
        Ok(())
    }
}

/// `lda_transform(model, x)`: `(x - center) · component` for each component.
struct Transform;

impl ScalarUdf for Transform {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self))
    }
}

impl ScalarUdfExecutor for Transform {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let count = arguments.len();
        let models = Models::new(arguments.column(0), count)?;
        let x = Lists::new(arguments.column(1), count);

        *result = Vector::new(inputs_type(), count.max(1));
        let mut seen = Seen::default();
        let (mut inputs, mut values) = (Vec::new(), Vec::new());
        for row in 0..count {
            let (Some(place), Some(given)) = (models.place(row), x.range(row)) else {
                result.set_null(row, true);
                continue;
            };
            let model = seen.get(TRANSFORM, &models, place, true)?;
            centred(TRANSFORM, &x, given, &model.center, &mut inputs)?;
            let from = values.len();
            values.extend(
                model
                    .weights
                    .chunks(inputs.len())
                    .map(|component| dot(component, &inputs)),
            );
            check_size(TRANSFORM, &values[from..])?;
            result.data_mut::<ListEntry>()[row] = ListEntry::new(from as u64, (values.len() - from) as u64);
        }
        result.set_list_size(values.len());
        result.list_child_mut().data_mut::<f64>()[..values.len()].copy_from_slice(&values);
        Ok(())
    }
}
