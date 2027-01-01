//! `import_model`, which turns a file of another library into a model, and `predict`, `predict_class` and `predict_proba`, which
//! use it.

use std::collections::HashMap;
use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, UnifiedFormat, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::function::udf::{
    ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UserFunctions,
};

use crate::boosting::probabilities;
use crate::forest::{Field, set_integers};
use crate::label::{Label, write_maps};
use crate::logistic::exp_of_negative;
use crate::rows::{Lists, Taken, add_list, by_state, inputs_type, invalid, set_list};
use crate::{lightgbm, xgboost};

const IMPORT: &str = "import_model";
/// The most classes of a model.
pub const MAX_CLASSES: usize = 1000;
/// The most trees of a model.
pub const MAX_TREES: usize = 100_000;

/// What turns the scores of a model into its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Link {
    Identity,
    Exp,
    Sigmoid,
    Softmax,
}

impl Link {
    const ALL: [Self; 4] = [Self::Identity, Self::Exp, Self::Sigmoid, Self::Softmax];

    fn name(self) -> &'static str {
        match self {
            Self::Identity => "identity",
            Self::Exp => "exp",
            Self::Sigmoid => "sigmoid",
            Self::Softmax => "softmax",
        }
    }
}

/// A model of another library.
pub struct Model {
    /// where it is from, for people
    pub source: String,
    /// the names of the inputs
    pub inputs: Vec<String>,
    /// how many classes it tells apart, 0 if it predicts a number
    pub classes: usize,
    pub link: Link,
    /// the score of each output before the first tree
    pub start: Vec<f64>,
    /// one of each output after another, again and again
    pub trees: Vec<Vec<NodeOfTree>>,
}

/// A node of a tree. Rows up to `threshold` go on to the next node in the list, others to that at `above`.
#[derive(Clone, Debug, PartialEq)]
pub struct NodeOfTree {
    /// the place of the input it looks at, from 1 on; 0 for a leaf
    pub input: i32,
    pub threshold: f64,
    /// from 1 on
    pub above: i32,
    /// whether a missing input goes to `above`
    pub missing_above: bool,
    /// what a leaf adds to the score
    pub value: f64,
}

impl NodeOfTree {
    pub fn leaf(value: f64) -> Self {
        Self {
            input: 0,
            threshold: 0.0,
            above: 0,
            missing_above: false,
            value,
        }
    }
}

/// Puts the nodes of a tree, whose first is node 0 of `nodes`, in the order of ours. `node` gives one of them, and for a split
/// the nodes that rows up to its threshold and the others go to. `None` if a node is reached twice, or isn't there.
pub fn tree_of(
    nodes: usize,
    node: impl Fn(usize) -> Result<(NodeOfTree, Option<(usize, usize)>)>,
) -> Result<Option<Vec<NodeOfTree>>> {
    let mut reached = vec![false; nodes];
    let mut tree: Vec<NodeOfTree> = Vec::with_capacity(nodes);
    // the nodes to come, each with the split whose `above` it is
    let mut open: Vec<(usize, Option<usize>)> = vec![(0, None)];
    while let Some((at, split)) = open.pop() {
        match reached.get_mut(at) {
            Some(reached) if !*reached => *reached = true,
            _ => return Ok(None),
        }
        if let Some(split) = split {
            let Ok(above) = i32::try_from(tree.len() + 1) else {
                return Ok(None);
            };
            tree[split].above = above;
        }
        let (node, children) = node(at)?;
        if let Some((below, above)) = children {
            open.push((above, Some(tree.len())));
            open.push((below, None));
        }
        tree.push(node);
    }
    Ok(Some(tree))
}

fn texts() -> LogicalType {
    LogicalType::list(LogicalType::VARCHAR)
}

fn model_type() -> LogicalType {
    let integers = || LogicalType::list(LogicalType::INTEGER);
    let tree = LogicalType::struct_type(vec![
        ("input".to_string(), integers()),
        ("threshold".to_string(), inputs_type()),
        ("above".to_string(), integers()),
        ("missing_above".to_string(), LogicalType::list(LogicalType::BOOLEAN)),
        ("value".to_string(), inputs_type()),
        // for splits by category: the categories that go to `above`. Empty until such models can be imported, and here
        // already for saved models to keep their type
        ("sets".to_string(), LogicalType::list(integers())),
    ]);
    LogicalType::struct_type(vec![
        ("source".to_string(), LogicalType::VARCHAR),
        ("inputs".to_string(), texts()),
        ("classes".to_string(), texts()),
        ("link".to_string(), LogicalType::VARCHAR),
        ("start".to_string(), inputs_type()),
        ("trees".to_string(), LogicalType::list(tree)),
    ])
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let overload = |name: &str, arguments, return_type, function| ScalarUdfOverload {
        name: name.to_string(),
        arguments,
        varargs: None,
        return_type,
        special_handling: false,
        volatile: false,
        function,
    };
    let imports = [vec![LogicalType::BLOB], vec![LogicalType::BLOB, texts()]];
    let imports = imports.map(|arguments| overload(IMPORT, arguments, model_type(), Arc::new(Import) as _));
    functions.register_scalar(ScalarUdfSet {
        name: IMPORT.to_string(),
        functions: imports.into(),
    })?;
    for (answer, return_type) in [
        (Answer::Number, LogicalType::DOUBLE),
        (Answer::Class, LogicalType::VARCHAR),
        (
            Answer::Probabilities,
            LogicalType::map(LogicalType::VARCHAR, LogicalType::DOUBLE),
        ),
    ] {
        let arguments = vec![model_type(), inputs_type()];
        functions.register_scalar(ScalarUdfSet {
            name: answer.function().to_string(),
            functions: vec![overload(
                answer.function(),
                arguments,
                return_type,
                Arc::new(Predict { answer }),
            )],
        })?;
    }
    Ok(())
}

/// `import_model(content)` and `import_model(content, classes)`.
struct Import;

impl ScalarUdf for Import {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self))
    }
}

/// The names of the classes of `model`: those of `row` of `given`, or their numbers.
fn class_names(model: &Model, given: Option<(&TextLists, usize)>) -> Result<Vec<Vec<u8>>> {
    let Some((lists, row)) = given else {
        return Ok((0..model.classes).map(|class| class.to_string().into_bytes()).collect());
    };
    if model.classes == 0 {
        return Err(invalid(format!(
            "{IMPORT}: this model predicts a number, so it has no classes to name"
        )));
    }
    let names = lists
        .get(row)
        .ok_or_else(|| invalid(format!("{IMPORT}: the name of a class is NULL")))?;
    if names.len() != model.classes {
        return Err(invalid(format!(
            "{IMPORT}: the model has {} classes, got {} names",
            model.classes,
            names.len()
        )));
    }
    let mut sorted = names.clone();
    sorted.sort_unstable();
    if sorted.windows(2).any(|pair| pair[0] == pair[1]) {
        return Err(invalid(format!("{IMPORT}: two classes have the same name")));
    }
    Ok(names)
}

/// Lists of texts.
struct TextLists {
    entries: UnifiedFormat,
    texts: UnifiedFormat,
}

impl TextLists {
    fn new(lists: &Vector, count: usize) -> Self {
        let mut lists = lists.clone();
        lists.flatten(count);
        Self {
            texts: lists.list_child().to_unified(lists.list_size()),
            entries: lists.to_unified(count),
        }
    }

    fn entry(&self, row: usize) -> Option<ListEntry> {
        let valid = self.entries.is_valid(row);
        valid.then(|| self.entries.data::<ListEntry>()[self.entries.sel.get(row)])
    }

    /// The texts of `row`; `None` if the list or one of them is NULL.
    fn get(&self, row: usize) -> Option<Vec<Vec<u8>>> {
        let entry = self.entry(row)?;
        let places = entry.offset as usize..(entry.offset + entry.length) as usize;
        places
            .map(|at| self.texts.is_valid(at).then(|| self.texts.str_at(at).to_vec()))
            .collect()
    }
}

fn set_texts<T: AsRef<[u8]>>(lists: &mut Vector, row: usize, texts: &[T]) {
    let from = add_list(lists, row, texts.len());
    for (at, text) in texts.iter().enumerate() {
        lists.list_child_mut().set_str(from + at, text.as_ref());
    }
}

impl ScalarUdfExecutor for Import {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let count = arguments.len();
        let contents = arguments.column(0).to_unified(count);
        let names = (arguments.column_count() > 1).then(|| TextLists::new(arguments.column(1), count));
        *result = Vector::new(model_type(), count.max(1));
        for row in 0..count {
            let named = names.as_ref().is_none_or(|names| names.entries.is_valid(row));
            if !contents.is_valid(row) || !named {
                result.set_null(row, true);
                continue;
            }
            let model = import(contents.str_at(row))?;
            let classes = class_names(&model, names.as_ref().map(|names| (names, row)))?;
            write(&model, &classes, result, row)?;
        }
        Ok(())
    }
}

/// The model in a file, by what its first bytes look like.
fn import(content: &[u8]) -> Result<Model> {
    match content.first() {
        Some(b'{') => xgboost::import(content),
        _ if content.starts_with(lightgbm::START) => lightgbm::import(content),
        _ => Err(invalid(format!(
            "{IMPORT}: this is not a model that XGBoost saved as JSON or UBJSON, with save_model('model.json') or \
             save_model('model.ubj'), or LightGBM as text, with save_model('model.txt')"
        ))),
    }
}

fn write(model: &Model, names: &[Vec<u8>], result: &mut Vector, row: usize) -> Result<()> {
    let other = || Error::new(ErrorKind::Internal, "a model or a tree has other fields");
    let [source, inputs, classes, link, start, trees] = result.struct_children_mut() else {
        return Err(other());
    };
    source.set_str(row, model.source.as_bytes());
    set_texts(inputs, row, &model.inputs);
    set_texts(classes, row, names);
    link.set_str(row, model.link.name().as_bytes());
    set_list(start, row, &model.start);
    let from = add_list(trees, row, model.trees.len());
    let [input, threshold, above, missing_above, value, sets] = trees.list_child_mut().struct_children_mut() else {
        return Err(other());
    };
    for (at, tree) in model.trees.iter().enumerate() {
        let at = from + at;
        let doubles = |of: fn(&NodeOfTree) -> f64| tree.iter().map(of).collect::<Vec<f64>>();
        let integers = |of: fn(&NodeOfTree) -> i32| tree.iter().map(of).collect::<Vec<i32>>();
        set_integers(input, at, &integers(|node| node.input));
        set_list(threshold, at, &doubles(|node| node.threshold));
        set_integers(above, at, &integers(|node| node.above));
        let first = add_list(missing_above, at, tree.len());
        let flags = &mut missing_above.list_child_mut().data_mut::<bool>()[first..first + tree.len()];
        for (flag, node) in flags.iter_mut().zip(tree) {
            *flag = node.missing_above;
        }
        set_list(value, at, &doubles(|node| node.value));
        add_list(sets, at, 0);
    }
    Ok(())
}

/// What a function gives for a row.
#[derive(Clone, Copy, PartialEq)]
enum Answer {
    /// the number, or how likely the second of two classes is
    Number,
    Class,
    Probabilities,
}

impl Answer {
    fn function(self) -> &'static str {
        match self {
            Self::Number => "predict",
            Self::Class => "predict_class",
            Self::Probabilities => "predict_proba",
        }
    }
}

struct Predict {
    answer: Answer,
}

impl ScalarUdf for Predict {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self { answer: self.answer }))
    }
}

/// The trees of the models of a chunk.
struct Trees {
    input: Field,
    threshold: Field,
    above: Field,
    missing_above: Field,
    value: Field,
}

impl Trees {
    fn new(trees: &Vector, count: usize) -> Option<Self> {
        let mut trees = trees.clone();
        trees.flatten(count);
        let [input, threshold, above, missing_above, value, _] = trees.struct_children() else {
            return None;
        };
        let [input, threshold, above, missing_above, value] =
            [input, threshold, above, missing_above, value].map(|field| Field::flat(field, count));
        Some(Self {
            input,
            threshold,
            above,
            missing_above,
            value,
        })
    }

    /// Adds what `tree` gives for each row of `inputs`, `width` numbers a row with NaN for a missing one, to every `outputs`th
    /// of `scores`. `None` if this is not a tree that an import can give.
    fn add(&self, tree: usize, inputs: &[f64], width: usize, scores: &mut [f64], outputs: usize) -> Option<()> {
        let input = &self.input.values.data::<i32>()[self.input.range(tree)?];
        let nodes = input.len();
        let threshold = self.threshold.values.data::<f64>().get(self.threshold.range(tree)?)?;
        let above = self.above.values.data::<i32>().get(self.above.range(tree)?)?;
        let missing_above = self
            .missing_above
            .values
            .data::<bool>()
            .get(self.missing_above.range(tree)?)?;
        let value = self.value.values.data::<f64>().get(self.value.range(tree)?)?;
        if [threshold.len(), above.len(), missing_above.len(), value.len()] != [nodes; 4] {
            return None;
        }
        for (inputs, score) in inputs.chunks_exact(width).zip(scores.iter_mut().step_by(outputs)) {
            let mut node = 0;
            loop {
                let of = *input.get(node)?;
                if of == 0 {
                    break;
                }
                // (one below 0 is a split by category, which there is none of yet)
                let x = *inputs.get(usize::try_from(of).ok()? - 1)?;
                let goes_above = match x.is_nan() {
                    true => missing_above[node],
                    false => x > threshold[node],
                };
                node = match goes_above {
                    false => node + 1,
                    // (always further on, so this ends)
                    true => usize::try_from(above[node])
                        .ok()?
                        .checked_sub(1)
                        .filter(|next| *next > node)?,
                };
            }
            *score += value[node];
        }
        Some(())
    }
}

/// Where the parts of a model are, by which rows with the same model are found: its trees, start, classes and inputs.
type Place = ([(u64, u64); 4], Link);

/// What the scores of a model are for.
struct Outputs {
    link: Link,
    /// how many scores a row has
    outputs: usize,
    /// where the names of the classes are, and how many there are
    first_class: usize,
    classes: usize,
}

impl Predict {
    /// The answers for the rows of a model from their scores.
    fn answer(
        &self,
        group: &[Taken],
        scores: &[f64],
        of: &Outputs,
        labels: &UnifiedFormat,
        maps: &mut Vec<(usize, f64)>,
        result: &mut Vector,
    ) {
        let Outputs {
            link,
            outputs,
            first_class,
            classes,
        } = *of;
        let mut likely = vec![1.0; if link == Link::Sigmoid { 2 } else { outputs }];
        for (taken, scores) in group.iter().zip(scores.chunks_exact(outputs)) {
            if matches!(link, Link::Sigmoid | Link::Softmax) && likely.len() > 1 {
                probabilities(scores, &mut likely);
            }
            match self.answer {
                Answer::Number => {
                    result.data_mut::<f64>()[taken.row] = match link {
                        Link::Identity => scores[0],
                        Link::Exp if scores[0] > 0.0 => 1.0 / exp_of_negative(-scores[0]),
                        Link::Exp => exp_of_negative(scores[0]),
                        Link::Sigmoid | Link::Softmax => likely[likely.len() - 1],
                    };
                }
                Answer::Class => {
                    let best =
                        (0..classes).fold(0, |best, class| if likely[class] > likely[best] { class } else { best });
                    Label::read(labels, &LogicalType::VARCHAR, first_class + best).write(result, taken.row);
                }
                Answer::Probabilities => {
                    result.data_mut::<ListEntry>()[taken.row] = ListEntry::new(maps.len() as u64, classes as u64);
                    maps.extend(
                        likely
                            .iter()
                            .enumerate()
                            .map(|(class, likely)| (first_class + class, *likely)),
                    );
                }
            }
        }
    }

    /// An error if a model of so many classes has no such answer.
    fn check(&self, classes: usize) -> Result<()> {
        match (self.answer, classes) {
            (Answer::Number, 3..) => Err(invalid(format!(
                "predict: the model tells {classes} classes apart; use predict_class or predict_proba"
            ))),
            (Answer::Class | Answer::Probabilities, 0) => Err(invalid(format!(
                "{}: the model predicts a number; use predict",
                self.answer.function()
            ))),
            _ => Ok(()),
        }
    }
}

impl ScalarUdfExecutor for Predict {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let name = self.answer.function();
        let not_a_model = || invalid(format!("{name}: this is not a model of {IMPORT}"));
        let count = arguments.len();
        let mut models = arguments.column(0).clone();
        models.flatten(count);
        let [_, inputs, classes, links, start, trees] = models.struct_children() else {
            return Err(Error::new(ErrorKind::Internal, "a model has six fields"));
        };
        let (names, classes) = (TextLists::new(inputs, count), TextLists::new(classes, count));
        let (links, start) = (links.to_unified(count), Lists::new(start, count));
        let mut trees = trees.clone();
        trees.flatten(count);
        let all = Trees::new(trees.list_child(), trees.list_size()).ok_or_else(not_a_model)?;
        let trees = trees.to_unified(count);
        let x = Lists::new(arguments.column(1), count);
        *result = Vector::new(result.logical_type().clone(), count.max(1));

        // the rows of each model
        let place = |row: usize| -> Option<Place> {
            let of = |entry: ListEntry| (entry.offset, entry.length);
            let start = start.range(row)?;
            let link = links.is_valid(row).then(|| links.str_at(row))?;
            let link = Link::ALL.into_iter().find(|known| known.name().as_bytes() == link)?;
            let trees = trees
                .is_valid(row)
                .then(|| trees.data::<ListEntry>()[trees.sel.get(row)])?;
            Some((
                [
                    of(trees),
                    (start.start as u64, start.len() as u64),
                    of(classes.entry(row)?),
                    of(names.entry(row)?),
                ],
                link,
            ))
        };
        let mut places: HashMap<Place, usize> = HashMap::new();
        let mut found: Vec<Place> = Vec::new();
        let mut taken = Vec::with_capacity(count);
        for row in 0..count {
            // (a NULL in the list is a missing input)
            let (true, Some(values)) = (models.validity().is_valid(row), x.entry(row)) else {
                result.set_null(row, true);
                continue;
            };
            let place = place(row).ok_or_else(not_a_model)?;
            let of = match found.last() {
                Some(last) if *last == place => found.len() - 1,
                _ => *places.entry(place).or_insert_with(|| {
                    found.push(place);
                    found.len() - 1
                }),
            };
            taken.push(Taken { of, row, values });
        }

        let (mut values, mut scores) = (Vec::new(), Vec::new());
        let mut maps: Vec<(usize, f64)> = Vec::new();
        for group in by_state(&mut taken) {
            let ([trees, start_at, classes_at, inputs], link) = found[group[0].of];
            let [width, outputs, count] = [inputs.1, start_at.1, classes_at.1].map(|length| length as usize);
            let fits = match link {
                Link::Identity | Link::Exp => outputs == 1 && count == 0,
                Link::Sigmoid => outputs == 1 && (count == 0 || count == 2),
                Link::Softmax => outputs > 0 && count == outputs,
            };
            let first_class = classes_at.0 as usize;
            let named = (first_class..first_class + count).all(|class| classes.texts.is_valid(class));
            if !fits || !named || width == 0 || trees.1 % outputs as u64 != 0 {
                return Err(not_a_model());
            }
            self.check(count)?;
            values.clear();
            for taken in group {
                if taken.values.len() != width {
                    return Err(invalid(format!(
                        "{name}: the model has {width} inputs, got {}",
                        taken.values.len()
                    )));
                }
                for (input, at) in taken.values.clone().enumerate() {
                    let value = x.double(at).unwrap_or(f64::NAN);
                    if value.is_infinite() {
                        return Err(invalid(format!("{name}: input {} is {value}", input + 1)));
                    }
                    values.push(value);
                }
            }
            let start_at = start_at.0 as usize..start_at.0 as usize + outputs;
            let first: Vec<f64> = start_at.map(|at| start.value(at)).collect();
            scores.clear();
            group.iter().for_each(|_| scores.extend_from_slice(&first));
            for (at, tree) in (trees.0..trees.0 + trees.1).enumerate() {
                let scores = &mut scores[at % outputs..];
                all.add(tree as usize, &values, width, scores, outputs)
                    .ok_or_else(not_a_model)?;
            }
            let labels = &classes.texts;
            let of = Outputs {
                link,
                outputs,
                first_class,
                classes: count,
            };
            self.answer(group, &scores, &of, labels, &mut maps, result);
        }
        if self.answer == Answer::Probabilities {
            write_maps(result, &classes.texts, &LogicalType::VARCHAR, &maps)?;
        }
        Ok(())
    }
}
