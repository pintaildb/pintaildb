//! `kmeans` and `kmeans_predict`: groups of rows that are close to each other.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::Arc;

use pintaildb_common::types::{ListEntry, LogicalType};
use pintaildb_common::vector::{DataChunk, Vector};
use pintaildb_common::{Error, ErrorKind, Result};
use pintaildb_core::execution::interrupt;
use pintaildb_core::execution::kept_rows::{KeptRows, KeptRowsReader, RowsBlock};
use pintaildb_core::execution::temporary::current;
use pintaildb_core::function::ExactSum;
use pintaildb_core::function::udf::{
    AggregateUdf, ScalarUdf, ScalarUdfBindInput, ScalarUdfExecutor, ScalarUdfOverload, ScalarUdfSet, UdfState,
    UserFunctions, user_aggregate_function, user_aggregate_set,
};

use crate::moments::{Buffers, Column, add_to};
use crate::rows::{
    Lists, Taken, add_list, by_state, different_lengths, inputs_type, invalid, set_list, state_mut, take_rows,
    working_memory,
};

const FIT: &str = "kmeans";
const PREDICT: &str = "kmeans_predict";

const MAX_CLUSTERS: i64 = 10_000;
/// The most passes over the rows, as in scikit-learn.
const MOST_PASSES: usize = 300;
/// The centers have settled when the squares of their last moves add up to less than this part of the average variance of an
/// input, as in scikit-learn.
const SETTLED: f64 = 1e-4;
/// The first centers are chosen among so many rows at most, or fewer where these have more than so many values.
const SAMPLE_ROWS: usize = 1 << 15;
const SAMPLE_VALUES: usize = 1 << 22;

fn model_type() -> LogicalType {
    LogicalType::struct_type(vec![
        ("centers".to_string(), LogicalType::list(inputs_type())),
        ("n".to_string(), LogicalType::list(LogicalType::BIGINT)),
        ("inertia".to_string(), LogicalType::DOUBLE),
        ("iterations".to_string(), LogicalType::INTEGER),
        ("converged".to_string(), LogicalType::BOOLEAN),
    ])
}

pub(crate) fn register(functions: &UserFunctions) -> Result<()> {
    let fits = [false, true].map(|seeded| {
        let mut arguments = vec![inputs_type(), LogicalType::BIGINT];
        arguments.extend(seeded.then_some(LogicalType::BIGINT));
        user_aggregate_function(FIT, arguments, model_type(), Arc::new(KMeans { seeded }))
    });
    functions.register_aggregate(user_aggregate_set(FIT, fits.into()))?;
    functions.register_scalar(ScalarUdfSet {
        name: PREDICT.to_string(),
        functions: vec![ScalarUdfOverload {
            name: PREDICT.to_string(),
            arguments: vec![model_type(), inputs_type()],
            varargs: None,
            return_type: LogicalType::BIGINT,
            special_handling: false,
            volatile: false,
            function: Arc::new(Nearest),
        }],
    })
}

/// `kmeans(x, k)`, and with `seeded` `kmeans(x, k, seed)`.
struct KMeans {
    seeded: bool,
}

#[derive(Default)]
struct KMeansState {
    rows: KeptRows,
    /// whether a fit took the rows
    used: bool,
    /// k and the seed
    settings: Option<(i64, i64)>,
}

impl KMeansState {
    fn set(&mut self, k: i64, seed: i64) -> Result<()> {
        if !(1..=MAX_CLUSTERS).contains(&k) {
            return Err(invalid(format!("{FIT}: k must be from 1 to {MAX_CLUSTERS}, got {k}")));
        }
        match self.settings {
            Some(have) if have != (k, seed) => Err(invalid(format!(
                "{FIT}: k and the seed must be the same for all rows of a model"
            ))),
            _ => {
                self.settings = Some((k, seed));
                Ok(())
            }
        }
    }

    /// Checks that rows of `inputs` inputs can join those it has.
    fn check(&self, inputs: usize) -> Result<()> {
        match self.rows.columns() {
            have if have != 0 && have != inputs => Err(different_lengths(FIT, have, inputs)),
            _ => Ok(()),
        }
    }
}

impl AggregateUdf for KMeans {
    fn new_state(&self) -> Result<UdfState> {
        Ok(Box::new(KMeansState::default()))
    }

    fn update(&self, input: &DataChunk, states: &mut [&mut UdfState], rows: &[usize]) -> Result<()> {
        let count = input.len();
        let x = Lists::new(input.column(0), count);
        let k = input.column(1).to_unified(count);
        let seed = self.seeded.then(|| input.column(2).to_unified(count));
        let mut taken = Vec::with_capacity(count);
        for (row, &of) in rows.iter().enumerate().take(count) {
            let valid = k.is_valid(row) && seed.as_ref().is_none_or(|seed| seed.is_valid(row));
            let Some(values) = x.range(row).filter(|_| valid) else {
                continue;
            };
            let seed = seed.as_ref().map_or(0, |seed| seed.data::<i64>()[seed.sel.get(row)]);
            state_mut::<KMeansState>(states[of])?.set(k.data::<i64>()[k.sel.get(row)], seed)?;
            taken.push(Taken { of, row, values });
        }
        let mut values = Vec::new();
        for group in by_state(&mut taken) {
            let inputs = x.columns(FIT, group, &mut values)?;
            // (-0.0 is 0.0, also for the hash of a row)
            values.iter_mut().for_each(|value| *value += 0.0);
            let state = state_mut::<KMeansState>(states[group[0].of])?;
            state.check(inputs)?;
            state.rows.add(inputs, &values)?;
        }
        Ok(())
    }

    fn combine(&self, sources: &mut [&mut UdfState], targets: &mut [&mut UdfState]) -> Result<()> {
        for (source, target) in sources.iter_mut().zip(targets.iter_mut()) {
            let (source, target) = (state_mut::<KMeansState>(source)?, state_mut::<KMeansState>(target)?);
            let Some((k, seed)) = source.settings else {
                continue;
            };
            target.set(k, seed)?;
            target.check(source.rows.columns())?;
            target.rows.append(&mut source.rows)?;
        }
        Ok(())
    }

    fn finalize(&self, states: &mut [&mut UdfState], result: &mut Vector) -> Result<()> {
        for (row, state) in states.iter_mut().enumerate() {
            let state = state_mut::<KMeansState>(state)?;
            let rows = take_rows(FIT, &mut state.rows, &mut state.used)?;
            let (Some(rows), Some((k, seed))) = (rows, state.settings) else {
                result.set_null(row, true);
                continue;
            };
            let model = fit(&rows.into_reader()?, k as usize, seed)?;
            let [centers, n, inertia, iterations, converged] = result.struct_children_mut() else {
                return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
            };
            let from = add_list(centers, row, model.centers.len());
            for (at, (center, _)) in model.centers.iter().enumerate() {
                set_list(centers.list_child_mut(), from + at, center);
            }
            let from = add_list(n, row, model.centers.len());
            for (slot, (_, rows)) in n.list_child_mut().data_mut::<i64>()[from..]
                .iter_mut()
                .zip(&model.centers)
            {
                *slot = *rows as i64;
            }
            inertia.data_mut::<f64>()[row] = model.inertia;
            iterations.data_mut::<i32>()[row] = model.passes as i32;
            converged.data_mut::<bool>()[row] = model.converged;
        }
        Ok(())
    }

    fn order_independent(&self) -> bool {
        true
    }

    fn state_bytes(&self, state: &UdfState) -> usize {
        let of = state.downcast_ref::<KMeansState>();
        of.map_or(0, |of| size_of::<KMeansState>() + of.rows.uncounted_bytes())
    }
}

struct Clusters {
    /// the center of each, in order, and how many rows are nearest to it
    centers: Vec<(Vec<f64>, u64)>,
    inertia: f64,
    passes: usize,
    converged: bool,
}

/// Lloyd's algorithm: each row goes to the center nearest to it, and each center to the middle of its rows, until the
/// centers stay where they are. Everything is exact or a function of single rows, so the order of the rows does not matter.
fn fit(reader: &KeptRowsReader, k: usize, seed: i64) -> Result<Clusters> {
    let inputs = reader.columns();
    let threads = current().threads();
    let _sums = working_memory(threads.saturating_add(1) * k * inputs * size_of::<ExactSum>())?;
    let settled = SETTLED * average_variance(reader)?;
    let mut centers = Starts::choose(reader, k, seed)?;
    let mut passes = 0;
    // whether the centers of this pass are the last ones, which it only counts
    let mut last = false;
    loop {
        passes += 1;
        let pass = pass(reader, &centers)?;
        let mut moved = ExactSum::default();
        let mut next = Vec::with_capacity(k * inputs);
        for (cluster, &rows) in pass.rows.iter().enumerate() {
            // a center without rows goes, for a better one below
            if rows == 0 {
                continue;
            }
            let of = cluster * inputs..(cluster + 1) * inputs;
            for (sum, before) in pass.sums[of.clone()].iter().zip(&centers[of]) {
                let mean = sum.value() / rows as f64;
                let by = mean - before;
                moved.add(by * by);
                next.push(mean);
            }
        }
        // where there are too few centers, the row that is farthest from all becomes one
        let mut complete = next.len() == centers.len();
        if next.len() < k * inputs && pass.farthest.0 > 0.0 {
            next.extend_from_slice(&pass.farthest.1);
            complete = false;
        }
        if next.iter().any(|value| !value.is_finite()) {
            return Err(too_large());
        }
        let converged = last || (complete && next == centers);
        if converged || passes >= MOST_PASSES {
            let mut clusters: Vec<(Vec<f64>, u64)> = centers
                .chunks_exact(inputs)
                .map(<[f64]>::to_vec)
                .zip(pass.rows)
                .filter(|(_, rows)| *rows > 0)
                .collect();
            clusters.sort_by(|a, b| compare(&a.0, &b.0));
            return Ok(Clusters {
                centers: clusters,
                inertia: pass.inertia.value(),
                passes,
                converged,
            });
        }
        last = complete && moved.value() <= settled;
        centers = next;
    }
}

fn too_large() -> Error {
    Error::new(
        ErrorKind::OutOfRange,
        format!("{FIT}: the values are too large for their distances: divide them by a constant first"),
    )
}

/// The order of two rows by their values, of which none is NaN.
fn compare(a: &[f64], b: &[f64]) -> Ordering {
    a.iter()
        .zip(b)
        .map(|(a, b)| a.total_cmp(b))
        .find(|order| order.is_ne())
        .unwrap_or(Ordering::Equal)
}

fn average_variance(reader: &KeptRowsReader) -> Result<f64> {
    let start = || (vec![Column::default(); reader.columns()], Buffers::default());
    let parts = reader.read(start, |(columns, buffers), block| {
        for (at, column) in columns.iter_mut().enumerate() {
            column.add(block.column(at), buffers);
        }
        Ok(())
    })?;
    let (mut all, _) = start();
    for (part, _) in &parts {
        for (column, other) in all.iter_mut().zip(part) {
            column.combine(other);
        }
    }
    let mut sum = 0.0;
    for column in &all {
        sum += column.variance(reader.rows())? / all.len() as f64;
    }
    Ok(sum)
}

/// What a pass over the rows finds, or a thread of it.
struct Pass {
    /// of each center, how many rows are nearest to it, and the sums of their inputs
    rows: Vec<u64>,
    sums: Vec<ExactSum>,
    /// the sum of the squares of the distances
    inertia: ExactSum,
    /// the square of the largest distance of a row to its center, and that row
    farthest: (f64, Vec<f64>),
    distances: Distances,
    /// the rows of a block by cluster
    order: Vec<u32>,
    values: Vec<f64>,
}

impl Pass {
    fn take_farthest(&mut self, distance: f64, row: impl Fn() -> Vec<f64>) {
        if distance < self.farthest.0 || distance == 0.0 {
            return;
        }
        let row = row();
        if distance > self.farthest.0 || compare(&row, &self.farthest.1).is_lt() {
            self.farthest = (distance, row);
        }
    }
}

fn pass(reader: &KeptRowsReader, centers: &[f64]) -> Result<Pass> {
    let inputs = reader.columns();
    let start = || Pass {
        rows: vec![0; centers.len() / inputs],
        sums: vec![ExactSum::default(); centers.len()],
        inertia: ExactSum::default(),
        farthest: (0.0, Vec::new()),
        distances: Distances::default(),
        order: Vec::new(),
        values: Vec::new(),
    };
    let parts = reader.read(start, |own, block| {
        own.distances.find(block, centers, inputs);
        let nearest = &own.distances.nearest;
        let largest = nearest.iter().fold(0.0f64, |largest, distance| largest.max(*distance));
        if !largest.is_finite() {
            return Err(too_large());
        }
        add_to(&mut own.inertia, nearest);
        let of = &own.distances.of;
        own.order.clear();
        own.order.extend(0..block.rows as u32);
        own.order.sort_unstable_by_key(|&row| of[row as usize]);
        for input in 0..inputs {
            let column = block.column(input);
            own.values.clear();
            own.values.extend(own.order.iter().map(|&row| column[row as usize]));
            let mut from = 0;
            for rows in own.order.chunk_by(|&a, &b| of[a as usize] == of[b as usize]) {
                let cluster = of[rows[0] as usize] as usize;
                add_to(
                    &mut own.sums[cluster * inputs + input],
                    &own.values[from..][..rows.len()],
                );
                from += rows.len();
            }
        }
        for &cluster in of {
            own.rows[cluster as usize] += 1;
        }
        if largest >= own.farthest.0 {
            for row in 0..block.rows {
                if own.distances.nearest[row] == largest {
                    own.take_farthest(largest, || row_of(block, row, inputs));
                }
            }
        }
        Ok(())
    })?;
    let mut all = start();
    for part in parts {
        for (rows, other) in all.rows.iter_mut().zip(&part.rows) {
            *rows += other;
        }
        for (sum, other) in all.sums.iter_mut().zip(&part.sums) {
            sum.combine(other);
        }
        all.inertia.combine(&part.inertia);
        let (distance, row) = part.farthest;
        all.take_farthest(distance, || row.clone());
    }
    Ok(all)
}

fn row_of(block: RowsBlock<'_>, row: usize, inputs: usize) -> Vec<f64> {
    (0..inputs).map(|input| block.column(input)[row]).collect()
}

/// Of the rows of a block, the center nearest to each (the first of those as near) and the square of the distance.
#[derive(Default)]
struct Distances {
    nearest: Vec<f64>,
    of: Vec<u32>,
    current: Vec<f64>,
}

impl Distances {
    fn find(&mut self, block: RowsBlock<'_>, centers: &[f64], inputs: usize) {
        self.nearest.clear();
        self.nearest.resize(block.rows, f64::INFINITY);
        self.of.clear();
        self.of.resize(block.rows, 0);
        for (cluster, center) in centers.chunks_exact(inputs).enumerate() {
            squares(block, center, &mut self.current);
            for ((nearest, of), distance) in self.nearest.iter_mut().zip(&mut self.of).zip(&self.current) {
                let closer = *distance < *nearest;
                *nearest = if closer { *distance } else { *nearest };
                *of = if closer { cluster as u32 } else { *of };
            }
        }
    }
}

/// The squares of the distances of the rows of `block` to `center`.
fn squares(block: RowsBlock<'_>, center: &[f64], distances: &mut Vec<f64>) {
    distances.clear();
    distances.resize(block.rows, 0.0);
    for (input, center) in center.iter().enumerate() {
        for (distance, value) in distances.iter_mut().zip(block.column(input)) {
            let by = value - center;
            *distance += by * by;
        }
    }
}

/// The rows that the first centers are chosen from, in an order that is random but always the same: that of a hash of
/// their values and the seed.
struct Starts {
    /// the sample, column by column
    values: Vec<f64>,
    rows: usize,
}

impl Starts {
    /// The first centers, by greedy k-means++: each next one is a row drawn with the square of its distance to those before
    /// as its weight, the best of a few draws. Fewer than `k` where the sample has fewer different rows.
    fn choose(reader: &KeptRowsReader, k: usize, seed: i64) -> Result<Vec<f64>> {
        let inputs = reader.columns();
        let wanted = (SAMPLE_VALUES / inputs).min(SAMPLE_ROWS).max(10 * k);
        let _held = working_memory(3 * wanted.min(reader.rows() as usize) * inputs * size_of::<f64>())?;
        let sample = Self::take(reader, wanted, seed)?;
        let block = RowsBlock {
            rows: sample.rows,
            values: &sample.values,
        };
        let mut random = Random(seed as u64);
        let mut centers = row_of(block, random.below(sample.rows), inputs);
        let mut nearest = Vec::new();
        squares(block, &centers, &mut nearest);
        // as many draws as in scikit-learn (ln k, by its whole part)
        let draws = 2 + (k as f64).ln() as usize;
        let mut distances = Vec::new();
        while centers.len() < k * inputs {
            interrupt::check()?;
            let total: f64 = nearest.iter().sum();
            if !total.is_finite() {
                return Err(too_large());
            }
            if total == 0.0 {
                break;
            }
            let mut best: Option<(f64, usize, Vec<f64>)> = None;
            for _ in 0..draws {
                let mut left = random.share() * total;
                let mut drawn = None;
                for (row, weight) in nearest.iter().enumerate().filter(|(_, weight)| **weight > 0.0) {
                    drawn = Some(row);
                    left -= weight;
                    if left < 0.0 {
                        break;
                    }
                }
                let Some(row) = drawn else { break };
                squares(block, &row_of(block, row, inputs), &mut distances);
                for (distance, nearest) in distances.iter_mut().zip(&nearest) {
                    *distance = distance.min(*nearest);
                }
                let sum: f64 = distances.iter().sum();
                if best.as_ref().is_none_or(|(least, ..)| sum < *least) {
                    best = Some((sum, row, std::mem::take(&mut distances)));
                }
            }
            let Some((_, row, distances)) = best else { break };
            centers.extend(row_of(block, row, inputs));
            nearest = distances;
        }
        Ok(centers)
    }

    /// The `wanted` rows with the lowest hashes, or all.
    fn take(reader: &KeptRowsReader, wanted: usize, seed: i64) -> Result<Self> {
        let inputs = reader.columns();
        // the highest hash that is still in the sample
        let mut highest = u64::MAX;
        if reader.rows() > wanted as u64 {
            let mut lowest: Vec<u64> = Vec::new();
            let parts = reader.read(
                || (Vec::new(), Vec::new()),
                |(lowest, hashes): &mut (Vec<u64>, Vec<u64>), block| {
                    hash(block, inputs, seed, hashes);
                    lowest.extend_from_slice(hashes);
                    if lowest.len() > 2 * wanted {
                        lowest.select_nth_unstable(wanted - 1);
                        lowest.truncate(wanted);
                    }
                    Ok(())
                },
            )?;
            for (part, _) in parts {
                lowest.extend(part);
            }
            highest = *lowest.select_nth_unstable(wanted - 1).1;
        }
        // Rows with that hash are the same row many times, and may be too many: one is kept.
        type Found = (Vec<(u64, Vec<f64>)>, Option<Vec<f64>>, Vec<u64>);
        let parts = reader.read(
            || (Vec::new(), None, Vec::new()),
            |(found, last, hashes): &mut Found, block| {
                hash(block, inputs, seed, hashes);
                for (row, &hash) in hashes.iter().enumerate() {
                    if hash < highest || (highest == u64::MAX) {
                        found.push((hash, row_of(block, row, inputs)));
                    } else if hash == highest {
                        let row = row_of(block, row, inputs);
                        if last.as_ref().is_none_or(|last| compare(&row, last).is_lt()) {
                            *last = Some(row);
                        }
                    }
                }
                Ok(())
            },
        )?;
        let (mut found, mut last) = (Vec::new(), None::<Vec<f64>>);
        for (part, other, _) in parts {
            found.extend(part);
            last = match (last, other) {
                (Some(a), Some(b)) => Some(if compare(&b, &a).is_lt() { b } else { a }),
                (a, b) => a.or(b),
            };
        }
        found.sort_unstable_by(|a, b| a.0.cmp(&b.0).then_with(|| compare(&a.1, &b.1)));
        let copies = last
            .iter()
            .flat_map(|last| std::iter::repeat_n(last, wanted.saturating_sub(found.len())));
        let rows: Vec<&Vec<f64>> = found.iter().map(|(_, row)| row).chain(copies).collect();
        let mut values = Vec::with_capacity(rows.len() * inputs);
        for input in 0..inputs {
            values.extend(rows.iter().map(|row| row[input]));
        }
        Ok(Self {
            rows: rows.len(),
            values,
        })
    }
}

/// The steps of splitmix64, which spread a number over all bits.
fn mix(value: u64) -> u64 {
    let value = (value ^ (value >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
    let value = (value ^ (value >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
    value ^ (value >> 31)
}

const GOLDEN: u64 = 0x9e37_79b9_7f4a_7c15;

/// The hash of each row of a block.
fn hash(block: RowsBlock<'_>, inputs: usize, seed: i64, hashes: &mut Vec<u64>) {
    hashes.clear();
    hashes.resize(block.rows, mix((seed as u64).wrapping_add(GOLDEN)));
    for input in 0..inputs {
        for (hash, value) in hashes.iter_mut().zip(block.column(input)) {
            *hash = mix(hash.wrapping_add(GOLDEN) ^ value.to_bits());
        }
    }
}

/// splitmix64
struct Random(u64);

impl Random {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(GOLDEN);
        mix(self.0)
    }

    /// From 0 to below 1.
    fn share(&mut self) -> f64 {
        (self.next() >> 11) as f64 / (1u64 << 53) as f64
    }

    fn below(&mut self, count: usize) -> usize {
        ((self.share() * count as f64) as usize).min(count - 1)
    }
}

/// `kmeans_predict(model, x)`: which of `model.centers` is nearest, from 1 on, as lists count.
struct Nearest;

impl ScalarUdf for Nearest {
    fn bind(&self, _: &ScalarUdfBindInput<'_>) -> Result<Arc<dyn ScalarUdfExecutor>> {
        Ok(Arc::new(Self))
    }
}

impl ScalarUdfExecutor for Nearest {
    fn execute(&self, arguments: &DataChunk, result: &mut Vector) -> Result<()> {
        let count = arguments.len();
        let mut models = arguments.column(0).clone();
        models.flatten(count);
        let [centers, ..] = models.struct_children() else {
            return Err(Error::new(ErrorKind::Internal, "a model has five fields"));
        };
        let mut centers = centers.clone();
        centers.flatten(count);
        let lists = Lists::new(centers.list_child(), centers.list_size());
        let x = Lists::new(arguments.column(1), count);
        result.prepare_flat(count.max(1));

        // the rows of each model: those with the same list of centers
        let mut places: HashMap<(u64, u64), usize> = HashMap::new();
        let mut taken = Vec::with_capacity(count);
        let mut entries = Vec::new();
        for row in 0..count {
            let valid = models.validity().is_valid(row) && centers.validity().is_valid(row);
            let Some(values) = x.range(row).filter(|_| valid) else {
                result.set_null(row, true);
                continue;
            };
            let entry = centers.data::<ListEntry>()[row];
            let of = *places.entry((entry.offset, entry.length)).or_insert_with(|| {
                entries.push(entry);
                entries.len() - 1
            });
            taken.push(Taken { of, row, values });
        }
        let (mut values, mut model) = (Vec::new(), Vec::new());
        let mut distances = Distances::default();
        for group in by_state(&mut taken) {
            let inputs = x.columns(PREDICT, group, &mut values)?;
            let entry = entries[group[0].of];
            model.clear();
            for at in entry.offset..entry.offset + entry.length {
                let center = lists.range(at as usize).filter(|center| !center.is_empty());
                let center = center.ok_or_else(not_a_model)?;
                if center.len() != inputs {
                    return Err(invalid(format!(
                        "{PREDICT}: the model has {} inputs, got {inputs}",
                        center.len()
                    )));
                }
                model.extend(center.map(|at| lists.value(at)));
            }
            if model.is_empty() || model.iter().any(|value| !value.is_finite()) {
                return Err(not_a_model());
            }
            let block = RowsBlock {
                rows: group.len(),
                values: &values,
            };
            distances.find(block, &model, inputs);
            let numbers = result.data_mut::<i64>();
            for (taken, of) in group.iter().zip(&distances.of) {
                numbers[taken.row] = i64::from(*of) + 1;
            }
        }
        Ok(())
    }
}

fn not_a_model() -> Error {
    invalid(format!("{PREDICT}: this is not a model of {FIT}"))
}
