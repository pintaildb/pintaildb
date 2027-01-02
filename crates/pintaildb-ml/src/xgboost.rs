//! Models that XGBoost saved, as JSON or UBJSON.

use pintaildb_common::Result;

use crate::document::{Node, read};
use crate::imported::{Link, MAX_CLASSES, MAX_TREES, Model, NodeOfTree, tree_of};
use crate::moments::MAX_INPUTS;
use crate::rows::invalid;

/// What a tree has for each node that no prediction needs.
const NOT_NEEDED: [&str; 4] = ["base_weights", "loss_changes", "parents", "sum_hessian"];

fn cannot(what: impl std::fmt::Display) -> pintaildb_common::Error {
    invalid(format!("import_model: XGBoost models with {what} are not supported"))
}

fn damaged(what: &str) -> pintaildb_common::Error {
    invalid(format!("import_model: this is not a model that XGBoost saved: {what}"))
}

/// An error if `node` has a field that is not one of `known`: it may change what the model predicts. (XGBoost 3.4 saves a `dart`
/// booster as a `gbtree` with the weights of its trees in one more field.)
fn only(node: &Node, known: &[&str]) -> Result<()> {
    let Node::Object(fields) = node else {
        return Err(damaged("a part of it has no fields"));
    };
    match fields.iter().find(|(name, _)| !known.contains(&name.as_str())) {
        Some((name, _)) if name == "weight_drop" => Err(cannot("weights of trees (the booster 'dart')")),
        Some((name, _)) => Err(cannot(format!("the field '{name}'"))),
        None => Ok(()),
    }
}

/// What the scores of an objective mean.
struct Objective {
    link: Link,
    classes: bool,
}

fn objective(name: &str) -> Result<Objective> {
    let (link, classes) = match name {
        "reg:squarederror"
        | "reg:linear"
        | "reg:squaredlogerror"
        | "reg:pseudohubererror"
        | "reg:absoluteerror"
        | "rank:pairwise"
        | "rank:ndcg"
        | "rank:map"
        | "binary:logitraw" => (Link::Identity, false),
        "count:poisson" | "reg:gamma" | "reg:tweedie" => (Link::Exp, false),
        "reg:logistic" => (Link::Sigmoid, false),
        "binary:logistic" => (Link::Sigmoid, true),
        "multi:softprob" | "multi:softmax" => (Link::Softmax, true),
        _ => return Err(cannot(format!("the objective '{name}'"))),
    };
    Ok(Objective { link, classes })
}

/// The model in a file of XGBoost.
pub fn import(content: &[u8]) -> Result<Model> {
    let document = read(content, &NOT_NEEDED)?;
    if document.get("tree_info").is_some() {
        return Err(invalid(
            "import_model: this is what 'dump_model' of LightGBM gives; save the model with save_model('model.txt')"
                .to_string(),
        ));
    }
    let learner = document.get("learner").ok_or_else(|| damaged("it has no 'learner'"))?;
    let booster = learner
        .get("gradient_booster")
        .ok_or_else(|| damaged("it has no 'gradient_booster'"))?;
    match booster.get("name").and_then(Node::text) {
        Some("gbtree") => {}
        Some(name) => return Err(cannot(format!("the booster '{name}'"))),
        None => return Err(damaged("its booster has no name")),
    }
    only(booster, &["name", "model"])?;
    only(
        learner,
        &[
            "attributes",
            "feature_names",
            "feature_types",
            "gradient_booster",
            "learner_model_param",
            "objective",
        ],
    )?;
    let parameters = learner
        .get("learner_model_param")
        .ok_or_else(|| damaged("it has no 'learner_model_param'"))?;
    let whole = |of: &Node, name: &str, default: usize| -> Result<usize> {
        let Some(value) = of.get(name) else {
            return Ok(default);
        };
        let value = value
            .number()
            .filter(|value| (0.0..1e9).contains(value) && value.fract() == 0.0);
        value
            .map(|value| value as usize)
            .ok_or_else(|| damaged(&format!("its '{name}' is not a whole number")))
    };
    if whole(parameters, "num_target", 1)? > 1 {
        return Err(cannot("several numbers to predict"));
    }
    let name = learner.get("objective").and_then(|objective| objective.get("name"));
    let name = name
        .and_then(Node::text)
        .ok_or_else(|| damaged("it has no objective"))?;
    let Objective { link, classes } = objective(name)?;
    let outputs = match link {
        Link::Softmax => whole(parameters, "num_class", 0)?,
        _ => 1,
    };
    if outputs == 0 || outputs > MAX_CLASSES {
        return Err(damaged(&format!("it has {outputs} classes")));
    }
    let inputs = whole(parameters, "num_feature", 0)?;
    if inputs == 0 || inputs > MAX_INPUTS {
        return Err(invalid(format!(
            "import_model: a model can have {MAX_INPUTS} inputs at most, got {inputs}"
        )));
    }

    let model = booster.get("model").ok_or_else(|| damaged("it has no trees"))?;
    only(
        model,
        &["cats", "gbtree_model_param", "iteration_indptr", "tree_info", "trees"],
    )?;
    let trees = model
        .get("trees")
        .and_then(Node::list)
        .ok_or_else(|| damaged("it has no trees"))?;
    let in_a_leaf = |tree: &Node| tree.get("tree_param")?.get("size_leaf_vector")?.number();
    if trees.iter().filter_map(in_a_leaf).any(|numbers| numbers > 1.0) {
        return Err(cannot("several numbers in a leaf"));
    }
    let output_of = model.get("tree_info").and_then(Node::numbers);
    let output_of = output_of
        .filter(|output_of| output_of.len() == trees.len())
        .ok_or_else(|| damaged("its 'tree_info' does not fit its trees"))?;
    if trees.len() > MAX_TREES {
        return Err(cannot(format!("more than {MAX_TREES} trees")));
    }
    // how many trees a round adds, and the rounds to use: up to the best one, if training stopped early
    let parallel = match model.get("gbtree_model_param") {
        Some(parameters) => whole(parameters, "num_parallel_tree", 1)?.max(1),
        None => 1,
    };
    let a_round = outputs * parallel;
    let rounds = trees.len() / a_round;
    let best = match learner.get("attributes") {
        Some(attributes) => whole(attributes, "best_iteration", usize::MAX)?,
        None => usize::MAX,
    };
    let used = best.saturating_add(1).min(rounds);
    if trees.len() % a_round != 0 {
        return Err(damaged("its last round is not complete"));
    }

    // the trees of each output, to be put in turns
    let mut by_output: Vec<Vec<usize>> = vec![Vec::new(); outputs];
    for (tree, output) in output_of.iter().enumerate().take(used * a_round) {
        let output = by_output.get_mut(*output as usize).filter(|_| *output >= 0.0);
        output
            .ok_or_else(|| damaged("a tree is for a class that it doesn't have"))?
            .push(tree);
    }
    let each = used * parallel;
    if by_output.iter().any(|trees| trees.len() != each) {
        return Err(damaged("its classes have different numbers of trees"));
    }
    let mut converted = Vec::with_capacity(used * a_round);
    for at in 0..each {
        for of in &by_output {
            converted.push(tree(&trees[of[at]], inputs)?);
        }
    }

    let version = document.get("version").and_then(Node::numbers).unwrap_or_default();
    let version: Vec<String> = version.iter().map(f64::to_string).collect();
    let stopped = match used < rounds {
        true => format!("{used} of {rounds} rounds"),
        false => format!("{rounds} rounds"),
    };
    Ok(Model {
        source: format!("XGBoost {}, {name}, {stopped}", version.join(".")),
        inputs: names(learner, inputs)?,
        classes: match (classes, link) {
            (false, _) => 0,
            (true, Link::Softmax) => outputs,
            (true, _) => 2,
        },
        link,
        start: start(parameters, link, outputs)?,
        trees: converted,
    })
}

/// The names of the inputs, or those that XGBoost gives to inputs without one.
fn names(learner: &Node, inputs: usize) -> Result<Vec<String>> {
    let names = learner.get("feature_names").and_then(Node::list).unwrap_or_default();
    if names.is_empty() {
        return Ok((0..inputs).map(|input| format!("f{input}")).collect());
    }
    let names: Option<Vec<String>> = names.iter().map(|name| name.text().map(str::to_string)).collect();
    names
        .filter(|names| names.len() == inputs)
        .ok_or_else(|| damaged("the names of its inputs do not fit their number"))
}

/// The scores before the first tree. The file has what they give as an answer, except where that would be several
/// probabilities: one number, or since version 3.1 a list of them.
fn start(parameters: &Node, link: Link, outputs: usize) -> Result<Vec<f64>> {
    let text = parameters.get("base_score").and_then(Node::text).unwrap_or("0.5");
    let values: Option<Vec<f64>> = text
        .trim_matches(['[', ']'])
        .split(',')
        .map(|value| value.trim().parse::<f32>().ok().map(f64::from))
        .collect();
    let mut values = values.ok_or_else(|| damaged("its 'base_score' can't be read"))?;
    for value in &mut values {
        *value = match link {
            Link::Identity | Link::Softmax => *value,
            Link::Exp => value.ln(),
            Link::Sigmoid => (*value / (1.0 - *value)).ln(),
        };
    }
    if values.len() == 1 {
        values.resize(outputs, values[0]);
    }
    match values.len() == outputs && values.iter().all(|value| value.is_finite()) {
        true => Ok(values),
        false => Err(damaged("its 'base_score' does not fit its objective")),
    }
}

/// A tree of a file as one of ours.
fn tree(tree: &Node, inputs: usize) -> Result<Vec<NodeOfTree>> {
    let field = |name: &str| {
        let values = tree.get(name).and_then(Node::numbers);
        values.ok_or_else(|| damaged(&format!("a tree has no '{name}'")))
    };
    let conditions = field("split_conditions")?;
    let [left, right, input, default_left] =
        ["left_children", "right_children", "split_indices", "default_left"].map(field);
    let (left, right, input, default_left) = (left?, right?, input?, default_left?);
    let nodes = conditions.len();
    if nodes == 0
        || [left, right, input, default_left]
            .iter()
            .any(|field| field.len() != nodes)
    {
        return Err(damaged("the fields of a tree have different lengths"));
    }
    if tree
        .get("split_type")
        .and_then(Node::numbers)
        .is_some_and(|types| types.iter().any(|ty| *ty != 0.0))
    {
        return Err(cannot("splits by category"));
    }
    let nodes_of = |node: usize| -> Result<(NodeOfTree, Option<(usize, usize)>)> {
        let condition = conditions[node] as f32;
        if !condition.is_finite() {
            return Err(damaged("a tree has a number that is not finite"));
        }
        if left[node] < 0.0 {
            return Ok((NodeOfTree::leaf(f64::from(condition)), None));
        }
        if !(0.0..inputs as f64).contains(&input[node]) {
            return Err(damaged("a tree looks at an input that it doesn't have"));
        }
        let split = NodeOfTree {
            input: input[node] as i32 + 1,
            threshold: last_below(condition),
            above: 0,
            missing_above: default_left[node] == 0.0,
            value: 0.0,
        };
        // (one below 0 becomes 0, the root, which is an error as it was reached before)
        Ok((split, Some((left[node] as usize, right[node] as usize))))
    };
    tree_of(nodes, nodes_of)?.ok_or_else(|| damaged("the nodes of a tree are not a tree"))
}

/// The largest DOUBLE that is below `condition` once it is rounded to 32 bits, as XGBoost rounds inputs before it compares
/// them: `x <= last_below(c)` is `(x as f32) < c`.
fn last_below(condition: f32) -> f64 {
    let middle = (f64::from(condition.next_down()) + f64::from(condition)) / 2.0;
    match (middle as f32) < condition {
        true => middle,
        false => middle.next_down(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_threshold_for_doubles_is_that_of_32_bits() {
        let mut conditions = vec![
            0.0,
            -0.0,
            1.0,
            -1.0,
            0.1,
            f32::MIN_POSITIVE,
            f32::from_bits(1),
            -f32::from_bits(1),
        ];
        conditions.extend([f32::MAX, 16777216.0, 16777218.0]);
        let mut bits = 1u32;
        for _ in 0..100_000 {
            bits = bits.wrapping_mul(1664525).wrapping_add(1013904223);
            conditions.push(f32::from_bits(bits));
        }
        for condition in conditions
            .into_iter()
            .filter(|value| value.is_finite() && *value > f32::MIN)
        {
            let last = last_below(condition);
            assert!((last as f32) < condition, "{condition:e}");
            assert!((last.next_up() as f32) >= condition, "{condition:e}");
        }
    }
}
