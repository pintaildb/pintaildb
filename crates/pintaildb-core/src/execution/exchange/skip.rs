//! The first step of an aggregate in two steps, left out where it is in vain (`docs/DISTRIBUTED.md` §4.2).
//!
//! A distributed aggregate groups the rows of each fragment before they go through the exchange, so that a group goes
//! as one row rather than as many. With about as many groups as rows it only costs time and memory: the second step
//! groups them all again. [`PhysicalSkipAggregate`] stands between the aggregate and the exchange of such a fragment.
//! It looks at the groups of a sample of the rows the threads bring ([`GroupSample`]), and once they tell that few would
//! be put together, the threads send their rows straight into the exchange, each as a group of its own with the state
//! the aggregate would give for that one row. What the aggregate got until then it gives on as always.
//!
//! The rows go on being counted while they skip the step. As soon as they do combine, the threads go back to it for
//! the rest of the fragment: an aggregate that starts to group is never worse off than without all this.

use super::{ExchangeId, ExchangeTransport, Partitioning, PhysicalExchangeSink};
use crate::execution::expression_executor::{execute, select};
use crate::execution::physical::{ExternalInput, LocalSinkState, PhysicalOperator, SharedSourceState, SourceState};
use crate::function::aggregates::{AggregateKind, GroupTotals, StateList};
use crate::function::ranks::alone;
use crate::planner::expression::{BoundAggregate, BoundExpr};
use crate::planner::logical::{LogicalOperator, LogicalOperatorKind};
use parking_lot::Mutex;
use pintaildb_common::Result;
use pintaildb_common::hash::{combine_hash, hash_vector};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, Vector};
use std::cell::Cell;
use std::collections::HashMap;
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};

/// The step is left out where it would leave at least this part of the rows: they then cost more to group than to send.
/// Measured on two workers of one machine: with 0.63 of the rows left, leaving it out took a fifth less time, with 0.43 a
/// fifth more.
const SKIPPED_FROM: f64 = 0.6;

/// After how many rows of the fragment the sample is first looked at; then each time there are twice as many, or
/// [`LONGEST_WAIT`] more.
const FIRST_LOOK: u64 = 1 << 19;
const LONGEST_WAIT: u64 = 1 << 23;

/// A row is in the sample when this many low bits of the hash of its groups are zero, at first; one more each time the
/// sample has more than [`SAMPLED_GROUPS`]. So all rows of a group are in it or none, however far apart they are.
const FIRST_BITS: u32 = 3;
const SAMPLED_GROUPS: usize = 1 << 16;

/// After how many rows a thread adds those it sampled to the sample.
const ROWS_AT_ONCE: u64 = 1 << 15;

/// The environment variable that has every other chunk skip the step, whatever the rows are: a test mode.
pub const FORCE_SKIP_VARIABLE: &str = "PINTAILDB_FORCE_SKIP_GROUPING";

/// When threads look at the sample.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkipRule {
    /// first after this many rows
    Measured(u64),
    /// not at all: every other chunk skips the step
    EveryOther,
}

thread_local! {
    /// what a test sets in place of the environment variable
    static OVERRIDE: Cell<Option<SkipRule>> = const { Cell::new(None) };
}

fn rule() -> SkipRule {
    static FORCED: OnceLock<bool> = OnceLock::new();
    OVERRIDE.with(Cell::get).unwrap_or_else(|| {
        match *FORCED.get_or_init(|| std::env::var(FORCE_SKIP_VARIABLE).is_ok_and(|v| v.trim() == "1")) {
            true => SkipRule::EveryOther,
            false => SkipRule::Measured(FIRST_LOOK),
        }
    })
}

/// Runs `f`, which plans on this thread, with `rule` whatever the environment says.
pub fn with_skip_rule<T>(rule: SkipRule, f: impl FnOnce() -> T) -> T {
    let before = OVERRIDE.with(|o| o.replace(Some(rule)));
    let result = f();
    OVERRIDE.with(|o| o.set(before));
    result
}

/// The sink of a fragment: `plan`, planned by `create`, into exchange `id` of `transport`. Where the plan is the first
/// step of an aggregate, its threads may leave it out.
pub(crate) fn fragment_sink(
    plan: LogicalOperator,
    create: impl FnOnce(LogicalOperator) -> Box<dyn PhysicalOperator>,
    transport: Arc<dyn ExchangeTransport>,
    id: ExchangeId,
    partitioning: Partitioning,
    partitions: usize,
) -> PhysicalExchangeSink {
    let step = FirstStep::of(&plan, &partitioning, partitions);
    let child = create(plan);
    // (a GPU that takes the aggregate with its scan has no rows come by)
    let Some(step) = step.filter(|_| child.is_sink() && child.is_source()) else {
        return PhysicalExchangeSink::new(child, transport, id, partitioning, partitions);
    };
    let direct = PhysicalExchangeSink::without_child(
        child.types().to_vec(),
        Arc::clone(&transport),
        id,
        partitioning.clone(),
        partitions,
    );
    let sent = direct.sent();
    let child = PhysicalSkipAggregate::new(child, step, direct);
    PhysicalExchangeSink::new(Box::new(child), transport, id, partitioning, partitions).with_sent_below(sent)
}

/// What the first step of an aggregate computes for each row, and how many rows a fragment is to get.
#[derive(Debug)]
struct FirstStep {
    groups: Vec<BoundExpr>,
    aggregates: Vec<BoundAggregate>,
    expected_rows: Option<u64>,
}

impl FirstStep {
    /// That of `plan`, when it is the first step of an aggregate by groups that go on to a hash exchange on all of them
    /// (`optimizer/distribute.rs`), and a state of one row is no larger than a value or two.
    fn of(plan: &LogicalOperator, partitioning: &Partitioning, partitions: usize) -> Option<Self> {
        let LogicalOperatorKind::Aggregate { groups, aggregates, .. } = &plan.kind else {
            return None;
        };
        let Partitioning::Hash(keys) = partitioning else {
            return None;
        };
        if groups.is_empty() || !keys.iter().copied().eq(0..groups.len()) || plan.children.len() != 1 {
            return None;
        }
        let small = |aggregate: &BoundAggregate| {
            aggregate.function.export.is_some()
                && !aggregate.distinct
                && aggregate.order_by.is_empty()
                // (a sketch)
                && aggregate.function.name != "approx_count_distinct"
        };
        // the groups are computed twice for a row that is both counted and grouped
        if !aggregates.iter().all(small) || groups.iter().any(BoundExpr::is_volatile) {
            return None;
        }
        Some(Self {
            groups: groups.clone(),
            aggregates: aggregates.clone(),
            // the estimate is of all copies of the fragment, which are as many as the partitions they write
            expected_rows: plan.children[0].estimate.map(|rows| rows / partitions.max(1) as u64),
        })
    }

    fn group_columns(&self, chunk: &DataChunk) -> Result<Vec<Vector>> {
        self.groups.iter().map(|group| execute(group, chunk)).collect()
    }

    /// What the aggregate would give for the rows of `chunk`, whose groups are `columns`, if each were a group of its
    /// own.
    fn each_row(&self, mut columns: Vec<Vector>, chunk: &DataChunk) -> Result<DataChunk> {
        let count = chunk.len();
        let mut each: Option<Vec<usize>> = None;
        for aggregate in &self.aggregates {
            let argument = aggregate.children.first();
            let input = argument.map(|argument| execute(argument, chunk)).transpose()?;
            let input_type = argument.map(|argument| &argument.return_type);
            // the state of `count(*)` is the same for every row
            let same = aggregate.function.kind == AggregateKind::CountStar && aggregate.filter.is_none();
            let states = if same { 1 } else { count };
            let mut list = StateList::for_function(&aggregate.function, input_type, &aggregate.return_type, states);
            list.resize(states, aggregate.function.kind);
            if same {
                aggregate
                    .function
                    .update_list(input.as_ref(), 1, &[(0, 0)], &mut list)?;
            } else if let Some(filter) = &aggregate.filter {
                let (rows, passed) = select(filter, chunk)?;
                let rows: Vec<(usize, usize)> = (0..passed).map(|at| (rows.get(at), rows.get(at))).collect();
                aggregate
                    .function
                    .update_list(input.as_ref(), count, &rows, &mut list)?;
            } else {
                let each = each.get_or_insert_with(|| (0..count).collect());
                if !aggregate
                    .function
                    .update_list_each(input.as_ref(), count, each, &mut list)?
                {
                    let rows: Vec<(usize, usize)> = (0..count).map(|row| (row, row)).collect();
                    aggregate
                        .function
                        .update_list(input.as_ref(), count, &rows, &mut list)?;
                }
            }
            let mut column = Vector::new(aggregate.return_type.clone(), states);
            aggregate.function.finish_list_into(
                &mut list,
                0..states,
                &aggregate.return_type,
                input_type,
                &mut column,
                &alone,
            )?;
            columns.push(match same {
                true => Vector::constant(&column.get_value(0)),
                false => column,
            });
        }
        Ok(DataChunk::from_columns(columns, count))
    }
}

/// The hash of `columns` for each of `count` rows, which the exchange places rows by.
fn hashes_of(columns: &[Vector], count: usize) -> Result<Vector> {
    let (first, rest) = columns.split_first().expect("there are groups");
    let mut hashes = hash_vector(first, count)?;
    for column in rest {
        combine_hash(&mut hashes, column, count)?;
    }
    hashes.flatten(count);
    Ok(hashes)
}

/// Hashes are their own hash; the sample has those whose low bits are zero.
#[derive(Default)]
struct OwnHash(u64);

impl Hasher for OwnHash {
    fn finish(&self) -> u64 {
        self.0
    }
    fn write(&mut self, _bytes: &[u8]) {
        unreachable!("only hashes, as u64")
    }
    fn write_u64(&mut self, hash: u64) {
        self.0 = hash.rotate_right(32);
    }
}

/// The rows of some of the groups, by the hash of the group.
#[derive(Debug)]
struct GroupSample {
    /// how many low bits are zero in the hashes in it
    bits: u32,
    /// how many rows each group in the sample has
    groups: HashMap<u64, u64, BuildHasherDefault<OwnHash>>,
    /// the rows of all of them
    sampled: u64,
    /// all rows, in the sample or not
    rows: u64,
    /// `rows`, and how many groups that made, when it was last looked at
    before: (u64, u64),
    next_look: u64,
}

impl GroupSample {
    fn new(first_look: u64) -> Self {
        Self {
            bits: FIRST_BITS,
            groups: HashMap::default(),
            sampled: 0,
            rows: 0,
            before: (0, 0),
            next_look: first_look,
        }
    }

    fn passes(hash: u64, bits: u32) -> bool {
        hash.trailing_zeros() >= bits
    }

    /// Adds `rows` rows, of which those that pass at least the first bits have `hashes`.
    fn add(&mut self, rows: u64, hashes: &[u64]) {
        self.rows += rows;
        for &hash in hashes {
            if !Self::passes(hash, self.bits) {
                continue;
            }
            *self.groups.entry(hash).or_insert(0) += 1;
            self.sampled += 1;
            if self.groups.len() > SAMPLED_GROUPS {
                self.bits += 1;
                let bits = self.bits;
                self.groups.retain(|&hash, _| Self::passes(hash, bits));
                self.sampled = self.groups.values().sum();
            }
        }
    }

    /// Whether the first step is in vain, if it is time to look: `expected_rows` are all the fragment gets, if known.
    fn look(&mut self, expected_rows: Option<u64>) -> Option<bool> {
        if self.rows < self.next_look {
            return None;
        }
        self.next_look = self.rows + self.rows.min(LONGEST_WAIT);
        let groups = (self.groups.len() as u64) << self.bits;
        let (rows_before, groups_before) = std::mem::replace(&mut self.before, (self.rows, groups));
        // of the rows since the last look, those that made a new group
        let new = groups.saturating_sub(groups_before) as f64 / (self.rows - rows_before) as f64;
        // rows of a group that has many are not in the sample, or all of them are
        let few = (self.sampled << self.bits) as f64 / self.rows as f64;
        // as many again where the estimate is missing or was too low
        let all_rows = expected_rows
            .filter(|&expected| expected >= self.rows)
            .unwrap_or(self.rows * 2);
        let left = few.min(1.0)
            * part_left(
                self.groups.len() as u64,
                self.sampled,
                all_rows as f64 / self.rows as f64,
            );
        Some(new >= SKIPPED_FROM && left >= SKIPPED_FROM)
    }
}

/// Which part of the rows is left when `times` as many as `rows` are grouped, if those have `groups` groups and each
/// row is of any group with the same chance: `x` rows for each group there is leave `(1 - e^-x) / x` of them.
fn part_left(groups: u64, rows: u64, times: f64) -> f64 {
    let left = |x: f64| if x < 1e-9 { 1.0 } else { -(-x).exp_m1() / x };
    if rows == 0 {
        return 0.0;
    }
    let part = groups as f64 / rows as f64;
    // `left` falls from 1; at `1 / part` it is below `part`
    let (mut low, mut high) = (0.0, 1.0 / part);
    for _ in 0..50 {
        let middle = (low + high) / 2.0;
        match left(middle) > part {
            true => low = middle,
            false => high = middle,
        }
    }
    left(low * times)
}

/// What the threads do with their rows: count and group them, count and send them, or group them from now on.
const MEASURING: u8 = 0;
const SKIPPING: u8 = 1;
const GROUPING: u8 = 2;

/// The first step of an aggregate, which threads leave out where it is in vain. To the plan it is that aggregate: its
/// name, its input and its rows, but those that skipped it.
#[derive(Debug)]
pub struct PhysicalSkipAggregate {
    aggregate: Box<dyn PhysicalOperator>,
    step: FirstStep,
    /// the exchange above, for the rows that skip the aggregate; the sink above tells it that they are all there
    direct: PhysicalExchangeSink,
    rule: SkipRule,
    mode: AtomicU8,
    sample: Mutex<GroupSample>,
    /// the sample's bits, for threads to pick rows by
    bits: AtomicU32,
    skipped: AtomicU64,
    /// what a pipeline on one thread has
    serial: Mutex<ThreadSample>,
}

/// The rows a thread counted that are not in the sample yet.
#[derive(Debug, Default)]
struct ThreadSample {
    rows: u64,
    hashes: Vec<u64>,
    chunks: usize,
}

/// The state of a thread.
struct LocalSkip {
    aggregate: LocalSinkState,
    direct: LocalSinkState,
    sample: ThreadSample,
}

impl PhysicalSkipAggregate {
    fn new(aggregate: Box<dyn PhysicalOperator>, step: FirstStep, direct: PhysicalExchangeSink) -> Self {
        let rule = rule();
        let first_look = match rule {
            SkipRule::Measured(rows) => rows,
            SkipRule::EveryOther => u64::MAX,
        };
        Self {
            aggregate,
            step,
            direct,
            rule,
            mode: AtomicU8::new(MEASURING),
            sample: Mutex::new(GroupSample::new(first_look)),
            bits: AtomicU32::new(FIRST_BITS),
            skipped: AtomicU64::new(0),
            serial: Mutex::default(),
        }
    }

    /// The rows of `chunk` as they go straight into the exchange, with the hashes of their groups, if they do. Counts
    /// them.
    fn skips(&self, chunk: &DataChunk, sample: &mut ThreadSample) -> Result<Option<(DataChunk, Vector)>> {
        // totals of groups that a scan made are not rows
        let mode = self.mode.load(Ordering::Relaxed);
        if mode == GROUPING || chunk.is_empty() || GroupTotals::of(chunk).is_some() {
            return Ok(None);
        }
        if self.rule == SkipRule::EveryOther {
            sample.chunks += 1;
            if sample.chunks.is_multiple_of(2) {
                return Ok(None);
            }
        }
        let count = chunk.len();
        let columns = self.step.group_columns(chunk)?;
        let hashes = hashes_of(&columns, count)?;
        let mode = match self.rule {
            SkipRule::EveryOther => SKIPPING,
            SkipRule::Measured(_) => {
                self.count(&hashes.data::<u64>()[..count], sample);
                // as it was before these rows: they are of the last look at most
                mode
            }
        };
        if mode != SKIPPING {
            return Ok(None);
        }
        self.skipped.fetch_add(count as u64, Ordering::Relaxed);
        Ok(Some((self.step.each_row(columns, chunk)?, hashes)))
    }

    /// Adds the rows with `hashes` to those the thread counted, and those to the sample once they are enough.
    fn count(&self, hashes: &[u64], of_thread: &mut ThreadSample) {
        let bits = self.bits.load(Ordering::Relaxed);
        of_thread.rows += hashes.len() as u64;
        of_thread
            .hashes
            .extend(hashes.iter().filter(|&&hash| GroupSample::passes(hash, bits)));
        let at_once = match self.rule {
            SkipRule::Measured(first) => first.min(ROWS_AT_ONCE),
            SkipRule::EveryOther => ROWS_AT_ONCE,
        };
        if of_thread.rows < at_once {
            return;
        }
        let mut sample = self.sample.lock();
        sample.add(of_thread.rows, &of_thread.hashes);
        of_thread.rows = 0;
        of_thread.hashes.clear();
        self.bits.store(sample.bits, Ordering::Relaxed);
        // threads that still counted when another found that rows combine don't change that
        if self.mode.load(Ordering::Relaxed) != GROUPING
            && let Some(in_vain) = sample.look(self.step.expected_rows)
        {
            let mode = if in_vain { SKIPPING } else { GROUPING };
            self.mode.store(mode, Ordering::Relaxed);
            if mode == GROUPING {
                sample.groups = HashMap::default();
            }
        }
    }
}

fn local_of(local: &mut LocalSinkState) -> &mut LocalSkip {
    local.downcast_mut().expect("the state of a skipped aggregate")
}

impl PhysicalOperator for PhysicalSkipAggregate {
    fn name(&self) -> &'static str {
        self.aggregate.name()
    }
    fn explain_details(&self) -> Vec<String> {
        let mut details = self.aggregate.explain_details();
        // of this copy of the fragment, once it ran
        let skipped = self.skipped.load(Ordering::Relaxed);
        if skipped > 0 {
            details.push(format!("Sent Ungrouped: {skipped} rows"));
        }
        details
    }
    fn rows_ungrouped(&self) -> u64 {
        self.skipped.load(Ordering::Relaxed)
    }
    fn types(&self) -> &[LogicalType] {
        self.aggregate.types()
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        self.aggregate.children()
    }
    fn external_input(&self) -> ExternalInput {
        self.aggregate.external_input()
    }

    fn is_sink(&self) -> bool {
        true
    }
    fn sink_child(&self) -> usize {
        self.aggregate.sink_child()
    }
    fn begin_sink(&self) -> Result<()> {
        self.aggregate.begin_sink()
    }
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let skipped = self.skips(chunk, &mut self.serial.lock())?;
        match skipped {
            Some((rows, _)) => self.direct.sink(&rows),
            None => self.aggregate.sink(chunk),
        }
    }
    fn parallel_sink(&self) -> bool {
        self.aggregate.parallel_sink()
    }
    fn sink_threads(&self, threads: usize) -> usize {
        self.aggregate.sink_threads(threads)
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(LocalSkip {
            aggregate: self.aggregate.local_sink_state(),
            direct: self.direct.local_sink_state(),
            sample: ThreadSample::default(),
        })
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        let local = local_of(local);
        match self.skips(chunk, &mut local.sample)? {
            Some((rows, hashes)) => self.direct.sink_hashed(&mut local.direct, &rows, &hashes),
            None => self.aggregate.sink_local(&mut local.aggregate, batch, chunk),
        }
    }
    fn batch_done_local(&self, local: &mut LocalSinkState, batch: usize) -> Result<()> {
        self.aggregate.batch_done_local(&mut local_of(local).aggregate, batch)
    }
    fn pause_local(&self, local: &mut LocalSinkState) -> bool {
        let local = local_of(local);
        // both are asked, as asking clears the request
        let aggregate = self.aggregate.pause_local(&mut local.aggregate);
        self.direct.pause_local(&mut local.direct) || aggregate
    }
    fn wait_resume(&self) -> Result<()> {
        self.aggregate.wait_resume()?;
        self.direct.wait_resume()
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        let local = *local.downcast::<LocalSkip>().expect("the state of a skipped aggregate");
        self.direct.combine_local(local.direct)?;
        self.aggregate.combine_local(local.aggregate)
    }
    fn finish_input(&self, input: usize) -> Result<()> {
        self.aggregate.finish_input(input)
    }
    fn finalize(&self) -> Result<()> {
        self.direct.flush_serial()?;
        self.aggregate.finalize()
    }

    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        self.aggregate.source_state()
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        self.aggregate.get_data(state)
    }
    fn push_data(
        &self,
        state: &mut SourceState,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Option<Result<bool>> {
        self.aggregate.push_data(state, emit)
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        self.aggregate.parallel_source()
    }
    fn source_threads(&self, state: &SharedSourceState, threads: usize) -> usize {
        self.aggregate.source_threads(state, threads)
    }
    fn open_ended(&self, state: &SharedSourceState) -> bool {
        self.aggregate.open_ended(state)
    }
    fn parallel_morsel(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<bool> {
        self.aggregate.parallel_morsel(state, index, emit)
    }
    fn lone_source(&self) -> Option<(SharedSourceState, usize)> {
        self.aggregate.lone_source()
    }
    fn parallel_chunk(&self, state: &SharedSourceState, index: usize) -> Result<Option<DataChunk>> {
        self.aggregate.parallel_chunk(state, index)
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        self.aggregate.parallel_chunks(state, index, emit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a fragment of `rows` rows, of groups `group(row)`, does at the end, and how many rows skipped the step.
    fn run(rows: u64, expected: Option<u64>, group: impl Fn(u64) -> u64) -> (u8, u64) {
        let mut sample = GroupSample::new(FIRST_LOOK);
        let (mut mode, mut skipped) = (MEASURING, 0);
        for start in (0..rows).step_by(ROWS_AT_ONCE as usize) {
            let hashes: Vec<u64> = (start..start + ROWS_AT_ONCE)
                .map(|row| pintaildb_common::hash::murmur64(group(row)))
                .collect();
            if mode == SKIPPING {
                skipped += ROWS_AT_ONCE;
            }
            sample.add(ROWS_AT_ONCE, &hashes);
            assert!(sample.groups.len() <= SAMPLED_GROUPS);
            if mode != GROUPING
                && let Some(in_vain) = sample.look(expected)
            {
                mode = if in_vain { SKIPPING } else { GROUPING };
            }
        }
        (mode, skipped)
    }

    fn scrambled(row: u64) -> u64 {
        pintaildb_common::hash::murmur64(row ^ 0x5bd1_e995)
    }

    const ROWS: u64 = 1 << 23;

    #[test]
    fn rows_that_do_not_combine_skip_the_step() {
        assert_eq!(run(ROWS, Some(ROWS), |row| row), (SKIPPING, ROWS - FIRST_LOOK));
        // without an estimate, and with one far too low
        assert_eq!(run(ROWS, None, |row| row).0, SKIPPING);
        assert_eq!(run(ROWS, Some(10), |row| row).0, SKIPPING);
        // some groups have two rows
        assert_eq!(run(ROWS, Some(ROWS), |row| scrambled(row) % (ROWS * 4)).0, SKIPPING);
    }

    #[test]
    fn rows_that_combine_are_grouped_from_the_first_look_on() {
        for groups in [1, 4, 1_000, 100_000, 1_000_000] {
            assert_eq!(
                run(ROWS, Some(ROWS), |row| scrambled(row) % groups),
                (GROUPING, 0),
                "{groups} groups"
            );
        }
        // rows next to each other are of a group
        assert_eq!(run(ROWS, Some(ROWS), |row| row / 4), (GROUPING, 0));
        // half of the rows are of one group
        assert_eq!(
            run(ROWS, Some(ROWS), |row| if row % 2 == 0 { 7 } else { row }),
            (GROUPING, 0)
        );
        // the rows seen first are nearly all of different groups, but the estimate tells that there are many more
        assert_eq!(
            run(ROWS, Some(ROWS * 100), |row| scrambled(row) % 20_000_000),
            (GROUPING, 0)
        );
    }

    #[test]
    fn rows_that_start_to_combine_go_back_to_the_step() {
        // the groups come in turn, so that the first rows are all of different ones
        let (mode, skipped) = run(ROWS, Some(ROWS), |row| row % 1_000_000);
        assert_eq!(mode, GROUPING);
        assert!(skipped <= 2 * FIRST_LOOK * 2, "{skipped} rows skipped");
        let (mode, _) = run(ROWS, Some(ROWS), |row| if row < ROWS / 4 { row } else { row % 5 });
        assert_eq!(mode, GROUPING);
    }

    #[test]
    fn the_part_left_follows_the_number_of_groups() {
        assert_eq!(part_left(0, 0, 2.0), 0.0);
        assert_eq!(part_left(1000, 1000, 100.0), 1.0);
        // as many rows as there are groups leave 63% of them, and twice as many 43%
        let left = part_left(632_121, 1_000_000, 1.0);
        assert!((left - 0.632).abs() < 0.001, "{left}");
        let left = part_left(632_121, 1_000_000, 2.0);
        assert!((left - 0.432).abs() < 0.001, "{left}");
        assert!(part_left(4, 1_000_000, 10.0) < 1e-5);
    }
}
