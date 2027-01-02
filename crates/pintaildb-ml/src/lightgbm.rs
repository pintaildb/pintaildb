//! Models that LightGBM saved as text.
//!
//! The text has no official description. What is here follows LightGBM's own reader and was compared over its versions 2.1 to 4.7,
//! which write the formats `v2` to `v4`: a head of lines `key=value`, the trees with a list for each of their fields, and then
//! what no prediction needs. Inputs are DOUBLEs and go to the left if `x <= threshold`, as in our trees.

use pintaildb_common::{Error, Result};

use crate::imported::{Link, MAX_CLASSES, MAX_TREES, Model, NodeOfTree, tree_of};
use crate::moments::MAX_INPUTS;
use crate::rows::invalid;

/// What a file starts with.
pub const START: &[u8] = b"tree";
/// The formats that are known.
const VERSIONS: [&str; 3] = ["v2", "v3", "v4"];
const HEAD: [&str; 11] = [
    "version",
    "num_class",
    "num_tree_per_iteration",
    "label_index",
    "max_feature_idx",
    "objective",
    "average_output",
    "feature_names",
    "monotone_constraints",
    "feature_infos",
    "tree_sizes",
];
const TREE: [&str; 18] = [
    "num_leaves",
    "num_cat",
    "split_feature",
    "split_gain",
    "threshold",
    "decision_type",
    "left_child",
    "right_child",
    "leaf_value",
    "leaf_weight",
    "leaf_count",
    "internal_value",
    "internal_weight",
    "internal_count",
    "cat_boundaries",
    "cat_threshold",
    "is_linear",
    "shrinkage",
];

fn cannot(what: impl std::fmt::Display) -> Error {
    invalid(format!("import_model: LightGBM models with {what} are not supported"))
}

fn damaged(what: impl std::fmt::Display) -> Error {
    invalid(format!(
        "import_model: this is not a model that LightGBM saved as text: {what}"
    ))
}

/// Lines `key=value`, or only `key`.
struct Fields<'a> {
    known: &'static [&'static str],
    values: Vec<(&'a str, &'a str)>,
}

impl<'a> Fields<'a> {
    fn new(known: &'static [&'static str]) -> Self {
        Self {
            known,
            values: Vec::new(),
        }
    }

    /// An error if the field is not a known one: it may change what the model predicts.
    fn add(&mut self, line: &'a str) -> Result<()> {
        let (key, value) = line.split_once('=').unwrap_or((line, ""));
        if key == "leaf_const" {
            return Err(cannot("linear trees"));
        }
        if !self.known.contains(&key) {
            let start: String = key.chars().take(40).collect();
            return Err(cannot(format!("the field '{start}'")));
        }
        if self.get(key).is_some() {
            return Err(damaged(format!("it has '{key}' twice")));
        }
        self.values.push((key, value));
        Ok(())
    }

    fn get(&self, key: &str) -> Option<&'a str> {
        let field = self.values.iter().find(|(name, _)| *name == key);
        field.map(|(_, value)| *value)
    }

    fn whole(&self, key: &str) -> Result<usize> {
        let value = self.get(key).and_then(|value| value.trim().parse().ok());
        value.ok_or_else(|| damaged(format!("its '{key}' is not a whole number")))
    }

    fn list<T: std::str::FromStr>(&self, key: &str, length: usize) -> Result<Vec<T>> {
        let values = self.get(key).ok_or_else(|| damaged(format!("a tree has no '{key}'")))?;
        let values: Option<Vec<T>> = values
            .split_ascii_whitespace()
            .map(|value| value.parse().ok())
            .collect();
        values
            .filter(|values| values.len() == length)
            .ok_or_else(|| damaged(format!("the '{key}' of a tree does not fit its leaves")))
    }
}

/// What the scores of an objective mean.
struct Objective {
    link: Link,
    classes: usize,
    /// what the scores are multiplied with before the link
    factor: f64,
}

/// The objective in `text`, its name and then `key:value`s, of a model with so many `outputs`.
fn objective(text: Option<&str>, outputs: usize) -> Result<Objective> {
    let mut words = text.unwrap_or("custom").split_ascii_whitespace();
    let name = words.next().unwrap_or("custom");
    let mut factor = 1.0;
    let (link, classes) = match name {
        // (without an objective, LightGBM gives the score)
        "custom" | "regression" | "regression_l1" | "huber" | "fair" | "quantile" | "mape" | "lambdarank"
        | "rank_xendcg" => (Link::Identity, 0),
        "poisson" | "gamma" | "tweedie" => (Link::Exp, 0),
        "cross_entropy" | "xentropy" => (Link::Sigmoid, 0),
        "binary" => (Link::Sigmoid, 2),
        "multiclass" => (Link::Softmax, outputs),
        _ => return Err(cannot(format!("the objective '{name}'"))),
    };
    for word in words {
        match (name, word.split_once(':')) {
            ("binary", Some(("sigmoid", value))) => {
                let value = value.parse::<f64>().ok();
                let value = value.filter(|value| value.is_finite() && *value > 0.0);
                factor = value.ok_or_else(|| damaged("its 'sigmoid' is not a number above 0"))?;
            }
            ("multiclass", Some(("num_class", value))) if value.parse::<usize>().ok() == Some(outputs) => {}
            _ => return Err(cannot(format!("the objective '{name} {word}'"))),
        }
    }
    if link != Link::Softmax && outputs != 1 {
        return Err(cannot(format!("several numbers to predict (the objective '{name}')")));
    }
    Ok(Objective { link, classes, factor })
}

/// The model in a file of LightGBM.
pub fn import(content: &[u8]) -> Result<Model> {
    let text = std::str::from_utf8(content).map_err(|_| damaged("it is not UTF-8"))?;
    let mut lines = text.lines();
    if lines.next() != Some("tree") {
        return Err(damaged("its first line is not 'tree'"));
    }
    let mut head = Fields::new(&HEAD);
    let mut trees: Vec<Fields<'_>> = Vec::new();
    for line in lines {
        match line {
            "" => {}
            // (version 2.1 has no line for the end, but goes on with this)
            "end of trees" | "feature importances:" => break,
            _ if line.starts_with("Tree=") => {
                if trees.len() == MAX_TREES {
                    return Err(cannot(format!("more than {MAX_TREES} trees")));
                }
                trees.push(Fields::new(&TREE));
            }
            _ => trees.last_mut().unwrap_or(&mut head).add(line)?,
        }
    }

    let version = head.get("version").ok_or_else(|| damaged("it has no 'version'"))?;
    if !VERSIONS.contains(&version) {
        return Err(cannot(format!("the format '{version}'")));
    }
    let outputs = head.whole("num_tree_per_iteration")?;
    if outputs == 0 || outputs > MAX_CLASSES || head.whole("num_class")? != outputs {
        return Err(damaged(format!("it has {outputs} trees a round")));
    }
    let Objective { link, classes, factor } = objective(head.get("objective"), outputs)?;
    let inputs = head.whole("max_feature_idx")?.saturating_add(1);
    if inputs > MAX_INPUTS {
        return Err(invalid(format!(
            "import_model: a model can have {MAX_INPUTS} inputs at most, got {inputs}"
        )));
    }
    let names = head.get("feature_names").unwrap_or_default();
    let names: Vec<String> = names.split_ascii_whitespace().map(str::to_string).collect();
    if names.len() != inputs {
        return Err(damaged("the names of its inputs do not fit their number"));
    }
    // a file that was cut lacks trees, or the list of their sizes as well
    let sizes = head
        .get("tree_sizes")
        .ok_or_else(|| damaged("it has no 'tree_sizes'"))?;
    if sizes.split_ascii_whitespace().count() != trees.len() {
        return Err(damaged("it doesn't have all of its trees"));
    }
    if trees.is_empty() {
        return Err(damaged("it has no trees"));
    }
    if !trees.len().is_multiple_of(outputs) {
        return Err(damaged("its last round is not complete"));
    }
    let rounds = trees.len() / outputs;
    // a random forest gives the mean of its rounds
    let factor = match head.get("average_output") {
        Some(_) => factor / rounds as f64,
        None => factor,
    };
    let trees: Result<Vec<_>> = trees.iter().map(|fields| tree(fields, inputs, factor)).collect();
    let name = head
        .get("objective")
        .and_then(|objective| objective.split_ascii_whitespace().next());
    Ok(Model {
        source: format!("LightGBM {version}, {}, {rounds} rounds", name.unwrap_or("custom")),
        inputs: names,
        classes,
        link,
        // (the first trees have what other libraries start with)
        start: vec![0.0; outputs],
        trees: trees?,
    })
}

/// A tree of a file as one of ours, its leaves times `factor`.
fn tree(fields: &Fields<'_>, inputs: usize, factor: f64) -> Result<Vec<NodeOfTree>> {
    if fields.get("is_linear").is_some_and(|linear| linear.trim() != "0") {
        return Err(cannot("linear trees"));
    }
    // (the last field. Its value is in the leaves already)
    let last = fields
        .get("shrinkage")
        .and_then(|value| value.trim().parse::<f64>().ok());
    if last.is_none() {
        return Err(damaged("a tree is not complete"));
    }
    if fields.whole("num_cat")? != 0 {
        return Err(cannot("splits by category"));
    }
    let values = fields.get("leaf_value").unwrap_or_default();
    let leaves = values.split_ascii_whitespace().count();
    if leaves == 0 || fields.whole("num_leaves")? != leaves {
        return Err(damaged("the leaves of a tree do not fit their number"));
    }
    let values: Vec<f64> = fields.list("leaf_value", leaves)?;
    let leaf = |at: usize| -> Result<NodeOfTree> {
        let value = values.get(at).map(|value| value * factor);
        let value = value.ok_or_else(|| damaged("a tree has a leaf that is not there"))?;
        match value.is_finite() {
            true => Ok(NodeOfTree::leaf(value)),
            false => Err(damaged("a tree has a number that is not finite")),
        }
    };
    let splits = leaves - 1;
    if splits == 0 {
        return Ok(vec![leaf(0)?]);
    }
    let input: Vec<usize> = fields.list("split_feature", splits)?;
    let thresholds: Vec<f64> = fields.list("threshold", splits)?;
    let decisions: Vec<u8> = fields.list("decision_type", splits)?;
    let left: Vec<i32> = fields.list("left_child", splits)?;
    let right: Vec<i32> = fields.list("right_child", splits)?;
    // the leaves come after the splits: a child below 0 is leaf 0 for -1, 1 for -2, ...
    let child = |child: i32| -> Result<usize> {
        match usize::try_from(child) {
            Ok(split) if split < splits => Ok(split),
            Ok(_) => Err(damaged("a tree has a split that is not there")),
            Err(_) => Ok(splits + !child as usize),
        }
    };
    let node = |at: usize| -> Result<(NodeOfTree, Option<(usize, usize)>)> {
        if at >= splits {
            return Ok((leaf(at - splits)?, None));
        }
        if input[at] >= inputs {
            return Err(damaged("a tree looks at an input that it doesn't have"));
        }
        let threshold = thresholds[at];
        if threshold.is_nan() {
            return Err(damaged("a tree has a threshold that is not a number"));
        }
        let split = NodeOfTree {
            input: input[at] as i32 + 1,
            threshold,
            above: 0,
            missing_above: missing_above(decisions[at], threshold)?,
            value: 0.0,
        };
        Ok((split, Some((child(left[at])?, child(right[at])?))))
    };
    // (the lists have twice as many nodes as there are leaves, less one)
    tree_of(splits + leaves, node)?.ok_or_else(|| damaged("the nodes of a tree are not a tree"))
}

/// Whether a missing input goes to the right at a split with this `decision_type`: one bit for a split by category, one for
/// "missing to the left", and two for what counts as missing.
fn missing_above(decision: u8, threshold: f64) -> Result<bool> {
    let left = decision & 2 != 0;
    match (decision & 1, decision >> 2) {
        (1, _) => Err(cannot("splits by category")),
        // there was none in training: LightGBM takes it for 0
        (_, 0) => Ok(0.0 > threshold),
        (_, 1) => Err(cannot("zeros as missing values ('zero_as_missing')")),
        (_, 2) => Ok(!left),
        _ => Err(damaged(format!("a tree has a split of the type {decision}"))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two inputs, and a tree for each of `trees`.
    fn file(head: &str, trees: &[&str]) -> String {
        let sizes = vec!["9"; trees.len()].join(" ");
        let mut text = format!(
            "tree\nversion=v4\nnum_class=1\nnum_tree_per_iteration=1\nlabel_index=0\nmax_feature_idx=1\n{head}\
             feature_names=a b=c\nfeature_infos=[0:1] none\ntree_sizes={sizes}\n\n"
        );
        for (at, tree) in trees.iter().enumerate() {
            text += &format!("Tree={at}\n{tree}\n\n");
        }
        text + "end of trees\n\nfeature_importances:\na=2\n\nparameters:\n[boosting: gbdt]\nend of parameters\n\npandas_categorical:null\n"
    }

    /// `a <= 1.5` leads to `b <= -2`, with the leaves 1 and 2, and else to the leaf 3.
    fn three_leaves(decisions: &str) -> String {
        format!(
            "num_leaves=3\nnum_cat=0\nsplit_feature=0 1\nsplit_gain=1 1\nthreshold=1.5 -2\ndecision_type={decisions}\n\
             left_child=1 -1\nright_child=-3 -2\nleaf_value=1 2 3\nleaf_weight=1 1 1\nleaf_count=1 1 1\ninternal_value=0 0\n\
             internal_weight=1 1\ninternal_count=3 2\nis_linear=0\nshrinkage=0.1"
        )
    }

    const LEAF: &str = "num_leaves=1\nnum_cat=0\nsplit_feature=\nsplit_gain=\nthreshold=\ndecision_type=\nleft_child=\n\
                        right_child=\nleaf_value=0.25\nleaf_weight=\nleaf_count=\nshrinkage=1";

    fn error(text: &str) -> String {
        match import(text.as_bytes()) {
            Ok(_) => panic!("no error: {text}"),
            Err(error) => error.to_string(),
        }
    }

    #[test]
    fn a_tree_keeps_its_nodes_and_leaves() {
        let model = import(file("objective=regression\n", &[&three_leaves("8 10"), LEAF]).as_bytes()).unwrap();
        assert_eq!(model.source, "LightGBM v4, regression, 2 rounds");
        assert_eq!(model.inputs, ["a", "b=c"]);
        assert_eq!((model.classes, model.link, model.start), (0, Link::Identity, vec![0.0]));
        let split = |input, threshold, above, missing_above| NodeOfTree {
            input,
            threshold,
            above,
            missing_above,
            value: 0.0,
        };
        let expected = [
            split(1, 1.5, 5, true),
            split(2, -2.0, 4, false),
            NodeOfTree::leaf(1.0),
            NodeOfTree::leaf(2.0),
            NodeOfTree::leaf(3.0),
        ];
        assert_eq!(model.trees, [expected.to_vec(), vec![NodeOfTree::leaf(0.25)]]);
    }

    #[test]
    fn without_missing_values_in_training_one_is_zero() {
        // (0 is below 1.5 and above -2, whatever the bit for the side says)
        for decisions in ["0 0", "2 2"] {
            let model = import(file("", &[&three_leaves(decisions)]).as_bytes()).unwrap();
            let above: Vec<bool> = model.trees[0][..2].iter().map(|node| node.missing_above).collect();
            assert_eq!(above, [false, true]);
            assert_eq!(model.source, "LightGBM v4, custom, 1 rounds");
        }
        assert!(!missing_above(0, 0.0).unwrap() && !missing_above(0, -0.0).unwrap());
    }

    #[test]
    fn the_leaves_have_the_factor_and_the_mean_of_a_forest() {
        let leaves = |head: &str| {
            let model = import(file(head, &[LEAF, LEAF]).as_bytes()).unwrap();
            (model.link, model.classes, model.trees[1][0].value)
        };
        assert_eq!(leaves("objective=binary sigmoid:2\n"), (Link::Sigmoid, 2, 0.5));
        assert_eq!(leaves("objective=poisson\naverage_output\n"), (Link::Exp, 0, 0.125));
        assert_eq!(leaves("objective=xentropy\n"), (Link::Sigmoid, 0, 0.25));
    }

    #[test]
    fn several_classes_take_turns() {
        let text = file("objective=multiclass num_class:3\n", &[LEAF; 6])
            .replace("num_class=1", "num_class=3")
            .replace("iteration=1", "iteration=3");
        let model = import(text.as_bytes()).unwrap();
        assert_eq!((model.classes, model.start.len(), model.trees.len()), (3, 3, 6));
        assert_eq!(model.source, "LightGBM v4, multiclass, 2 rounds");
        let other = text.replace("multiclass num_class:3", "regression");
        assert!(error(&other).contains("several numbers to predict"));
        let cut = text.replace("Tree=5", "Tree=4\nnum_leaves=1\n\nTree=5");
        assert!(error(&cut).contains("all of its trees"));
    }

    #[test]
    fn what_would_predict_something_else_is_an_error() {
        let good = file("objective=regression\n", &[&three_leaves("8 8")]);
        assert!(import(good.as_bytes()).is_ok());
        assert!(import(good.replace('\n', "\r\n").as_bytes()).is_ok());
        for (from, to, expected) in [
            (
                "objective=regression",
                "objective=regression sqrt",
                "the objective 'regression sqrt'",
            ),
            (
                "objective=regression",
                "objective=multiclassova",
                "the objective 'multiclassova'",
            ),
            (
                "objective=regression",
                "objective=cross_entropy_lambda",
                "'cross_entropy_lambda'",
            ),
            ("objective=regression", "objective=binary sigmoid:0", "above 0"),
            ("version=v4", "version=v5", "the format 'v5'"),
            ("label_index=0", "label_index=0\nextra=1", "the field 'extra'"),
            ("label_index=0", "label_index=0\nlabel_index=0", "'label_index' twice"),
            ("num_cat=0", "num_cat=1", "splits by category"),
            ("decision_type=8 8", "decision_type=8 9", "splits by category"),
            ("decision_type=8 8", "decision_type=8 4", "zeros as missing values"),
            ("decision_type=8 8", "decision_type=8 12", "a split of the type 12"),
            ("is_linear=0", "is_linear=1\nleaf_const=1 2 3", "linear trees"),
            ("is_linear=0", "is_odd=0", "the field 'is_odd'"),
            ("shrinkage=0.1", "", "a tree is not complete"),
            (
                "split_feature=0 1",
                "split_feature=0 2",
                "an input that it doesn't have",
            ),
            ("threshold=1.5 -2", "threshold=1.5", "the 'threshold' of a tree"),
            ("threshold=1.5 -2", "threshold=1.5 nan", "not a number"),
            ("leaf_value=1 2 3", "leaf_value=1 2", "do not fit their number"),
            ("leaf_value=1 2 3", "leaf_value=1 2 inf", "not finite"),
            ("left_child=1 -1", "left_child=0 -1", "not a tree"),
            ("left_child=1 -1", "left_child=2 -1", "a split that is not there"),
            ("left_child=1 -1", "left_child=1 -4", "not a tree"),
            ("left_child=1 -1", "left_child=1 -2147483648", "not a tree"),
            ("left_child=1 -1", "left_child=1 -2", "not a tree"),
            ("max_feature_idx=1", "max_feature_idx=2", "the names of its inputs"),
            (
                "max_feature_idx=1",
                "max_feature_idx=18446744073709551615",
                "inputs at most",
            ),
            ("num_class=1", "num_class=2", "trees a round"),
        ] {
            let text = good.replacen(from, to, 1);
            assert_ne!(text, good, "{from}");
            let got = error(&text);
            assert!(got.contains(expected), "{to}: {got}");
        }
        // a file that was cut anywhere before the end of its last tree
        let end = good.find("0.1\n\nend of trees").unwrap();
        for length in 0..=end {
            assert!(import(&good.as_bytes()[..length]).is_err(), "{length}");
        }
    }
}
