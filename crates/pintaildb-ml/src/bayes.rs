//! `naive_bayes`, `naive_bayes_predict` and `naive_bayes_proba`: Gaussian naive Bayes, which takes each input to follow a
//! normal distribution of its own in each class.

use std::borrow::Cow;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType, LogicalTypeId};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::columns::Columns;
use crate::moments::Buffers;
use crate::rows::{Lists, Taken, by_state, different_lengths, inputs_type, invalid, set_list, state_mut};

/// The most classes of a model: more is most likely an id given as the label.
const MAX_CLASSES: usize = 1000;
/// The part of an input's variance over all rows that is added to that of each class, as an input that is constant in a
/// class would rule out any other value.
const SMOOTHING: f64 = 1e-9;

const FIT: &str = "naive_bayes";
const PREDICT: &str = "naive_bayes_predict";
const PROBA: &str = "naive_bayes_proba";

/// What `naive_bayes` gives: the classes in order, and for each its rows and the mean and variance of each input.
fn model_type(label: &LogicalType) -> LogicalType {
    LogicalType::struct_type(vec![
        ("classes".to_string(), LogicalType::list(label.clone())),
        ("n".to_string(), LogicalType::list(LogicalType::BIGINT)),
        ("mean".to_string(), LogicalType::list(inputs_type())),
        ("var".to_string(), LogicalType::list(inputs_type())),
    ])
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let labels = [LogicalType::VARCHAR, LogicalType::BIGINT, LogicalType::BOOLEAN];
    let fits = labels.iter().map(|label| {
        let arguments = vec![label.clone(), inputs_type()];
        user_aggregate_function(FIT, arguments, model_type(label), Arc::new(NaiveBayes))
    });
    functions.register_aggregate(user_aggregate_set(FIT, fits.collect()))?;
    for (name, probabilities) in [(PREDICT, false), (PROBA, true)] {
        let overloads = labels.iter().map(|label| ScalarUdfOverload {
            name: name.to_string(),
            arguments: vec![model_type(label), inputs_type()],
            varargs: None,
            return_type: match probabilities {
                true => LogicalType::map(label.clone(), LogicalType::DOUBLE),
                false => label.clone(),
            },
            special_handling: false,
            volatile: false,
            function: Arc::new(Classify { probabilities }),
        });
        functions.register_scalar(ScalarUdfSet {
            name: name.to_string(),
            functions: overloads.collect(),
        })?;
    }
    Ok(())
}

/// The label of a row, or a class. In the order of `ORDER BY`.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Label<'a> {
    Boolean(bool),
    Number(i64),
    Text(Cow<'a, [u8]>),
}

impl<'a> Label<'a> {
    /// The label of `row`, which is not NULL.
    fn read(labels: &'a UnifiedFormat, ty: &LogicalType, row: usize) -> Self {
        let at = labels.sel.get(row);
        match ty.id() {
            LogicalTypeId::Boolean => Self::Boolean(labels.data::<bool>()[at]),
            LogicalTypeId::BigInt => Self::Number(labels.data::<i64>()[at]),
            _ => Self::Text(Cow::Borrowed(labels.str_at(row))),
        }
    }

    fn write(&self, labels: &mut Vector, row: usize) {
        match self {
            Self::Boolean(value) => labels.data_mut::<bool>()[row] = *value,
            Self::Number(value) => labels.data_mut::<i64>()[row] = *value,
            Self::Text(value) => labels.set_str(row, value),
        }
    }

    fn into_owned(self) -> Label<'static> {
        match self {
            Self::Boolean(value) => Label::Boolean(value),
            Self::Number(value) => Label::Number(value),
            Self::Text(value) => Label::Text(Cow::Owned(value.into_owned())),
        }
    }

    fn bytes(&self) -> usize {
        match self {
            Self::Text(value) => value.len(),
            _ => 0,
        }
    }
}

/// `naive_bayes(label, x)`. As the regressions do, it leaves out rows with a NULL.
struct NaiveBayes;

#[derive(Default)]
struct BayesState {
    /// the classes in order, each with its place in `sums`
    classes: Vec<(Label<'static>, usize)>,
    sums: Vec<Columns>,
    /// how many inputs the rows have, 0 before the first
    inputs: usize,
}

impl BayesState {
    /// The place in `sums` of the class `label`.
    fn class(&mut self, label: Label<'_>) -> Result<usize> {
        match self.classes.binary_search_by(|(have, _)| have.cmp(&label)) {
            Ok(at) => Ok(self.classes[at].1),
            Err(_) if self.classes.len() == MAX_CLASSES => Err(invalid(format!(
                "{FIT}: a model can have {MAX_CLASSES} classes at most; is the label an id?"
            ))),
            Err(at) => {
                self.classes.insert(at, (label.into_owned(), self.sums.len()));
                self.sums.push(Columns::default());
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
            + self.sums.capacity() * size_of::<Columns>()
            + self.sums.iter().map(Columns::bytes).sum::<usize>()
    }
}

impl AggregateUdf for NaiveBayes {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(BayesState::default()))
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
            let class = state_mut::<BayesState>(states[of])?.class(Label::read(&labels, ty, row))?;
            // the state and the class in one number, for the rows of a class to come together
            let of = of * MAX_CLASSES + class;
            taken.push(Taken { of, row, values });
        }
        let mut buffers = Buffers::default();
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns(FIT, group, &mut values)?;
            let state = state_mut::<BayesState>(states[group[0].of / MAX_CLASSES])?;
            state.check(inputs)?;
            state.sums[group[0].of % MAX_CLASSES].add(FIT, inputs, &values, &mut buffers)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state_mut::<BayesState>(source)?, state_mut::<BayesState>(target)?);
            if source.inputs == 0 {
                continue;
            }
            target.check(source.inputs)?;
            for (label, at) in &source.classes {
                let class = target.class(label.clone())?;
                target.sums[class].combine(FIT, &source.sums[*at])?;
            }
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<BayesState>(state)?;
            if state.inputs == 0 {
                result.set_null(row, true);
                continue;
            }
            let mut all = Columns::default();
            for sums in &state.sums {
                all.combine(FIT, sums)?;
            }
            let smoothing = (0..state.inputs)
                .map(|input| Ok(all.variance(input)? * SMOOTHING))
                .collect::<Result<Vec<f64>>>()?;

            let [classes, rows, means, variances] = result.struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a model has four fields"));
            };
            let count = state.classes.len();
            let from = [&mut *classes, &mut *rows, &mut *means, &mut *variances].map(|list| add_list(list, row, count));
            for (place, (label, at)) in state.classes.iter().enumerate() {
                let sums = &state.sums[*at];
                label.write(classes.list_child_mut(), from[0] + place);
                rows.list_child_mut().data_mut::<i64>()[from[1] + place] = sums.rows() as i64;
                let mean: Vec<f64> = (0..state.inputs).map(|input| sums.mean(input)).collect();
                set_list(means.list_child_mut(), from[2] + place, &mean);
                let variance = smoothing
                    .iter()
                    .enumerate()
                    .map(|(input, smoothing)| Ok(sums.variance(input)? + smoothing))
                    .collect::<Result<Vec<f64>>>()?;
                set_list(variances.list_child_mut(), from[3] + place, &variance);
            }
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<BayesState>();
        of.map_or(0, |of| size_of::<BayesState>() + of.bytes())
    }
}

/// Makes the list of `row`, not set before, one of `count` values, which are still to be set. Gives the place of the first.
fn add_list(lists: &mut Vector, row: usize, count: usize) -> usize {
    let from = lists.list_size();
    lists.set_list_size(from + count);
    lists.data_mut::<ListEntry>()[row] = ListEntry::new(from as u64, count as u64);
    from
}

/// `naive_bayes_predict(model, x)`, the most likely class, and with `probabilities` `naive_bayes_proba(model, x)`, a map
/// from each class to how likely it is.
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

/// The models of a chunk.
struct Models {
    /// of the labels in the lists of classes
    ty: LogicalType,
    labels: UnifiedFormat,
    classes: UnifiedFormat,
    n: UnifiedFormat,
    n_values: UnifiedFormat,
    /// the lists of a model, each of a list of inputs
    mean: UnifiedFormat,
    mean_lists: Lists,
    var: UnifiedFormat,
    var_lists: Lists,
}

/// A model made ready to be used on many rows.
struct Prepared {
    /// where its labels are
    classes: Range<usize>,
    inputs: usize,
    /// for each class, the logarithm of its share of the rows and of the heights of its distributions
    constants: Vec<f64>,
    /// for each class and input, the mean and half of 1 / variance, 0 for an input that says nothing
    distributions: Vec<(f64, f64)>,
}

/// Where the lists of a model are: rows with the same have the same model.
type Place = [(u64, u64); 4];

impl Models {
    fn new(models: &Vector, count: usize) -> Result<Self> {
        let [classes, n, mean, var] = models.struct_children() else {
            return Err(Error::new(ErrorKind::Internal, "a model has four fields"));
        };
        let flat = |vector: &Vector| {
            let mut vector = vector.clone();
            vector.flatten(count);
            vector
        };
        let [classes, n, mean, var] = [flat(classes), flat(n), flat(mean), flat(var)];
        Ok(Self {
            ty: classes.list_child().logical_type().clone(),
            labels: classes.list_child().to_unified(classes.list_size()),
            classes: classes.to_unified(count),
            n_values: n.list_child().to_unified(n.list_size()),
            n: n.to_unified(count),
            mean_lists: Lists::new(mean.list_child(), mean.list_size()),
            mean: mean.to_unified(count),
            var_lists: Lists::new(var.list_child(), var.list_size()),
            var: var.to_unified(count),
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
        Some([
            entry(&self.classes)?,
            entry(&self.n)?,
            entry(&self.mean)?,
            entry(&self.var)?,
        ])
    }

    /// The model at `place`; `None` if it is not one that `naive_bayes` can give.
    fn prepare(&self, place: Place) -> Option<Prepared> {
        let [classes, n, mean, var] = place.map(|(offset, length)| offset as usize..(offset + length) as usize);
        if classes.is_empty() || [&n, &mean, &var].iter().any(|list| list.len() != classes.len()) {
            return None;
        }
        let all_valid = |values: &UnifiedFormat, range: &Range<usize>| range.clone().all(|at| values.is_valid(at));
        if !all_valid(&self.labels, &classes) || !all_valid(&self.n_values, &n) {
            return None;
        }
        let rows = |at: usize| self.n_values.data::<i64>()[self.n_values.sel.get(at)];
        let total: f64 = n.clone().map(|at| rows(at) as f64).sum();
        let inputs = self.mean_lists.range(mean.start)?.len();
        let mut constants = Vec::with_capacity(classes.len());
        let mut distributions = Vec::with_capacity(classes.len() * inputs);
        for ((n, mean), var) in n.zip(mean).zip(var) {
            let (mean, var) = (self.mean_lists.range(mean)?, self.var_lists.range(var)?);
            if rows(n) <= 0 || mean.len() != inputs || var.len() != inputs {
                return None;
            }
            let mut constant = (rows(n) as f64 / total).ln();
            for (mean, var) in mean.zip(var) {
                let (mean, var) = (self.mean_lists.value(mean), self.var_lists.value(var));
                if !mean.is_finite() || !var.is_finite() || var < 0.0 {
                    return None;
                }
                // (1 / variance is too large for a DOUBLE below this)
                if var < f64::MIN_POSITIVE {
                    distributions.push((mean, 0.0));
                } else {
                    constant -= 0.5 * (std::f64::consts::TAU.ln() + var.ln());
                    distributions.push((mean, 0.5 / var));
                }
            }
            constants.push(constant);
        }
        Some(Prepared {
            classes,
            inputs,
            constants,
            distributions,
        })
    }
}

impl Prepared {
    /// For each class, the logarithm of how likely it is together with these inputs.
    fn score(&self, inputs: &[f64], scores: &mut Vec<f64>) {
        scores.clear();
        for (class, constant) in self.constants.iter().enumerate() {
            let distributions = &self.distributions[class * self.inputs..][..self.inputs];
            let distance: f64 = distributions
                .iter()
                .zip(inputs)
                .map(|((mean, by), x)| if *by == 0.0 { 0.0 } else { (x - mean) * (x - mean) * by })
                .sum();
            // (a value so far away that this is infinite says the same of all classes)
            scores.push((constant - distance).max(f64::MIN));
        }
    }
}

impl ScalarUdfExecutor for Classify {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let name = if self.probabilities { PROBA } else { PREDICT };
        let count = arguments.len();
        let mut structs = arguments.column(0).clone();
        structs.flatten(count);
        let models = Models::new(&structs, count)?;
        let x = Lists::new(arguments.column(1), count);

        *result = Vector::new(result.logical_type().clone(), count.max(1));
        let mut prepared: Vec<Prepared> = Vec::new();
        let mut places: HashMap<Place, usize> = HashMap::new();
        let mut last: Option<(Place, usize)> = None;
        let (mut inputs, mut scores) = (Vec::new(), Vec::new());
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
                        prepared.push(model.ok_or_else(|| invalid(format!("{name}: this is not a model of {FIT}")))?);
                        places.insert(place, prepared.len() - 1);
                        prepared.len() - 1
                    }
                },
            };
            last = Some((place, at));
            let model = &prepared[at];
            if range.len() != model.inputs {
                return Err(invalid(format!(
                    "{name}: the model has {} inputs, got {}",
                    model.inputs,
                    range.len()
                )));
            }
            inputs.clear();
            inputs.extend(range.map(|at| x.value(at)));
            if let Some(input) = inputs.iter().position(|value| !value.is_finite()) {
                return Err(invalid(format!("{name}: input {} is {}", input + 1, inputs[input])));
            }
            model.score(&inputs, &mut scores);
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
            result.set_list_size(values.len());
            let [labels, probabilities] = result.list_child_mut().struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a map has keys and values"));
            };
            for (at, (label, _)) in values.iter().enumerate() {
                Label::read(&models.labels, &models.ty, *label).write(labels, at);
            }
            for (slot, (_, probability)) in probabilities.data_mut::<f64>().iter_mut().zip(&values) {
                *slot = *probability;
            }
        }
        Ok(())
    }
}
