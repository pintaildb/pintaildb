// Ported from cpp-baseline/src/execution/operator/join/physical_asof_join.cpp @ rust-port-baseline
//
//! `PhysicalAsOfJoin`: each left row meets the closest right row with equal keys on the right side of the inequality.
//!
//! The right side is the build: threads sink it at once, each numbering the distinct keys it meets and keeping the
//! word of each row's order key (an integer as it is, other types by their rank, as the range joins do:
//! [`RangeWords`]). The build then becomes one set of columns, and the order words and rows of each key are sorted, a
//! key per task. Threads probe at once: a binary search in the rows of a left row's key finds the closest one, and the
//! output gathers the right columns by the rows found. C++ sorts and merges both sides by partition instead of looking
//! up each left row; the rows come out in another order.

use super::expression_executor::execute;
use super::join::{RangeWords, direct_words, key_words, ordered_words_of, rank_word};
use super::physical::{
    LocalSinkState, OperatorResult, OperatorState, PhysicalOperator, SourceState, check_buffered_rows,
    parallel_expression,
};
use crate::planner::expression::BoundExpr;
use crate::planner::logical::JoinCondition;
use parking_lot::Mutex;
use pintaildb_common::sort_key::{KeyHasher, RowKey, RowKeyBuffer, create_row_key_buffer, create_row_keys};
use pintaildb_common::types::LogicalType;
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_parser::ast::{ComparisonOp, JoinType};
use std::collections::HashMap;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// The number of each distinct key.
type KeyGroups = HashMap<Vec<u8>, u32, std::hash::BuildHasherDefault<KeyHasher>>;

/// The key of a row that can match nothing: a NULL key or order.
const NO_GROUP: u32 = u32::MAX;

/// How many build rows it takes to put them together on more than one thread.
const MIN_PARALLEL_ROWS: usize = 16_384;

/// `PhysicalAsOfJoin`: each left row meets the closest right row with equal `conditions`, on the
/// right side of the inequality, of the ones `predicate` lets through.
#[derive(Debug)]
pub struct PhysicalAsOfJoin {
    pub types: Vec<LogicalType>,
    pub join_type: JoinType,
    pub conditions: Vec<JoinCondition>,
    /// left `op` right
    pub inequality: (BoundExpr, ComparisonOp, BoundExpr),
    pub predicate: Option<BoundExpr>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    /// the build as threads hand it over
    sink: Mutex<AsOfSink>,
    /// the build once it is done
    table: OnceLock<AsOfTable>,
}

/// The build rows a thread sank, or all of them once threads handed theirs over.
#[derive(Debug, Default)]
struct AsOfSink {
    chunks: Vec<DataChunk>,
    count: usize,
    /// the number of each distinct key
    groups: KeyGroups,
    /// the key of each row, [`NO_GROUP`] for one that can match nothing
    group: Vec<u32>,
    /// the order word of each row ([`RangeWords::Direct`]), 0 where it has none
    orders: Vec<u64>,
    /// the sort key of each row's order where it is not an integer, empty for a row that can match nothing
    order_keys: Vec<RowKey>,
}

/// The finished build side.
#[derive(Debug)]
struct AsOfTable {
    /// the build rows, as one set of columns
    columns: Vec<Vector>,
    count: usize,
    groups: KeyGroups,
    /// the rows of group `g` at `offsets[g]..offsets[g + 1]` of `orders` and `rows`, by order word and row
    offsets: Vec<usize>,
    orders: Vec<u64>,
    rows: Vec<u32>,
    words: RangeWords,
    /// RIGHT and FULL: whether each build row found a match
    matched: Vec<AtomicBool>,
}

impl PhysicalAsOfJoin {
    pub fn new(
        types: Vec<LogicalType>,
        join_type: JoinType,
        conditions: Vec<JoinCondition>,
        inequality: (BoundExpr, ComparisonOp, BoundExpr),
        predicate: Option<BoundExpr>,
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        Self {
            types,
            join_type,
            conditions,
            inequality,
            predicate,
            children,
            sink: Mutex::default(),
            table: OnceLock::new(),
        }
    }

    /// Whether order keys are integers of one physical type on both sides, whose values are their words.
    fn direct_orders(&self) -> bool {
        direct_words(&self.inequality.0.return_type, &self.inequality.2.return_type)
    }

    /// The key of each row of `chunk` for one side as bytes into `buffer`, `None` where a key column that is not
    /// null-safe is NULL; with no conditions, every row has the empty key.
    fn keys(&self, chunk: &DataChunk, left: bool) -> Result<(RowKeyBuffer, Vec<bool>)> {
        let count = chunk.len();
        let vectors = self
            .conditions
            .iter()
            .map(|c| execute(if left { &c.left } else { &c.right }, chunk))
            .collect::<Result<Vec<_>>>()?;
        let references: Vec<&Vector> = vectors.iter().collect();
        let buffer = create_row_key_buffer(&references, count)?;
        let mut valid = vec![true; count];
        for (condition, vector) in self.conditions.iter().zip(&vectors) {
            if condition.null_safe() {
                continue;
            }
            let unified = vector.to_unified(count);
            if unified.validity.all_valid() {
                continue;
            }
            for (row, valid) in valid.iter_mut().enumerate() {
                *valid &= unified.is_valid(row);
            }
        }
        Ok((buffer, valid))
    }

    fn sink_into(&self, local: &mut AsOfSink, chunk: &DataChunk) -> Result<()> {
        let count = chunk.len();
        let (keys, mut valid) = self.keys(chunk, false)?;
        let order = execute(&self.inequality.2, chunk)?;
        let direct = self.direct_orders();
        if direct {
            let words = ordered_words_of(&order, count);
            for (valid, word) in valid.iter_mut().zip(&words) {
                *valid &= word.is_some();
            }
            local.orders.extend(words.iter().map(|w| w.unwrap_or(0)));
        } else {
            let unified = order.to_unified(count);
            let order_keys = create_row_keys(&[&order], count)?;
            for (row, key) in order_keys.into_iter().enumerate() {
                valid[row] &= unified.is_valid(row);
                local
                    .order_keys
                    .push(if valid[row] { key } else { RowKey::from_bytes(&[]) });
            }
            local.orders.extend(std::iter::repeat_n(0, count));
        }
        for (row, &valid) in valid.iter().enumerate() {
            let group = if valid {
                let key = keys.get(row).0;
                match local.groups.get(key) {
                    Some(&group) => group,
                    None => {
                        let group = local.groups.len() as u32;
                        local.groups.insert(key.to_vec(), group);
                        group
                    }
                }
            } else {
                NO_GROUP
            };
            local.group.push(group);
        }
        local.count += count;
        local.chunks.push(chunk.clone());
        check_buffered_rows(self.children[1].types(), local.count)
    }

    fn combine(&self, local: AsOfSink) -> Result<()> {
        let mut sink = self.sink.lock();
        let sink = &mut *sink;
        let mut renumber = vec![NO_GROUP; local.groups.len()];
        for (key, group) in local.groups {
            let next = sink.groups.len() as u32;
            renumber[group as usize] = *sink.groups.entry(key).or_insert(next);
        }
        sink.group.extend(
            local
                .group
                .iter()
                .map(|&g| if g == NO_GROUP { NO_GROUP } else { renumber[g as usize] }),
        );
        sink.orders.extend(local.orders);
        sink.order_keys.extend(local.order_keys);
        sink.chunks.extend(local.chunks);
        sink.count += local.count;
        check_buffered_rows(self.children[1].types(), sink.count)
    }

    fn table(&self) -> &AsOfTable {
        self.table
            .get()
            .expect("the ASOF join's build side is finished before the probe")
    }

    /// The position in its group of the closest row of each search, of the rows whose order is on the right side of
    /// the inequality.
    fn closest(&self, orders: &[u64], searches: &mut [Search]) {
        match self.inequality.1 {
            ComparisonOp::GreaterThanOrEqual | ComparisonOp::LessThan => {
                partition_points(orders, searches, |order, key| order <= key);
            }
            _ => partition_points(orders, searches, |order, key| order < key),
        }
    }

    /// The position the partition point `point` of a group of `len` rows makes the closest one, if there is one.
    fn closest_position(&self, point: usize, len: usize) -> Option<usize> {
        match self.inequality.1 {
            ComparisonOp::GreaterThanOrEqual | ComparisonOp::GreaterThan => point.checked_sub(1),
            _ => (point < len).then_some(point),
        }
    }

    /// The next candidate after `position` in a group of `len` rows, moving away from the left row's order.
    fn next_candidate(&self, position: usize, len: usize) -> Option<usize> {
        match self.inequality.1 {
            ComparisonOp::GreaterThanOrEqual | ComparisonOp::GreaterThan => position.checked_sub(1),
            _ => (position + 1 < len).then_some(position + 1),
        }
    }

    /// The build rows listed in `rows` as columns, NULL where a row is `None`.
    fn gather(table: &AsOfTable, rows: &[Option<u32>]) -> Vec<Vector> {
        let count = rows.len();
        let sel = SelectionVector::from_vec(rows.iter().map(|r| r.unwrap_or(0)).collect());
        let any_null = rows.iter().any(Option::is_none);
        table
            .columns
            .iter()
            .map(|source| {
                if table.count == 0 {
                    return Vector::constant_null(source.logical_type().clone());
                }
                let mut column = Vector::new(source.logical_type().clone(), count.max(1));
                column.copy_from(source, &sel, count, 0, StringCopy::Deep);
                if any_null {
                    for (row, found) in rows.iter().enumerate() {
                        if found.is_none() {
                            column.set_null(row, true);
                        }
                    }
                }
                column
            })
            .collect()
    }

    /// The rows of `input` with the build rows `found` of the ones in `left`, as `predicate` sees them.
    fn pairs(&self, input: &DataChunk, left: &[u32], right: &[Option<u32>]) -> DataChunk {
        let mut chunk = input.clone();
        chunk.slice(&SelectionVector::from_vec(left.to_vec()), left.len());
        let mut columns = chunk.columns().to_vec();
        columns.extend(Self::gather(self.table(), right));
        DataChunk::from_columns(columns, left.len())
    }

    /// With a predicate: walks the candidates of each row in `found`, closest first, to the first that `predicate`
    /// lets through, a batch of rows at a time.
    fn refine(&self, input: &DataChunk, groups: &[u32], found: &mut [Option<usize>]) -> Result<()> {
        let Some(predicate) = &self.predicate else {
            return Ok(());
        };
        let table = self.table();
        let mut pending: Vec<u32> = (0..found.len() as u32)
            .filter(|&r| found[r as usize].is_some())
            .collect();
        while !pending.is_empty() {
            let right: Vec<Option<u32>> = pending
                .iter()
                .map(|&r| {
                    let start = table.offsets[groups[r as usize] as usize];
                    Some(table.rows[start + found[r as usize].expect("a candidate")])
                })
                .collect();
            let chunk = self.pairs(input, &pending, &right);
            let result = super::expression_executor::as_join_condition(|| execute(predicate, &chunk))?;
            let unified = result.to_unified(pending.len());
            let data = unified.data::<bool>();
            let mut next = Vec::new();
            for (at, &row) in pending.iter().enumerate() {
                let index = unified.sel.get(at);
                if unified.validity.is_valid(index) && data[index] {
                    continue;
                }
                let group = groups[row as usize] as usize;
                let len = table.offsets[group + 1] - table.offsets[group];
                let position = found[row as usize].expect("a candidate");
                found[row as usize] = self.next_candidate(position, len);
                if found[row as usize].is_some() {
                    next.push(row);
                }
            }
            pending = next;
        }
        Ok(())
    }
}

/// A binary search for `key` in the `len` orders from `at` on, for input row `row`.
#[derive(Debug, Clone, Copy)]
struct Search {
    key: u64,
    at: usize,
    len: usize,
    row: usize,
}

/// Moves `at` of each of `searches` to the first of its orders, ascending, that is not `before` its key, or to their
/// end. All searches take a step before any takes the next: a step waits for an order that is seldom in the caches,
/// and the processor waits for those of many searches at once.
fn partition_points(orders: &[u64], searches: &mut [Search], before: impl Fn(u64, u64) -> bool) {
    let longest = searches.iter().map(|s| s.len).max().unwrap_or(0);
    let mut left = longest;
    while left > 0 {
        for search in searches.iter_mut() {
            if search.len == 0 {
                continue;
            }
            let step = search.len.div_ceil(2);
            let skip = before(orders[search.at + step - 1], search.key);
            // without a branch, which would be guessed wrong half the time
            search.at += step * usize::from(skip);
            search.len -= step;
        }
        left /= 2;
    }
}

/// Copies `chunks`, `count` rows in all, into one set of columns of `types`, a column per thread when there are many.
fn concatenate(types: &[LogicalType], chunks: &[DataChunk], count: usize) -> Vec<Vector> {
    let copy = |column: usize| {
        let mut target = Vector::new(types[column].clone(), count.max(1));
        let mut offset = 0;
        for chunk in chunks {
            target.copy_range_from(&chunk.columns()[column], 0, chunk.len(), offset, StringCopy::Reference);
            offset += chunk.len();
        }
        target
    };
    if count < MIN_PARALLEL_ROWS || types.len() < 2 || super::temporary::current().threads() < 2 {
        return (0..types.len()).map(copy).collect();
    }
    let copy = &copy;
    super::workers::run_all((0..types.len()).map(|column| move || copy(column)).collect())
}

/// Sorts each group's `(order, row)` pairs, split at `offsets`, on as many tasks as the query has threads.
fn sort_groups(pairs: &mut [(u64, u32)], offsets: &[usize]) {
    let threads = if pairs.len() < MIN_PARALLEL_ROWS {
        1
    } else {
        super::temporary::current().threads().max(1)
    };
    let mut slices: Vec<&mut [(u64, u32)]> = Vec::with_capacity(offsets.len());
    let mut rest = pairs;
    for window in offsets.windows(2) {
        let (group, tail) = rest.split_at_mut(window[1] - window[0]);
        slices.push(group);
        rest = tail;
    }
    if threads < 2 || slices.len() < 2 {
        for group in slices {
            group.sort_unstable();
        }
        return;
    }
    // tasks of about equal rows
    let per_task = pairs_len(&slices).div_ceil(threads).max(1);
    let mut tasks: Vec<Vec<&mut [(u64, u32)]>> = vec![Vec::new()];
    let mut size = 0;
    for group in slices {
        if size >= per_task {
            tasks.push(Vec::new());
            size = 0;
        }
        size += group.len();
        tasks.last_mut().expect("a task").push(group);
    }
    super::workers::run_all(
        tasks
            .into_iter()
            .map(|groups| {
                move || {
                    for group in groups {
                        group.sort_unstable();
                    }
                }
            })
            .collect(),
    );
}

fn pairs_len(slices: &[&mut [(u64, u32)]]) -> usize {
    slices.iter().map(|s| s.len()).sum()
}

impl PhysicalOperator for PhysicalAsOfJoin {
    fn explain_details(&self) -> Vec<String> {
        vec![format!("Join Type: {}", self.join_type.name())]
    }
    fn name(&self) -> &'static str {
        "ASOF_JOIN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn is_sink(&self) -> bool {
        true
    }
    fn sink_child(&self) -> usize {
        1
    }
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let mut local = AsOfSink::default();
        self.sink_into(&mut local, chunk)?;
        self.combine(local)
    }
    fn parallel_sink(&self) -> bool {
        self.conditions.iter().all(|c| parallel_expression(&c.right)) && parallel_expression(&self.inequality.2)
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(AsOfSink::default())
    }
    fn sink_local(&self, local: &mut LocalSinkState, _batch: usize, chunk: &DataChunk) -> Result<()> {
        let local: &mut AsOfSink = local.downcast_mut().expect("ASOF join local state");
        self.sink_into(local, chunk)
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        let local = *local.downcast::<AsOfSink>().expect("ASOF join local state");
        self.combine(local)
    }
    fn finalize(&self) -> Result<()> {
        let sink = std::mem::take(&mut *self.sink.lock());
        let AsOfSink {
            chunks,
            count,
            groups,
            group,
            mut orders,
            order_keys,
        } = sink;
        let words = if self.direct_orders() {
            RangeWords::Direct
        } else {
            let mut distinct: Vec<RowKey> = order_keys
                .iter()
                .zip(&group)
                .filter(|(_, g)| **g != NO_GROUP)
                .map(|(k, _)| k.clone())
                .collect();
            distinct.sort_unstable_by(|a, b| a.as_bytes().cmp(b.as_bytes()));
            distinct.dedup_by(|a, b| a.as_bytes() == b.as_bytes());
            for ((order, key), g) in orders.iter_mut().zip(&order_keys).zip(&group) {
                if *g != NO_GROUP {
                    *order = rank_word(&distinct, key.as_bytes());
                }
            }
            RangeWords::Ranks(distinct)
        };
        drop(order_keys);
        // the rows of each group, by a counting sort, then sorted by order and row within it
        let mut offsets = vec![0usize; groups.len() + 1];
        for &g in &group {
            if g != NO_GROUP {
                offsets[g as usize + 1] += 1;
            }
        }
        for g in 0..groups.len() {
            offsets[g + 1] += offsets[g];
        }
        let mut next = offsets.clone();
        let mut pairs = vec![(0u64, 0u32); offsets[groups.len()]];
        for (row, (&g, &order)) in group.iter().zip(&orders).enumerate() {
            if g != NO_GROUP {
                pairs[next[g as usize]] = (order, row as u32);
                next[g as usize] += 1;
            }
        }
        drop(group);
        drop(orders);
        sort_groups(&mut pairs, &offsets);
        let (orders, rows) = pairs.into_iter().unzip();
        let columns = concatenate(self.children[1].types(), &chunks, count);
        let matched = if matches!(self.join_type, JoinType::Right | JoinType::Outer) {
            (0..count).map(|_| AtomicBool::new(false)).collect()
        } else {
            Vec::new()
        };
        self.table
            .set(AsOfTable {
                columns,
                count,
                groups,
                offsets,
                orders,
                rows,
                words,
                matched,
            })
            .map_err(|_| Error::new(ErrorKind::Internal, "an ASOF join build side was finished twice"))
    }
    fn parallel_operator(&self) -> bool {
        self.conditions.iter().all(|c| parallel_expression(&c.left))
            && parallel_expression(&self.inequality.0)
            && self.predicate.as_ref().is_none_or(parallel_expression)
    }
    fn operator_state(&self) -> OperatorState {
        Box::new(())
    }
    fn execute_stateful(&self, input: &DataChunk, _state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let table = self.table();
        let count = input.len();
        let (keys, valid) = self.keys(input, true)?;
        let order = execute(&self.inequality.0, input)?;
        let words = key_words(&order, count, &table.words)?;
        let mut groups = vec![NO_GROUP; count];
        let mut found: Vec<Option<usize>> = vec![None; count];
        let mut searches = Vec::with_capacity(count);
        for row in 0..count {
            let (true, Some(key)) = (valid[row], words[row]) else {
                continue;
            };
            let Some(&group) = table.groups.get(keys.get(row).0) else {
                continue;
            };
            groups[row] = group;
            let (start, end) = (table.offsets[group as usize], table.offsets[group as usize + 1]);
            searches.push(Search {
                key,
                at: start,
                len: end - start,
                row,
            });
        }
        self.closest(&table.orders, &mut searches);
        for search in &searches {
            let group = groups[search.row] as usize;
            let (start, end) = (table.offsets[group], table.offsets[group + 1]);
            found[search.row] = self.closest_position(search.at - start, end - start);
        }
        self.refine(input, &groups, &mut found)?;
        let right_rows: Vec<Option<u32>> = found
            .iter()
            .zip(&groups)
            .map(|(position, &group)| position.map(|p| table.rows[table.offsets[group as usize] + p]))
            .collect();
        if !table.matched.is_empty() {
            for row in right_rows.iter().flatten() {
                table.matched[*row as usize].store(true, Ordering::Relaxed);
            }
        }
        let keep_all = matches!(self.join_type, JoinType::Left | JoinType::Outer);
        let (left, right): (Vec<u32>, Vec<Option<u32>>) = if keep_all {
            ((0..count as u32).collect(), right_rows)
        } else {
            right_rows
                .into_iter()
                .enumerate()
                .filter_map(|(row, found)| found.map(|f| (row as u32, Some(f))))
                .unzip()
        };
        let output = if left.len() == count {
            let mut columns = input.columns().to_vec();
            columns.extend(Self::gather(table, &right));
            DataChunk::from_columns(columns, count)
        } else {
            self.pairs(input, &left, &right)
        };
        Ok((output, OperatorResult::NeedMoreInput))
    }
    fn has_unmatched_source(&self) -> bool {
        matches!(self.join_type, JoinType::Right | JoinType::Outer)
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let next = state.downcast_mut::<usize>().expect("join source state");
        let table = self.table();
        let mut rows = Vec::new();
        while *next < table.count && rows.len() < STANDARD_VECTOR_SIZE {
            if !table.matched[*next].load(Ordering::Relaxed) {
                rows.push(Some(*next as u32));
            }
            *next += 1;
        }
        if rows.is_empty() {
            return Ok(None);
        }
        let mut columns: Vec<Vector> = self.children[0]
            .types()
            .iter()
            .map(|t| Vector::constant_null(t.clone()))
            .collect();
        columns.extend(Self::gather(table, &rows));
        Ok(Some(DataChunk::from_columns(columns, rows.len())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn searches_find_partition_points() {
        for len in 0..70usize {
            let orders: Vec<u64> = (0..len as u64).map(|i| i / 3 * 2).collect();
            let start = len / 4;
            let searches: Vec<Search> = (0..60)
                .map(|row| Search {
                    key: row as u64,
                    at: start,
                    len: (len - start).saturating_sub(row % 5),
                    row,
                })
                .collect();
            let (mut equal, mut below) = (searches.clone(), searches.clone());
            partition_points(&orders, &mut equal, |order, key| order <= key);
            partition_points(&orders, &mut below, |order, key| order < key);
            for ((search, equal), below) in searches.iter().zip(equal).zip(below) {
                let slice = &orders[start..start + search.len];
                assert_eq!(equal.at - start, slice.partition_point(|&o| o <= search.key));
                assert_eq!(below.at - start, slice.partition_point(|&o| o < search.key));
            }
        }
    }
}
