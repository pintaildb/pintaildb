//! `decision_tree`, `random_forest`, `gradient_boosting`, their forms for numbers, and the functions that use their models.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::kept_rows::KeptRows;
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::boosting::{self, boost, outputs, probabilities};
use crate::label::{Label, write_maps};
use crate::rows::{
    Lists, Taken, add_list, by_state, different_lengths, double, inputs_type, invalid, not_finite, set_list, state_mut,
    take_rows,
};
use crate::tree::{Settings, Target, Tree, grow};

/// The most classes of a model: more is most likely an id given as the label.
const MAX_CLASSES: usize = 1000;
/// The largest number to predict, for sums of any number of rows and trees to be DOUBLEs too.
const LARGEST: f64 = 1e280;

/// The value of a setting.
#[derive(Clone, Copy, PartialEq, PartialOrd)]
enum Value {
    Whole(i64),
    Number(f64),
}

use Value::{Number, Whole};

impl Value {
    fn logical_type(self) -> LogicalType {
        match self {
            Whole(_) => LogicalType::BIGINT,
            Number(_) => LogicalType::DOUBLE,
        }
    }

    /// The value of `row`, which is not NULL, of settings like this one.
    fn read(self, settings: &UnifiedFormat, row: usize) -> Self {
        let at = settings.sel.get(row);
        match self {
            Whole(_) => Whole(settings.data::<i64>()[at]),
            Number(_) => Number(settings.data::<f64>()[at]),
        }
    }
}

impl std::fmt::Display for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Whole(value) => value.fmt(f),
            Number(value) => value.fmt(f),
        }
    }
}

/// A setting that can follow the inputs: its name, the value it has if it isn't given, and the smallest and largest.
type Setting = (&'static str, Value, Value, Value);

const LEAST: Setting = ("min_rows", Whole(1), Whole(1), Whole(i64::MAX / 4));

const fn depth(default: i64) -> Setting {
    ("max_depth", Whole(default), Whole(1), Whole(50))
}

/// What a model is made of.
#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Tree,
    Forest,
    Boosted,
}

impl Kind {
    fn settings(self) -> &'static [Setting] {
        const TREE: &[Setting] = &[depth(12), LEAST];
        const FOREST: &[Setting] = &[
            ("trees", Whole(100), Whole(1), Whole(1000)),
            depth(12),
            LEAST,
            ("seed", Whole(0), Whole(i64::MIN), Whole(i64::MAX)),
        ];
        const BOOSTED: &[Setting] = &[
            ("rounds", Whole(100), Whole(1), Whole(10_000)),
            ("learning_rate", Number(0.1), Number(1e-6), Number(1.0)),
            depth(3),
            LEAST,
        ];
        match self {
            Self::Tree => TREE,
            Self::Forest => FOREST,
            Self::Boosted => BOOSTED,
        }
    }
}

/// A model of classes has the labels in order; one of numbers has no such field. Only a boosted one has `start`.
fn model_type(label: Option<&LogicalType>, boosted: bool) -> LogicalType {
    let integers = || LogicalType::list(LogicalType::INTEGER);
    let tree = LogicalType::struct_type(vec![
        ("input".to_string(), integers()),
        ("threshold".to_string(), inputs_type()),
        ("above".to_string(), integers()),
        ("value".to_string(), inputs_type()),
    ]);
    let mut fields = Vec::new();
    if let Some(label) = label {
        fields.push(("classes".to_string(), LogicalType::list(label.clone())));
    }
    if boosted {
        fields.push(("start".to_string(), inputs_type()));
    }
    fields.push(("trees".to_string(), LogicalType::list(tree)));
    fields.push(("importance".to_string(), inputs_type()));
    fields.push(("n".to_string(), LogicalType::BIGINT));
    LogicalType::struct_type(fields)
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let labels = [LogicalType::VARCHAR, LogicalType::BIGINT, LogicalType::BOOLEAN];
    for (name, regression, kind) in [
        ("decision_tree", "decision_tree_regression", Kind::Tree),
        ("random_forest", "random_forest_regression", Kind::Forest),
        ("gradient_boosting", "gradient_boosting_regression", Kind::Boosted),
    ] {
        let settings = kind.settings();
        let fits = |name: &'static str, targets: &[(LogicalType, LogicalType)], numbers: bool| {
            let mut fits = Vec::new();
            for (target, model) in targets {
                for given in 0..=settings.len() {
                    let mut arguments = vec![target.clone(), inputs_type()];
                    arguments.extend(settings[..given].iter().map(|(_, value, ..)| value.logical_type()));
                    let fit = Arc::new(Fit {
                        name,
                        numbers,
                        kind,
                        given,
                    });
                    fits.push(user_aggregate_function(name, arguments, model.clone(), fit));
                }
            }
            functions.register_aggregate(user_aggregate_set(name, fits))
        };
        let classes = labels
            .clone()
            .map(|label| (label.clone(), model_type(Some(&label), kind == Kind::Boosted)));
        fits(name, &classes, false)?;
        let number = (LogicalType::DOUBLE, model_type(None, kind == Kind::Boosted));
        fits(regression, &[number], true)?;
    }
    for (name, probabilities, boosted) in [
        ("decision_tree_predict", false, false),
        ("decision_tree_proba", true, false),
        ("random_forest_predict", false, false),
        ("random_forest_proba", true, false),
        ("gradient_boosting_predict", false, true),
        ("gradient_boosting_proba", true, true),
    ] {
        let overload = |label: Option<&LogicalType>| ScalarUdfOverload {
            name: name.to_string(),
            arguments: vec![model_type(label, boosted), inputs_type()],
            varargs: None,
            return_type: match label {
                Some(label) if probabilities => LogicalType::map(label.clone(), LogicalType::DOUBLE),
                Some(label) => label.clone(),
                None => LogicalType::DOUBLE,
            },
            special_handling: false,
            volatile: false,
            function: Arc::new(Predict {
                name,
                probabilities,
                boosted,
            }),
        };
        let mut overloads: Vec<_> = labels.iter().map(|label| overload(Some(label))).collect();
        if !probabilities {
            overloads.push(overload(None));
        }
        functions.register_scalar(ScalarUdfSet {
            name: name.to_string(),
            functions: overloads,
        })?;
    }
    Ok(())
}

/// `decision_tree(label, x, ...)` and the like.
struct Fit {
    name: &'static str,
    /// whether it predicts a number and not a class
    numbers: bool,
    kind: Kind,
    /// how many of the settings are arguments
    given: usize,
}

#[derive(Default)]
struct FitState {
    /// the inputs, and the number to predict, or the hash of the label
    rows: KeptRows,
    /// whether a fit took the rows
    used: bool,
    settings: Option<Vec<Value>>,
    /// the labels by their hash
    classes: BTreeMap<u64, Label<'static>>,
    /// what the labels take on the heap
    label_bytes: usize,
}

impl Fit {
    fn set(&self, state: &mut FitState, settings: &[Value]) -> Result<()> {
        match &state.settings {
            Some(have) if have == settings => return Ok(()),
            Some(_) => {
                let names: Vec<&str> = self.kind.settings().iter().map(|(name, ..)| *name).collect();
                return Err(invalid(format!(
                    "{}: {} must be the same for all rows of a model",
                    self.name,
                    names.join(", ")
                )));
            }
            None => {}
        }
        for (value, (name, _, least, most)) in settings.iter().zip(self.kind.settings()) {
            // (or it is NaN)
            if value.partial_cmp(least).is_none_or(Ordering::is_lt) {
                return Err(invalid(format!(
                    "{}: {name} must be at least {least}, got {value}",
                    self.name
                )));
            }
            if value > most {
                return Err(invalid(format!(
                    "{}: {name} can be {most} at most, got {value}",
                    self.name
                )));
            }
        }
        state.settings = Some(settings.to_vec());
        Ok(())
    }

    /// The hash of a label, which stands for it in the rows.
    fn class(&self, state: &mut FitState, label: Label<'_>) -> Result<u64> {
        let hash = label.hash();
        match state.classes.get(&hash) {
            Some(have) if *have == label => Ok(hash),
            // (one chance in billions even with the most classes)
            Some(_) => Err(invalid(format!(
                "{}: two of the labels have the same hash; write one of them differently",
                self.name
            ))),
            None if state.classes.len() == MAX_CLASSES => Err(invalid(format!(
                "{}: a model can have {MAX_CLASSES} classes at most; is the label an id?",
                self.name
            ))),
            None => {
                let label = label.into_owned();
                state.label_bytes += label.bytes() + 2 * size_of::<(u64, Label<'static>)>();
                state.classes.insert(hash, label);
                Ok(hash)
            }
        }
    }

    /// Checks that rows of `inputs` inputs can join those of a state.
    fn check(&self, state: &FitState, inputs: usize) -> Result<()> {
        match state.rows.columns() {
            have if have != 0 && have != inputs + 1 => Err(different_lengths(self.name, have - 1, inputs)),
            _ => Ok(()),
        }
    }

    fn grow(&self, state: &FitState, rows: KeptRows) -> Result<Grown> {
        let set = |name: &str| {
            let settings = self.kind.settings();
            let at = settings.iter().position(|(have, ..)| *have == name)?;
            Some(state.settings.as_ref().map_or(settings[at].1, |given| given[at]))
        };
        let whole = |name: &str, otherwise: i64| match set(name) {
            Some(Whole(value)) => value,
            _ => otherwise,
        };
        let inputs = rows.columns() - 1;
        let (max_depth, min_rows) = (whole("max_depth", 1) as u32, whole("min_rows", 1) as u64);
        let rows = rows.into_reader()?;
        let mut sorted: Vec<(&Label<'_>, u64)> = state.classes.iter().map(|(hash, label)| (label, *hash)).collect();
        sorted.sort();
        let numbers: HashMap<u64, usize> = sorted.iter().enumerate().map(|(at, (_, hash))| (*hash, at)).collect();
        let class = |hash: f64| numbers.get(&(hash as u64)).copied().unwrap_or_default();
        if self.kind == Kind::Boosted {
            let settings = boosting::Settings {
                rounds: whole("rounds", 1) as usize,
                learning_rate: match set("learning_rate") {
                    Some(Number(value)) => value,
                    _ => 1.0,
                },
                max_depth,
                min_rows,
            };
            let model = boost(rows, (!self.numbers).then_some(numbers.len()), class, settings)?;
            return Ok(Grown {
                start: model.start,
                trees: model.trees,
                importance: model.importance,
            });
        }
        let forest = self.kind == Kind::Forest;
        let settings = Settings {
            trees: whole("trees", 1) as usize,
            max_depth,
            min_rows,
            seed: whole("seed", 0) as u64,
            draw: forest,
            // as in scikit-learn
            tried: match forest && !self.numbers {
                true => (inputs as f64).sqrt() as usize,
                false => inputs,
            },
        };
        let forest = if self.numbers {
            let ends = rows.read(
                || (f64::INFINITY, f64::NEG_INFINITY),
                |ends, block| {
                    let fold = |(low, high): (f64, f64), y: &f64| (low.min(*y), high.max(*y));
                    *ends = block.column(inputs).iter().fold(*ends, fold);
                    Ok(())
                },
            )?;
            let low = ends.iter().fold(f64::INFINITY, |low, ends| low.min(ends.0));
            let high = ends.iter().fold(f64::NEG_INFINITY, |high, ends| high.max(ends.1));
            let target = Target::number(low, high, rows.rows());
            grow(rows, target, |y| y, settings)?
        } else {
            grow(
                rows,
                Target::Classes(numbers.len()),
                |hash| class(hash) as f64,
                settings,
            )?
        };
        Ok(Grown {
            start: Vec::new(),
            trees: forest.trees,
            importance: forest.importance,
        })
    }
}

/// A model without its classes.
struct Grown {
    /// only of a boosted one
    start: Vec<f64>,
    trees: Vec<Tree>,
    importance: Vec<f64>,
}

impl AggregateUdf for Fit {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(FitState::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let count = input.len();
        let (targets, ty) = (input.column(0).to_unified(count), input.column(0).logical_type());
        let x = Lists::new(input.column(1), count);
        let given: Vec<UnifiedFormat> = (0..self.given)
            .map(|at| input.column(2 + at).to_unified(count))
            .collect();
        let mut settings: Vec<Value> = self.kind.settings().iter().map(|(_, value, ..)| *value).collect();
        let mut taken = Vec::with_capacity(count);
        let mut numbers = vec![0.0; count];
        for (row, &of) in rows.iter().enumerate().take(count) {
            let valid = targets.is_valid(row) && given.iter().all(|setting| setting.is_valid(row));
            let Some(values) = x.range(row).filter(|_| valid) else {
                continue;
            };
            for (value, given) in settings.iter_mut().zip(&given) {
                *value = value.read(given, row);
            }
            let state = state_mut::<FitState>(states[of])?;
            self.set(state, &settings)?;
            numbers[row] = match self.numbers {
                true => {
                    let y = double(&targets, row).unwrap_or_default();
                    if !y.is_finite() {
                        return Err(not_finite(self.name, None, y));
                    }
                    if y.abs() > LARGEST {
                        return Err(invalid(format!(
                            "{}: the numbers to predict are too large: divide them by a constant first",
                            self.name
                        )));
                    }
                    y + 0.0
                }
                false => self.class(state, Label::read(&targets, ty, row))? as f64,
            };
            taken.push(Taken { of, row, values });
        }
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns(self.name, group, &mut values)?;
            // (-0.0 is 0.0, also for the hash of a row)
            values.iter_mut().for_each(|value| *value += 0.0);
            values.extend(group.iter().map(|taken| numbers[taken.row]));
            let state = state_mut::<FitState>(states[group[0].of])?;
            self.check(state, inputs)?;
            state.rows.add(inputs + 1, &values)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state_mut::<FitState>(source)?, state_mut::<FitState>(target)?);
            let Some(settings) = &source.settings else {
                continue;
            };
            self.set(target, settings)?;
            if source.rows.columns() == 0 {
                continue;
            }
            self.check(target, source.rows.columns() - 1)?;
            for label in source.classes.values() {
                self.class(target, label.clone())?;
            }
            target.rows.append(&mut source.rows)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<FitState>(state)?;
            let Some(kept) = take_rows(self.name, &mut state.rows, &mut state.used)? else {
                result.set_null(row, true);
                continue;
            };
            let rows = kept.rows();
            let model = self.grow(state, kept)?;
            let mut fields = result.struct_children_mut();
            if !self.numbers {
                let Some((classes, others)) = fields.split_first_mut() else {
                    return Err(Error::new(ErrorKind::Internal, "a model has four fields"));
                };
                let mut labels: Vec<&Label<'_>> = state.classes.values().collect();
                labels.sort();
                let from = add_list(classes, row, labels.len());
                for (at, label) in labels.into_iter().enumerate() {
                    label.write(classes.list_child_mut(), from + at);
                }
                fields = others;
            }
            if self.kind == Kind::Boosted {
                let Some((start, others)) = fields.split_first_mut() else {
                    return Err(Error::new(ErrorKind::Internal, "a boosted model has a start"));
                };
                set_list(start, row, &model.start);
                fields = others;
            }
            let [trees, importance, n] = fields else {
                return Err(Error::new(ErrorKind::Internal, "a model has three more fields"));
            };
            let from = add_list(trees, row, model.trees.len());
            let [input, threshold, above, value] = trees.list_child_mut().struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a tree has four fields"));
            };
            for (at, tree) in model.trees.iter().enumerate() {
                set_integers(input, from + at, &tree.input);
                set_list(threshold, from + at, &tree.threshold);
                set_integers(above, from + at, &tree.above);
                set_list(value, from + at, &tree.value);
            }
            set_list(importance, row, &model.importance);
            n.data_mut::<i64>()[row] = rows as i64;
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<FitState>();
        of.map_or(0, |of| {
            size_of::<FitState>() + of.rows.uncounted_bytes() + of.label_bytes
        })
    }
}

/// Makes `values` the list of `row`, a row of `lists` not set before.
fn set_integers(lists: &mut Vector, row: usize, values: &[i32]) {
    let from = add_list(lists, row, values.len());
    lists.list_child_mut().data_mut::<i32>()[from..from + values.len()].copy_from_slice(values);
}

/// `..._predict(model, x)`: the class that is most likely, or the number; and with `probabilities` `..._proba(model, x)`, a map
/// from each class to how likely it is.
struct Predict {
    name: &'static str,
    probabilities: bool,
    /// whether the models are those of `gradient_boosting`
    boosted: bool,
}

impl ScalarUdf for Predict {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self { ..*self }))
    }
}

/// The lists of whole numbers or DOUBLEs of a field of the trees.
struct Field {
    entries: UnifiedFormat,
    values: UnifiedFormat,
}

impl Field {
    fn new(lists: &Vector, count: usize) -> Self {
        Self {
            entries: lists.to_unified(count),
            values: lists.list_child().to_unified(lists.list_size()),
        }
    }

    /// Where the list of `tree` is.
    fn range(&self, tree: usize) -> Option<Range<usize>> {
        let entry = self
            .entries
            .is_valid(tree)
            .then(|| self.entries.data::<ListEntry>()[self.entries.sel.get(tree)])?;
        Some(entry.offset as usize..(entry.offset + entry.length) as usize)
    }
}

/// The trees of models.
struct Trees {
    input: Field,
    threshold: Field,
    above: Field,
    value: Field,
}

impl Trees {
    fn new(trees: &Vector, count: usize) -> Option<Self> {
        let mut trees = trees.clone();
        trees.flatten(count);
        let flat = |field: &Vector| {
            let mut field = field.clone();
            field.flatten(count);
            // (the numbers one after another, to be read as a slice)
            let size = field.list_size();
            field.list_child_mut().flatten(size);
            Field::new(&field, count)
        };
        let [input, threshold, above, value] = trees.struct_children() else {
            return None;
        };
        Some(Self {
            input: flat(input),
            threshold: flat(threshold),
            above: flat(above),
            value: flat(value),
        })
    }

    /// Adds what `tree` predicts for each of the `rows` rows, `width` numbers a row, to `sums`. The inputs are column by column.
    /// `None` if this is not a tree that a fit can give.
    fn add(&self, tree: usize, inputs: &[f64], rows: usize, width: usize, sums: &mut [f64]) -> Option<()> {
        let input = &self.input.values.data::<i32>()[self.input.range(tree)?];
        let threshold = &self.threshold.values.data::<f64>()[self.threshold.range(tree)?];
        let above = &self.above.values.data::<i32>()[self.above.range(tree)?];
        let value = &self.value.values.data::<f64>()[self.value.range(tree)?];
        let nodes = input.len();
        if threshold.len() != nodes || above.len() != nodes || value.len() != nodes * width {
            return None;
        }
        for (row, sums) in sums.chunks_exact_mut(width).enumerate() {
            let mut node = 0;
            loop {
                let of = usize::try_from(*input.get(node)?).ok()?;
                if of == 0 {
                    break;
                }
                let x = *inputs.get((of - 1) * rows + row)?;
                node = match x <= threshold[node] {
                    true => node + 1,
                    // (always further on, so this ends)
                    false => usize::try_from(above[node])
                        .ok()?
                        .checked_sub(1)
                        .filter(|next| *next > node)?,
                };
            }
            for (sum, value) in sums.iter_mut().zip(&value[node * width..][..width]) {
                *sum += value;
            }
        }
        Some(())
    }
}

impl Predict {
    /// Writes the answers for the rows of a model, by `sums`, each `by` times the number or the probabilities of the classes.
    /// The labels of those are from `first_class` on.
    #[expect(clippy::too_many_arguments)]
    fn write(
        &self,
        group: &[Taken],
        sums: &[f64],
        by: f64,
        first_class: usize,
        labels: Option<&(UnifiedFormat, LogicalType)>,
        maps: &mut Vec<(usize, f64)>,
        result: &mut Vector,
    ) {
        let width = sums.len() / group.len();
        for (taken, sums) in group.iter().zip(sums.chunks_exact(width)) {
            let Some((labels, ty)) = labels else {
                result.data_mut::<f64>()[taken.row] = sums[0] / by;
                continue;
            };
            if self.probabilities {
                result.data_mut::<ListEntry>()[taken.row] = ListEntry::new(maps.len() as u64, width as u64);
                let shares = sums.iter().enumerate();
                maps.extend(shares.map(|(class, sum)| (first_class + class, sum / by)));
                continue;
            }
            let best = (0..width).fold(0, |best, class| if sums[class] > sums[best] { class } else { best });
            Label::read(labels, ty, first_class + best).write(result, taken.row);
        }
    }
}

impl ScalarUdfExecutor for Predict {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let not_a_model = || {
            invalid(format!(
                "{}: this is not a model of {}",
                self.name,
                if self.boosted {
                    "gradient_boosting"
                } else {
                    "decision_tree or random_forest"
                }
            ))
        };
        let count = arguments.len();
        let mut models = arguments.column(0).clone();
        models.flatten(count);
        let flat = |field: &Vector| {
            let mut field = field.clone();
            field.flatten(count);
            field
        };
        let (classes, start, trees, importance) = match (self.boosted, models.struct_children()) {
            (false, [classes, trees, importance, _]) => (Some(classes), None, trees, importance),
            (false, [trees, importance, _]) => (None, None, trees, importance),
            (true, [classes, start, trees, importance, _]) => (Some(classes), Some(start), trees, importance),
            (true, [start, trees, importance, _]) => (None, Some(start), trees, importance),
            _ => return Err(Error::new(ErrorKind::Internal, "a model has other fields")),
        };
        let (classes, trees, importance) = (classes.map(flat), flat(trees), flat(importance));
        let start = start.map(|start| Lists::new(start, count));
        let labels = classes.as_ref().map(|classes| {
            let child = classes.list_child();
            (child.to_unified(classes.list_size()), child.logical_type().clone())
        });
        let all = Trees::new(trees.list_child(), trees.list_size())
            .ok_or_else(|| Error::new(ErrorKind::Internal, "a tree has four fields"))?;
        let x = Lists::new(arguments.column(1), count);
        *result = Vector::new(result.logical_type().clone(), count.max(1));

        // the rows of each model: those with the same lists of trees, of classes and of where to start
        let mut places: HashMap<[(u64, u64); 3], usize> = HashMap::new();
        let mut taken = Vec::with_capacity(count);
        let mut entries = Vec::new();
        for row in 0..count {
            let valid = models.validity().is_valid(row)
                && trees.validity().is_valid(row)
                && importance.validity().is_valid(row)
                && classes.as_ref().is_none_or(|classes| classes.validity().is_valid(row))
                && start.as_ref().is_none_or(|start| start.range(row).is_some());
            let Some(values) = x.range(row).filter(|_| valid) else {
                result.set_null(row, true);
                continue;
            };
            let entry = |lists: &Vector| {
                let entry = lists.data::<ListEntry>()[row];
                (entry.offset, entry.length)
            };
            let start_at = start.as_ref().and_then(|start| start.range(row));
            let start_at = start_at.map_or((0, 0), |at| (at.start as u64, at.len() as u64));
            let place = [entry(&trees), classes.as_ref().map_or((0, 1), entry), start_at];
            let of = *places.entry(place).or_insert_with(|| {
                entries.push((place, entry(&importance).1, row));
                entries.len() - 1
            });
            taken.push(Taken { of, row, values });
        }

        let (mut values, mut sums) = (Vec::new(), Vec::new());
        let (mut scores, mut likely) = (Vec::new(), Vec::new());
        let mut maps: Vec<(usize, f64)> = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns(self.name, group, &mut values)?;
            let ([(from, trees), (first_class, width), _], have, of_row) = entries[group[0].of];
            if have != inputs as u64 {
                return Err(invalid(format!(
                    "{}: the model has {have} inputs, got {inputs}",
                    self.name
                )));
            }
            let width = width as usize;
            let valid = |(labels, _): &(UnifiedFormat, LogicalType)| {
                (0..width).all(|class| labels.is_valid(first_class as usize + class))
            };
            if width == 0 || (trees == 0 && !self.boosted) || !labels.as_ref().is_none_or(valid) {
                return Err(not_a_model());
            }
            if let Some(start) = &start {
                let start: Vec<f64> = start
                    .range(of_row)
                    .unwrap_or_default()
                    .map(|at| start.value(at))
                    .collect();
                if start.len() != outputs(labels.as_ref().map(|_| width)) || trees % start.len() as u64 != 0 {
                    return Err(not_a_model());
                }
                // the scores, all rows of one after another
                sums.clear();
                sums.extend(start.iter().flat_map(|start| std::iter::repeat_n(*start, group.len())));
                for (tree, output) in (from..from + trees).zip((0..start.len()).cycle()) {
                    let sums = &mut sums[output * group.len()..][..group.len()];
                    all.add(tree as usize, &values, group.len(), 1, sums)
                        .ok_or_else(not_a_model)?;
                }
                if labels.is_some() {
                    likely.clear();
                    likely.resize(group.len() * width, 1.0);
                    if width > 1 {
                        for (row, likely) in likely.chunks_exact_mut(width).enumerate() {
                            scores.clear();
                            scores.extend((0..start.len()).map(|output| sums[output * group.len() + row]));
                            probabilities(&scores, likely);
                        }
                    }
                    std::mem::swap(&mut sums, &mut likely);
                }
                self.write(
                    group,
                    &sums,
                    1.0,
                    first_class as usize,
                    labels.as_ref(),
                    &mut maps,
                    result,
                );
                continue;
            }
            sums.clear();
            sums.resize(group.len() * width, 0.0);
            for tree in from..from + trees {
                all.add(tree as usize, &values, group.len(), width, &mut sums)
                    .ok_or_else(not_a_model)?;
            }
            self.write(
                group,
                &sums,
                trees as f64,
                first_class as usize,
                labels.as_ref(),
                &mut maps,
                result,
            );
        }
        if let (true, Some((labels, ty))) = (self.probabilities, &labels) {
            write_maps(result, labels, ty, &maps)?;
        }
        Ok(())
    }
}
