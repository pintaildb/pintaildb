//! `r2_score` and `roc_auc`, the metrics that are aggregates of their own.

use std::sync::Arc;

use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_core::function::udf::{
    AggregateUdf, UdfState, UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::moments::{BLOCK, Buffers, Moments};
use crate::rows::{Taken, by_state, double, invalid, state_mut};
use crate::wide::Scaled;

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let r2 = user_aggregate_function(
        "r2_score",
        vec![LogicalType::DOUBLE, LogicalType::DOUBLE],
        LogicalType::DOUBLE,
        Arc::new(R2),
    );
    functions.register_aggregate(user_aggregate_set("r2_score", vec![r2]))?;
    // labels are often saved as 0 and 1: numbers of all types become DOUBLEs without a cast in the query, and none but 0 gets 0
    let roc_auc = [LogicalType::BOOLEAN, LogicalType::DOUBLE].map(|label| {
        let numbers = label == LogicalType::DOUBLE;
        user_aggregate_function(
            "roc_auc",
            vec![label, LogicalType::DOUBLE],
            LogicalType::DOUBLE,
            Arc::new(RocAuc { numbers }),
        )
    });
    functions.register_aggregate(user_aggregate_set("roc_auc", roc_auc.into()))
}

/// The rows where neither argument is NULL, and the state each goes to.
fn both_valid(input: &DataChunk, rows: &[usize]) -> Vec<Taken> {
    let count = input.len();
    let (a, b) = (input.column(0).to_unified(count), input.column(1).to_unified(count));
    let rows = rows.iter().enumerate().take(count);
    rows.filter(|&(row, _)| a.is_valid(row) && b.is_valid(row))
        .map(|(row, &of)| Taken { of, row, values: 0..0 })
        .collect()
}

/// `r2_score(y, prediction)`: `1 - sum((y - prediction)²) / sum((y - avg(y))²)`. Its sums are those of a fit, so it is the
/// same in any order of the rows, and has its digits where y is large compared with how much it varies.
struct R2;

#[derive(Default)]
struct R2State {
    errors: Moments,
    labels: Moments,
    /// a value was NaN or infinite: so is the result, as that of the metrics that are averages
    not_finite: bool,
}

impl AggregateUdf for R2 {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(R2State::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let mut taken = both_valid(input, rows);
        let labels = input.column(0).to_unified(input.len());
        let predictions = input.column(1).to_unified(input.len());
        let mut buffers = Buffers::default();
        let (mut label, mut error) = ([0.0; BLOCK], [0.0; BLOCK]);
        for group in by_state(&mut taken) {
            let state = state_mut::<R2State>(states[group[0].of])?;
            for part in group.chunks(BLOCK) {
                let (label, error) = (&mut label[..part.len()], &mut error[..part.len()]);
                let mut finite = true;
                for ((taken, label), error) in part.iter().zip(label.iter_mut()).zip(error.iter_mut()) {
                    *label = labels.data::<f64>()[labels.sel.get(taken.row)];
                    let prediction = predictions.data::<f64>()[predictions.sel.get(taken.row)];
                    *error = *label - prediction;
                    finite &= label.is_finite() & prediction.is_finite();
                }
                if !finite {
                    state.not_finite = true;
                }
                if !state.not_finite {
                    state.labels.add(1, label, &mut buffers)?;
                    state.errors.add(1, error, &mut buffers)?;
                }
            }
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state_mut::<R2State>(source)?, state_mut::<R2State>(target)?);
            target.not_finite |= source.not_finite;
            target.errors.combine(&source.errors)?;
            target.labels.combine(&source.labels)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<R2State>(state)?;
            let r2 = if state.not_finite {
                Some(f64::NAN)
            } else if state.labels.rows() == 0 {
                None
            } else {
                // both are times rows²
                let (total, _) = state.labels.centred(&state.labels.sums()?, 0, 0)?;
                let (_, left) = state.errors.centred(&state.errors.sums()?, 0, 0)?;
                let share = |left: Scaled| Scaled::new(left.mantissa / total.mantissa, left.exponent - total.exponent);
                (total.mantissa != 0.0).then(|| 1.0 - share(left).value())
            };
            set(result, row, r2);
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<R2State>();
        of.map_or(0, |of| size_of::<R2State>() + of.errors.bytes() + of.labels.bytes())
    }
}

/// `roc_auc(label, score)`: how likely a row that is TRUE has a higher score than one that is FALSE, ties counted as half. It
/// has to sort the scores, so its state keeps them all.
struct RocAuc {
    /// whether labels are numbers, of which 0 is FALSE
    numbers: bool,
}

#[derive(Default)]
struct RocAucState {
    /// the scores of the rows that are FALSE, and of those that are TRUE
    scores: [Vec<f64>; 2],
}

impl AggregateUdf for RocAuc {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(RocAucState::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let mut taken = both_valid(input, rows);
        let labels = input.column(0).to_unified(input.len());
        let scores = input.column(1).to_unified(input.len());
        for group in by_state(&mut taken) {
            let state = state_mut::<RocAucState>(states[group[0].of])?;
            for taken in group {
                let at = labels.sel.get(taken.row);
                let label = if self.numbers {
                    labels.data::<f64>()[at] != 0.0
                } else {
                    labels.data::<bool>()[at]
                };
                let score = double(&scores, taken.row).unwrap_or_default();
                if score.is_nan() {
                    return Err(invalid(
                        "roc_auc: a score is NaN; leave such rows out with FILTER".to_string(),
                    ));
                }
                state.scores[usize::from(label)].push(score);
            }
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state_mut::<RocAucState>(source)?, state_mut::<RocAucState>(target)?);
            for (source, target) in source.scores.iter().zip(&mut target.scores) {
                target.extend_from_slice(source);
            }
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<RocAucState>(state)?;
            set(result, row, area(&mut state.scores));
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<RocAucState>();
        of.map_or(0, |of| {
            size_of::<RocAucState>() + of.scores.iter().map(|s| s.capacity() * size_of::<f64>()).sum::<usize>()
        })
    }
}

/// The share of the pairs of a FALSE and a TRUE score in which the TRUE one is higher, ties as half; `None` without pairs.
/// It is counted in whole numbers, and sorts the scores.
fn area([no, yes]: &mut [Vec<f64>; 2]) -> Option<f64> {
    if no.is_empty() || yes.is_empty() {
        return None;
    }
    // no NaN is among them, and 0 and -0 are the same score
    let order = |a: &f64, b: &f64| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal);
    no.sort_unstable_by(order);
    yes.sort_unstable_by(order);
    let (mut below, mut up_to, mut twice) = (0, 0, 0u128);
    for score in yes.iter() {
        while below < no.len() && no[below] < *score {
            below += 1;
        }
        while up_to < no.len() && no[up_to] <= *score {
            up_to += 1;
        }
        twice += (below + up_to) as u128;
    }
    Some(twice as f64 / (2 * no.len() as u128 * yes.len() as u128) as f64)
}

fn set(result: &mut Vector, row: usize, value: Option<f64>) {
    match value {
        Some(value) => result.data_mut::<f64>()[row] = value,
        None => result.set_null(row, true),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn area_counts_pairs_and_ties() {
        let of = |no: &[f64], yes: &[f64]| area(&mut [no.to_vec(), yes.to_vec()]);
        assert_eq!(of(&[0.1, 0.4], &[0.35, 0.8]), Some(0.75));
        assert_eq!(of(&[0.0, 1.0], &[-0.0, 1.0]), Some(0.5));
        assert_eq!(of(&[2.0], &[1.0]), Some(0.0));
        assert_eq!(of(&[f64::NEG_INFINITY], &[f64::INFINITY]), Some(1.0));
        assert_eq!(of(&[], &[1.0]), None);
    }
}
