//! `decision_tree`, `random_forest`, their forms for numbers, and the functions that use their models.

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

use crate::label::{Label, write_maps};
use crate::rows::{
    Lists, Taken, add_list, by_state, different_lengths, double, inputs_type, invalid, not_finite, set_list, state_mut,
    take_rows,
};
use crate::tree::{Forest, Settings, Target, grow};

/// The most classes of a model: more is most likely an id given as the label.
const MAX_CLASSES: usize = 1000;
/// The largest number to predict, for sums of any number of rows and trees to be DOUBLEs too.
const LARGEST: f64 = 1e280;

/// A setting that can follow the inputs: its name, the value it has if it isn't given, and the smallest and largest.
type Setting = (&'static str, i64, i64, i64);

const DEPTH: Setting = ("max_depth", 12, 1, 50);
const LEAST: Setting = ("min_rows", 1, 1, i64::MAX / 4);
const TREE_SETTINGS: &[Setting] = &[DEPTH, LEAST];
const FOREST_SETTINGS: &[Setting] = &[("trees", 100, 1, 1000), DEPTH, LEAST, ("seed", 0, i64::MIN, i64::MAX)];

/// A model of classes has the labels in order; one of numbers has no such field.
fn model_type(label: Option<&LogicalType>) -> LogicalType {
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
    fields.push(("trees".to_string(), LogicalType::list(tree)));
    fields.push(("importance".to_string(), inputs_type()));
    fields.push(("n".to_string(), LogicalType::BIGINT));
    LogicalType::struct_type(fields)
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let labels = [LogicalType::VARCHAR, LogicalType::BIGINT, LogicalType::BOOLEAN];
    for (name, forest) in [("decision_tree", false), ("random_forest", true)] {
        let settings = if forest { FOREST_SETTINGS } else { TREE_SETTINGS };
        let fits = |name: &'static str, targets: &[(LogicalType, LogicalType)], numbers: bool| {
            let mut fits = Vec::new();
            for (target, model) in targets {
                for given in 0..=settings.len() {
                    let mut arguments = vec![target.clone(), inputs_type()];
                    arguments.extend(std::iter::repeat_n(LogicalType::BIGINT, given));
                    let fit = Arc::new(Fit {
                        name,
                        numbers,
                        forest,
                        settings,
                        given,
                    });
                    fits.push(user_aggregate_function(name, arguments, model.clone(), fit));
                }
            }
            functions.register_aggregate(user_aggregate_set(name, fits))
        };
        let classes = labels.clone().map(|label| (label.clone(), model_type(Some(&label))));
        fits(name, &classes, false)?;
        let regression = if forest {
            "random_forest_regression"
        } else {
            "decision_tree_regression"
        };
        fits(regression, &[(LogicalType::DOUBLE, model_type(None))], true)?;
    }
    for (name, probabilities) in [
        ("decision_tree_predict", false),
        ("decision_tree_proba", true),
        ("random_forest_predict", false),
        ("random_forest_proba", true),
    ] {
        let overload = |label: Option<&LogicalType>| ScalarUdfOverload {
            name: name.to_string(),
            arguments: vec![model_type(label), inputs_type()],
            varargs: None,
            return_type: match label {
                Some(label) if probabilities => LogicalType::map(label.clone(), LogicalType::DOUBLE),
                Some(label) => label.clone(),
                None => LogicalType::DOUBLE,
            },
            special_handling: false,
            volatile: false,
            function: Arc::new(Predict { name, probabilities }),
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
    forest: bool,
    settings: &'static [Setting],
    /// how many of the settings are arguments
    given: usize,
}

#[derive(Default)]
struct FitState {
    /// the inputs, and the number to predict, or the hash of the label
    rows: KeptRows,
    /// whether a fit took the rows
    used: bool,
    settings: Option<Vec<i64>>,
    /// the labels by their hash
    classes: BTreeMap<u64, Label<'static>>,
    /// what the labels take on the heap
    label_bytes: usize,
}

impl Fit {
    fn set(&self, state: &mut FitState, settings: &[i64]) -> Result<()> {
        match &state.settings {
            Some(have) if have == settings => return Ok(()),
            Some(_) => {
                let names: Vec<&str> = self.settings.iter().map(|(name, ..)| *name).collect();
                return Err(invalid(format!(
                    "{}: {} must be the same for all rows of a model",
                    self.name,
                    names.join(", ")
                )));
            }
            None => {}
        }
        for (value, (name, _, least, most)) in settings.iter().zip(self.settings) {
            if value < least {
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

    fn grow(&self, state: &FitState, rows: KeptRows) -> Result<Forest> {
        let set = |name: &str| {
            let at = self.settings.iter().position(|(have, ..)| *have == name)?;
            Some(state.settings.as_ref()?[at])
        };
        let inputs = rows.columns() - 1;
        let settings = Settings {
            trees: set("trees").unwrap_or(1) as usize,
            max_depth: set("max_depth").unwrap_or(DEPTH.1) as u32,
            min_rows: set("min_rows").unwrap_or(LEAST.1) as u64,
            seed: set("seed").unwrap_or(0) as u64,
            draw: self.forest,
            // as in scikit-learn
            tried: match self.forest && !self.numbers {
                true => (inputs as f64).sqrt() as usize,
                false => inputs,
            },
        };
        let rows = rows.into_reader()?;
        if !self.numbers {
            let mut sorted: Vec<(&Label<'_>, u64)> = state.classes.iter().map(|(hash, label)| (label, *hash)).collect();
            sorted.sort();
            let numbers: HashMap<u64, f64> = sorted
                .iter()
                .zip(0..)
                .map(|((_, hash), at)| (*hash, f64::from(at)))
                .collect();
            let number = |hash: f64| numbers.get(&(hash as u64)).copied().unwrap_or_default();
            return grow(rows, Target::Classes(numbers.len()), number, settings);
        }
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
        grow(rows, target, |y| y, settings)
    }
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
        let mut settings: Vec<i64> = self.settings.iter().map(|(_, value, ..)| *value).collect();
        let mut taken = Vec::with_capacity(count);
        let mut numbers = vec![0.0; count];
        for (row, &of) in rows.iter().enumerate().take(count) {
            let valid = targets.is_valid(row) && given.iter().all(|setting| setting.is_valid(row));
            let Some(values) = x.range(row).filter(|_| valid) else {
                continue;
            };
            for (value, given) in settings.iter_mut().zip(&given) {
                *value = given.data::<i64>()[given.sel.get(row)];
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
            let forest = self.grow(state, kept)?;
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
            let [trees, importance, n] = fields else {
                return Err(Error::new(ErrorKind::Internal, "a model has three more fields"));
            };
            let from = add_list(trees, row, forest.trees.len());
            let [input, threshold, above, value] = trees.list_child_mut().struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a tree has four fields"));
            };
            for (at, tree) in forest.trees.iter().enumerate() {
                set_integers(input, from + at, &tree.input);
                set_list(threshold, from + at, &tree.threshold);
                set_integers(above, from + at, &tree.above);
                set_list(value, from + at, &tree.value);
            }
            set_list(importance, row, &forest.importance);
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

impl ScalarUdfExecutor for Predict {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let not_a_model = || {
            invalid(format!(
                "{}: this is not a model of decision_tree or random_forest",
                self.name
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
        let (classes, trees, importance) = match models.struct_children() {
            [classes, trees, importance, _] => (Some(flat(classes)), flat(trees), flat(importance)),
            [trees, importance, _] => (None, flat(trees), flat(importance)),
            _ => return Err(Error::new(ErrorKind::Internal, "a model has three or four fields")),
        };
        let labels = classes.as_ref().map(|classes| {
            let child = classes.list_child();
            (child.to_unified(classes.list_size()), child.logical_type().clone())
        });
        let all = Trees::new(trees.list_child(), trees.list_size())
            .ok_or_else(|| Error::new(ErrorKind::Internal, "a tree has four fields"))?;
        let x = Lists::new(arguments.column(1), count);
        *result = Vector::new(result.logical_type().clone(), count.max(1));

        // the rows of each model: those with the same list of trees and of classes
        let mut places: HashMap<[(u64, u64); 2], usize> = HashMap::new();
        let mut taken = Vec::with_capacity(count);
        let mut entries = Vec::new();
        for row in 0..count {
            let valid = models.validity().is_valid(row)
                && trees.validity().is_valid(row)
                && importance.validity().is_valid(row)
                && classes.as_ref().is_none_or(|classes| classes.validity().is_valid(row));
            let Some(values) = x.range(row).filter(|_| valid) else {
                result.set_null(row, true);
                continue;
            };
            let entry = |lists: &Vector| {
                let entry = lists.data::<ListEntry>()[row];
                (entry.offset, entry.length)
            };
            let place = [entry(&trees), classes.as_ref().map_or((0, 1), entry)];
            let of = *places.entry(place).or_insert_with(|| {
                entries.push((place, entry(&importance).1));
                entries.len() - 1
            });
            taken.push(Taken { of, row, values });
        }

        let (mut values, mut sums) = (Vec::new(), Vec::new());
        let mut maps: Vec<(usize, f64)> = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns(self.name, group, &mut values)?;
            let ([(from, trees), (first_class, width)], have) = entries[group[0].of];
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
            if width == 0 || trees == 0 || !labels.as_ref().is_none_or(valid) {
                return Err(not_a_model());
            }
            sums.clear();
            sums.resize(group.len() * width, 0.0);
            for tree in from..from + trees {
                all.add(tree as usize, &values, group.len(), width, &mut sums)
                    .ok_or_else(not_a_model)?;
            }
            for (taken, sums) in group.iter().zip(sums.chunks_exact(width)) {
                let Some((labels, ty)) = &labels else {
                    result.data_mut::<f64>()[taken.row] = sums[0] / trees as f64;
                    continue;
                };
                if self.probabilities {
                    result.data_mut::<ListEntry>()[taken.row] = ListEntry::new(maps.len() as u64, width as u64);
                    let shares = sums.iter().enumerate();
                    maps.extend(shares.map(|(class, sum)| (first_class as usize + class, sum / trees as f64)));
                    continue;
                }
                let best = (0..width).fold(0, |best, class| if sums[class] > sums[best] { class } else { best });
                Label::read(labels, ty, first_class as usize + best).write(result, taken.row);
            }
        }
        if let (true, Some((labels, ty))) = (self.probabilities, &labels) {
            write_maps(result, labels, ty, &maps)?;
        }
        Ok(())
    }
}
