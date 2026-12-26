//! Gradient boosting: trees grown one after another, each on what those before leave to explain.
//!
//! If the rows fit, they are in memory while the trees grow ([`crate::shards`]). Otherwise they are kept as the trees read them,
//! each with what is left of it, and are written again after each round, so that they can be in files. Either way each row's
//! numbers come from its own values and the trees alone: the model is the same whatever the order of the rows and the number of
//! threads.

use pintaildb_common::Result;
use pintaildb_core::execution::kept_rows::{KeptRows, KeptRowsReader};
use pintaildb_core::execution::temporary::current;
use pintaildb_core::function::ExactSum;

use crate::bins::Bins;
use crate::logistic::exp_of_negative;
use crate::rows::working_memory;
use crate::shards::{self, Shards};
use crate::tree::{self, Binned, Growing, Target, Tree, find, finished, grow_trees, shares, together};

/// How a model is fitted.
#[derive(Clone, Copy)]
pub struct Settings {
    pub rounds: usize,
    /// how much of what a tree says is taken
    pub learning_rate: f64,
    pub max_depth: u32,
    /// the least rows of a leaf
    pub min_rows: u64,
}

pub struct Boosted {
    /// the score of each output before the first tree
    pub start: Vec<f64>,
    /// round by round, one for each output
    pub trees: Vec<Tree>,
    /// for each input, its share of how much all splits help
    pub importance: Vec<f64>,
}

/// How many scores a model of so many classes has, or one of a number: two classes need one, how likely the second is.
pub fn outputs(classes: Option<usize>) -> usize {
    match classes {
        None | Some(..=2) => 1,
        Some(classes) => classes,
    }
}

/// Turns the scores of a row into the probabilities of its classes, of which there are two or more.
pub fn probabilities(scores: &[f64], likely: &mut [f64]) {
    if let [score] = scores {
        // of the class that is less likely, and the other one
        let odds = exp_of_negative(-score.abs());
        let (less, more) = (odds / (1.0 + odds), 1.0 / (1.0 + odds));
        likely.copy_from_slice(&if *score > 0.0 { [less, more] } else { [more, less] });
        return;
    }
    let highest = scores
        .iter()
        .fold(f64::NEG_INFINITY, |highest, score| highest.max(*score));
    for (likely, score) in likely.iter_mut().zip(scores) {
        *likely = exp_of_negative(score - highest);
    }
    let sum: f64 = likely.iter().sum();
    likely.iter_mut().for_each(|likely| *likely /= sum);
}

/// What is left of a row of `class`: for each score 1 or 0, whether it is that of the class, less the probability.
fn rest(scores: &[f64], class: usize, likely: &mut [f64], rest: &mut [f64]) {
    probabilities(scores, likely);
    if let [rest] = rest {
        *rest = if class == 1 { likely[0] } else { -likely[1] };
        return;
    }
    for (at, (rest, likely)) in rest.iter_mut().zip(likely).enumerate() {
        *rest = f64::from(u8::from(at == class)) - *likely;
    }
}

/// The rows of a fit, each with what is left of it.
enum Rows {
    Memory(Shards),
    Kept(Binned),
}

/// Fits a model to rows whose first columns are the inputs; the last is the number to predict, or what `class` turns into the
/// number of one of `classes` classes, of which each has a row.
pub fn boost(
    rows: KeptRowsReader,
    classes: Option<usize>,
    class: impl Fn(f64) -> usize + Sync,
    settings: Settings,
) -> Result<Boosted> {
    fit(rows, classes, class, settings, true)
}

/// [`boost`], and whether the rows may be brought to memory if they fit there.
fn fit(
    rows: KeptRowsReader,
    classes: Option<usize>,
    class: impl Fn(f64) -> usize + Sync,
    settings: Settings,
    memory: bool,
) -> Result<Boosted> {
    let inputs = rows.columns() - 1;
    let count = rows.rows();
    let outputs = outputs(classes);
    let mut model = Boosted {
        start: vec![0.0; outputs],
        trees: Vec::new(),
        importance: vec![0.0; inputs],
    };
    if classes == Some(1) {
        return Ok(model);
    }
    let bins = Bins::choose(&rows, inputs)?;
    // the lowest and highest number that is left of a row, for a model of a number
    let mut ends = (0.0, 0.0);
    match classes {
        None => {
            let (mean, low, high) = mean_and_ends(&rows)?;
            model.start[0] = mean;
            ends = (low - mean, high - mean);
        }
        Some(classes) => start_of_classes(&rows, classes, &class, &mut model.start)?,
    }
    let shards = match memory {
        true => Shards::new(&rows, &bins, settings.max_depth, &model.start, classes.map(|_| &class))?,
        false => None,
    };
    let mut rows = match shards {
        Some(shards) => {
            drop(rows);
            Rows::Memory(shards)
        }
        None => Rows::Kept(binned(rows, &bins, classes, class, &model.start)?),
    };

    let mut held = working_memory(0)?;
    let mut bytes = 0;
    for round in 0..settings.rounds {
        let target = match classes {
            None => Target::number(ends.0, ends.1, count),
            // (each class has its own tree, and together they would go too far: as in scikit-learn)
            Some(2) => Target::rest(1.0, count),
            Some(classes) => Target::rest((classes - 1) as f64 / classes as f64, count),
        };
        let last = round + 1 == settings.rounds;
        let grown;
        (rows, grown, ends) = match rows {
            Rows::Memory(shards) => {
                let settings = shards::Settings {
                    learning_rate: settings.learning_rate,
                    max_depth: settings.max_depth,
                    min_rows: settings.min_rows,
                };
                let (grown, ends) = shards.round(&bins, target, settings)?;
                (Rows::Memory(shards), grown, ends)
            }
            Rows::Kept(binned) => {
                let grown = grow_kept(&binned, &bins, target, outputs, settings)?;
                let (binned, ends) = match last {
                    true => (binned, ends),
                    false => after(binned, &grown, classes)?,
                };
                (Rows::Kept(binned), grown, ends)
            }
        };
        if !grown.iter().any(Growing::has_split) {
            // nor would there be a split in any round after this
            break;
        }
        for tree in &grown {
            let (tree, gains) = finished(tree, 1, inputs);
            for (sum, gain) in model.importance.iter_mut().zip(gains) {
                *sum += gain / target.scale() / target.scale();
            }
            bytes += tree.bytes();
            model.trees.push(tree);
        }
        held.set(bytes, || {
            format!("could not allocate {bytes} bytes for the nodes of trees")
        })?;
    }
    shares(&mut model.importance);
    Ok(model)
}

/// The rows as passes read them.
fn binned(
    rows: KeptRowsReader,
    bins: &[Bins],
    classes: Option<usize>,
    class: impl Fn(f64) -> usize + Sync,
    start: &[f64],
) -> Result<Binned> {
    let outputs = start.len();
    let Some(classes) = classes else {
        let write = |values: &[f64], to: &mut [f64]| {
            for (to, value) in to.iter_mut().zip(values) {
                *to = value - start[0];
            }
        };
        return Binned::with(rows, bins, 1, 1, write, false);
    };
    // what is left for each score, the scores, and the class
    let write = |values: &[f64], to: &mut [f64]| {
        let (mut likely, mut left) = (vec![0.0; classes], vec![0.0; outputs]);
        for (row, value) in values.iter().enumerate() {
            let class = class(*value);
            rest(start, class, &mut likely, &mut left);
            for (at, (left, start)) in left.iter().zip(start).enumerate() {
                to[at * values.len() + row] = *left;
                to[(outputs + at) * values.len() + row] = *start;
            }
            to[2 * outputs * values.len() + row] = class as f64;
        }
    };
    Binned::with(rows, bins, outputs, 2 * outputs + 1, write, false)
}

/// The trees of a round by passes over the rows, with the learning rate in their values.
fn grow_kept(rows: &Binned, bins: &[Bins], target: Target, outputs: usize, settings: Settings) -> Result<Vec<Growing>> {
    let growing = tree::Settings {
        trees: outputs,
        max_depth: settings.max_depth,
        min_rows: settings.min_rows,
        seed: 0,
        draw: false,
        tried: bins.len(),
    };
    let (threads, limit) = (current().threads().max(4) as u64, current().limit());
    // most trees are small, and passes over all rows are the fastest way to grow them
    let few = (rows.reader.rows().saturating_mul(outputs as u64) / (4 * threads)).max(1 << 14);
    let mut grown = grow_trees(rows, bins, target, growing, few, limit)?;
    for tree in &mut grown {
        tree.values
            .iter_mut()
            .for_each(|value| *value *= settings.learning_rate);
    }
    Ok(grown)
}

/// The mean of the last column, and its lowest and highest value.
fn mean_and_ends(rows: &KeptRowsReader) -> Result<(f64, f64, f64)> {
    let start = || (ExactSum::default(), f64::INFINITY, f64::NEG_INFINITY);
    let parts = rows.read(start, |(sum, low, high), block| {
        for value in block.column(rows.columns() - 1) {
            sum.add(*value);
            (*low, *high) = (low.min(*value), high.max(*value));
        }
        Ok(())
    })?;
    let (mut sum, mut low, mut high) = start();
    for part in parts {
        sum.combine(&part.0);
        (low, high) = (low.min(part.1), high.max(part.2));
    }
    Ok((sum.value() / rows.rows() as f64, low, high))
}

/// The scores with which each class is as likely as it is among all rows.
fn start_of_classes(
    rows: &KeptRowsReader,
    classes: usize,
    class: impl Fn(f64) -> usize + Sync,
    start: &mut [f64],
) -> Result<()> {
    let parts = rows.read(
        || vec![0u64; classes],
        |counts, block| {
            for value in block.column(rows.columns() - 1) {
                counts[class(*value)] += 1;
            }
            Ok(())
        },
    )?;
    let count = |class: usize| parts.iter().map(|counts| counts[class]).sum::<u64>() as f64;
    if let [start] = start {
        *start = (count(1) / count(0)).ln();
        return Ok(());
    }
    for (class, start) in start.iter_mut().enumerate() {
        *start = (count(class) / rows.rows() as f64).ln();
    }
    Ok(())
}

/// The rows after the trees of a round, and for a model of a number the lowest and highest that is left.
fn after(rows: Binned, trees: &[Growing], classes: Option<usize>) -> Result<(Binned, (f64, f64))> {
    #[derive(Default)]
    struct Own {
        kept: KeptRows,
        bins: Vec<u8>,
        values: Vec<f64>,
        ends: (f64, f64),
    }
    let parts = rows.reader.read(Own::default, |own, block| {
        rows.unpack(block, &mut own.bins);
        own.values.clear();
        own.values.extend_from_slice(block.values);
        let columns = &mut own.values[rows.first() * block.rows..];
        let leaf = |tree: &Growing, row: usize| tree.values[find(tree, &own.bins, block.rows, row)];
        match classes {
            None => {
                for (row, left) in columns.iter_mut().enumerate() {
                    *left -= leaf(&trees[0], row);
                    own.ends = (own.ends.0.min(*left), own.ends.1.max(*left));
                }
            }
            Some(classes) => {
                let outputs = trees.len();
                let (left_of, others) = columns.split_at_mut(outputs * block.rows);
                let (scores_of, class) = others.split_at_mut(outputs * block.rows);
                let (mut scores, mut left) = (vec![0.0; outputs], vec![0.0; outputs]);
                let mut likely = vec![0.0; classes];
                for (row, class) in class.iter().enumerate() {
                    for (at, (score, tree)) in scores.iter_mut().zip(trees).enumerate() {
                        let kept = &mut scores_of[at * block.rows + row];
                        *kept += leaf(tree, row);
                        *score = *kept;
                    }
                    rest(&scores, *class as usize, &mut likely, &mut left);
                    for (at, left) in left.iter().enumerate() {
                        left_of[at * block.rows + row] = *left;
                    }
                }
            }
        }
        own.kept.add(rows.reader.columns(), &own.values)
    })?;
    let ends = parts.iter().fold((0.0, 0.0), |(low, high): (f64, f64), part| {
        (low.min(part.ends.0), high.max(part.ends.1))
    });
    let reader = together(parts.into_iter().map(|part| part.kept))?;
    Ok((rows.with_rows(reader), ends))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probabilities_of_scores() {
        let mut two = [0.0; 2];
        for (score, expected) in [
            (0.0, 0.5),
            (2.0, 0.880_797_077_977_882_3),
            (-2.0, 0.119_202_922_022_117_56),
            (900.0, 1.0),
            (-900.0, 0.0),
        ] {
            probabilities(&[score], &mut two);
            assert!((two[1] - expected).abs() < 1e-15, "{score}: {two:?}");
            assert!((two[0] + two[1] - 1.0).abs() < 1e-15);
        }
        let mut three = [0.0; 3];
        probabilities(&[1000.0, 1000.0, -1000.0], &mut three);
        assert!((three[0] - 0.5).abs() < 1e-15 && three[0] == three[1] && three[2] < 1e-300);
        // one score or two that differ by it are the same
        probabilities(&[1.5], &mut two);
        let one = two;
        probabilities(&[0.0, 1.5], &mut two);
        assert!((one[1] - two[1]).abs() < 1e-15);
    }

    /// Rows in memory and passes over kept rows give the same model, to the last bit.
    #[test]
    fn both_ways_give_the_same() {
        // more rows than a shard has, an input that is always the same, and one with more values than bins
        let count = 20_000;
        let input =
            |i: i32, input: i32| f64::from(i * [37, 101, 7, 1][input as usize] % [997, 13, 4001, 1][input as usize]);
        let score = |i: i32| input(i, 0) / 100.0 + input(i, 1) + f64::from(i % 11);
        let rows = |y: &dyn Fn(i32) -> f64| {
            let mut values: Vec<f64> = (0..4).flat_map(|at| (0..count).map(move |i| input(i, at))).collect();
            values.extend((0..count).map(y));
            let mut kept = KeptRows::default();
            kept.add(5, &values).unwrap();
            kept.into_reader().unwrap()
        };
        for classes in [None, Some(2), Some(3)] {
            for (rounds, learning_rate, max_depth, min_rows) in
                [(8, 0.3, 3, 1), (3, 1.0, 7, 40), (2, 0.5, 1, 9_000), (2, 0.1, 2, 10_001)]
            {
                let settings = Settings {
                    rounds,
                    learning_rate,
                    max_depth,
                    min_rows,
                };
                let y = |i: i32| match classes {
                    None => score(i),
                    Some(classes) => f64::from((score(i) / 11.0) as u32).min(classes as f64 - 1.0),
                };
                let fit = |memory| fit(rows(&y), classes, |class| class as usize, settings, memory).unwrap();
                // (these rows do fit in memory, or this would compare one way with itself)
                let kept = rows(&y);
                let bins = Bins::choose(&kept, 4).unwrap();
                let start = vec![0.0; outputs(classes)];
                let class = classes.map(|_| &|class: f64| class as usize);
                assert!(Shards::new(&kept, &bins, max_depth, &start, class).unwrap().is_some());
                let (a, b) = (fit(true), fit(false));
                assert_eq!(a.start, b.start);
                assert_eq!(a.importance, b.importance);
                assert_eq!(a.trees.len(), b.trees.len());
                assert_eq!(a.trees.is_empty(), min_rows > 10_000);
                for (a, b) in a.trees.iter().zip(&b.trees) {
                    assert_eq!((&a.input, &a.above), (&b.input, &b.above));
                    assert_eq!((&a.threshold, &a.value), (&b.threshold, &b.value));
                }
            }
        }
    }

    #[test]
    fn what_is_left_adds_up() {
        let (mut likely, mut left) = ([0.0; 3], [0.0; 3]);
        rest(&[0.3, -1.0, 2.0], 1, &mut likely, &mut left);
        assert!(left[1] > 0.0 && left[0] < 0.0 && left[2] < 0.0);
        assert!(left.iter().sum::<f64>().abs() < 1e-15);
        let (mut likely, mut one) = ([0.0; 2], [0.0]);
        rest(&[2.0], 1, &mut likely, &mut one);
        assert!((one[0] - 0.119_202_922_022_117_56).abs() < 1e-15);
        rest(&[2.0], 0, &mut likely, &mut one);
        assert!((one[0] + 0.880_797_077_977_882_3).abs() < 1e-15);
    }
}
