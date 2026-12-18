// Ported from cpp-baseline/src/execution/operator/join/{physical_asof_join,physical_positional_join}.cpp
// and the MARK handling of physical_hash_join.cpp @ rust-port-baseline
//
//! The joins that are not about pairs of equal keys: ASOF, POSITIONAL and MARK. They keep the
//! right side's rows. ASOF and MARK work row by row: the morsel-wise versions come with Phase 8.

use super::expression_executor::execute;
use super::join::PhysicalJoin;
use super::physical::{
    OperatorResult, OperatorState, PhysicalEmptyResult, PhysicalOperator, SourceState, check_buffered_rows, group_keys,
};
use super::result_collection::{Gatherer, ResultCollection};
use super::temporary::{Buffered, OperatorMemory};
use crate::execution::LocalSinkState;
use crate::planner::expression::BoundExpr;
use crate::planner::logical::JoinCondition;
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::sort_key::{RowKeySet, create_row_keys};
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::{DataChunk, SelectionVector, StringCopy, Vector};
use pintaildb_common::{Result, STANDARD_VECTOR_SIZE};
use pintaildb_parser::ast::{ComparisonOp, JoinType};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

fn row_values(chunk: &DataChunk, row: usize) -> Vec<Value> {
    chunk.columns().iter().map(|c| c.get_value(row)).collect()
}

fn nulls(types: &[LogicalType]) -> Vec<Value> {
    types.iter().map(|t| Value::null(t.clone())).collect()
}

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
    pub build: Mutex<AsOfBuild>,
}

#[derive(Debug, Default)]
pub struct AsOfBuild {
    rows: Vec<Vec<Value>>,
    /// per key, the order key and row of the rows that can match, sorted
    groups: HashMap<Vec<u8>, Vec<(Vec<u8>, u32)>>,
    matched: Vec<bool>,
}

impl PhysicalAsOfJoin {
    /// The key of each row, `None` when a key column that is not null-safe is NULL.
    fn keys(&self, chunk: &DataChunk, left: bool) -> Result<Vec<Option<Vec<u8>>>> {
        if self.conditions.is_empty() {
            return Ok(vec![Some(Vec::new()); chunk.len()]);
        }
        let vectors = self
            .conditions
            .iter()
            .map(|c| execute(if left { &c.left } else { &c.right }, chunk))
            .collect::<Result<Vec<_>>>()?;
        let references: Vec<&Vector> = vectors.iter().collect();
        let keys = group_keys(&references, chunk.len())?;
        let checked: Vec<_> = self
            .conditions
            .iter()
            .zip(&vectors)
            .filter(|(c, _)| !c.null_safe())
            .map(|(_, v)| v.to_unified(chunk.len()))
            .collect();
        Ok(keys
            .into_iter()
            .enumerate()
            .map(|(row, key)| checked.iter().all(|u| u.is_valid(row)).then_some(key))
            .collect())
    }

    fn order_keys(&self, chunk: &DataChunk, expr: &BoundExpr) -> Result<Vec<Option<Vec<u8>>>> {
        let vector = execute(expr, chunk)?;
        let keys = group_keys(&[&vector], chunk.len())?;
        let unified = vector.to_unified(chunk.len());
        Ok(keys
            .into_iter()
            .enumerate()
            .map(|(row, key)| unified.is_valid(row).then_some(key))
            .collect())
    }

    /// The right rows `left_key` can pair with, closest first.
    fn candidates<'b>(&self, group: &'b [(Vec<u8>, u32)], key: &[u8]) -> Box<dyn Iterator<Item = u32> + 'b> {
        let (_, op, _) = &self.inequality;
        match op {
            ComparisonOp::GreaterThanOrEqual => {
                let end = group.partition_point(|e| e.0.as_slice() <= key);
                Box::new(group[..end].iter().rev().map(|e| e.1))
            }
            ComparisonOp::GreaterThan => {
                let end = group.partition_point(|e| e.0.as_slice() < key);
                Box::new(group[..end].iter().rev().map(|e| e.1))
            }
            ComparisonOp::LessThanOrEqual => {
                let start = group.partition_point(|e| e.0.as_slice() < key);
                Box::new(group[start..].iter().map(|e| e.1))
            }
            _ => {
                let start = group.partition_point(|e| e.0.as_slice() <= key);
                Box::new(group[start..].iter().map(|e| e.1))
            }
        }
    }

    fn passes(&self, left: &[Value], right: &[Value]) -> Result<bool> {
        let Some(predicate) = &self.predicate else {
            return Ok(true);
        };
        let mut chunk = DataChunk::new(&self.types);
        let mut row = left.to_vec();
        row.extend_from_slice(right);
        chunk.append_row(&row)?;
        let result = super::expression_executor::as_join_condition(|| execute(predicate, &chunk))?;
        Ok(matches!(result.get_value(0).data(), ValueData::Bool(true)))
    }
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
        let keys = self.keys(chunk, false)?;
        let orders = self.order_keys(chunk, &self.inequality.2)?;
        let mut build = self.build.lock();
        for (row, (key, order)) in keys.into_iter().zip(orders).enumerate() {
            let index = build.rows.len() as u32;
            build.rows.push(row_values(chunk, row));
            if let (Some(key), Some(order)) = (key, order) {
                build.groups.entry(key).or_default().push((order, index));
            }
        }
        check_buffered_rows(self.children[1].types(), build.rows.len())
    }
    fn finalize(&self) -> Result<()> {
        let mut build = self.build.lock();
        for group in build.groups.values_mut() {
            group.sort();
        }
        build.matched = vec![false; build.rows.len()];
        Ok(())
    }
    fn operator_state(&self) -> OperatorState {
        Box::new(())
    }
    fn execute_stateful(&self, input: &DataChunk, _state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let keys = self.keys(input, true)?;
        let orders = self.order_keys(input, &self.inequality.0)?;
        let mut build = self.build.lock();
        let build = &mut *build;
        let right_types = self.children[1].types();
        let mut output = DataChunk::new(&self.types);
        for row in 0..input.len() {
            let left = row_values(input, row);
            let mut found = None;
            if let (Some(key), Some(order)) = (&keys[row], &orders[row])
                && let Some(group) = build.groups.get(key)
            {
                for candidate in self.candidates(group, order) {
                    if self.passes(&left, &build.rows[candidate as usize])? {
                        found = Some(candidate);
                        break;
                    }
                }
            }
            let right = match found {
                Some(candidate) => {
                    build.matched[candidate as usize] = true;
                    build.rows[candidate as usize].clone()
                }
                None if matches!(self.join_type, JoinType::Left | JoinType::Outer) => nulls(right_types),
                None => continue,
            };
            let mut values = left;
            values.extend(right);
            output.append_row(&values)?;
        }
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
        let build = self.build.lock();
        let mut output = DataChunk::new(&self.types);
        while *next < build.rows.len() && output.len() < STANDARD_VECTOR_SIZE {
            if !build.matched[*next] {
                let mut values = nulls(self.children[0].types());
                values.extend_from_slice(&build.rows[*next]);
                output.append_row(&values)?;
            }
            *next += 1;
        }
        Ok((!output.is_empty()).then_some(output))
    }
}

/// The rows of one side of a join, gathered before the other side runs: in the order one thread would have given them,
/// in memory while the query's memory lets them be and in a temporary file past that, as a result's are.
#[derive(Debug)]
pub struct GatheredSide {
    types: Vec<LogicalType>,
    /// `None` where a type has no form in a file: the rows then stay in memory, up to the cap of what does not spill
    memory: Option<OperatorMemory>,
    /// what the rows that do not spill take of the memory limit, and how many they are
    buffered: Buffered,
    count: AtomicUsize,
    /// what one thread gathers on its own, whose rows come first, and what threads gathered, by morsel
    serial: Mutex<Option<SideRows>>,
    morsels: Mutex<Vec<(usize, ResultCollection)>>,
}

/// What a thread gathers.
enum SideRows {
    Spilling(Gatherer),
    Memory(Vec<(usize, ColumnDataCollection)>),
}

impl std::fmt::Debug for SideRows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SideRows")
    }
}

impl GatheredSide {
    fn new(types: Vec<LogicalType>) -> Self {
        let spills = crate::storage::log_writer::can_serialize(&types);
        Self {
            types,
            memory: spills.then(|| OperatorMemory::new(MemoryTag::ColumnData)),
            buffered: Buffered::new(MemoryTag::ColumnData),
            count: AtomicUsize::new(0),
            serial: Mutex::default(),
            morsels: Mutex::default(),
        }
    }

    fn new_rows(&self) -> SideRows {
        match self.memory {
            Some(_) => SideRows::Spilling(Gatherer::default()),
            None => SideRows::Memory(Vec::new()),
        }
    }

    fn append(&self, rows: &mut SideRows, batch: usize, chunk: &DataChunk) -> Result<()> {
        match rows {
            SideRows::Spilling(gatherer) => gatherer.append(
                batch,
                chunk,
                self.memory.as_ref().expect("a side that spills has its memory"),
            ),
            SideRows::Memory(morsels) => {
                if morsels.last().is_none_or(|(last, _)| *last != batch) {
                    morsels.push((batch, ColumnDataCollection::new(self.types.clone())));
                }
                self.buffered.add_chunk(chunk);
                morsels.last_mut().expect("just pushed").1.append(chunk);
                let count = self.count.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len();
                check_buffered_rows(&self.types, count)
            }
        }
    }

    fn append_serial(&self, chunk: &DataChunk) -> Result<()> {
        let mut serial = self.serial.lock();
        self.append(serial.get_or_insert_with(|| self.new_rows()), 0, chunk)
    }

    fn finish_rows(&self, rows: SideRows) -> Result<Vec<(usize, ResultCollection)>> {
        match rows {
            SideRows::Spilling(gatherer) => gatherer.finish(&self.types),
            SideRows::Memory(morsels) => Ok(morsels.into_iter().map(|(batch, rows)| (batch, rows.into())).collect()),
        }
    }

    /// Takes what a thread gathered.
    fn combine(&self, rows: SideRows) -> Result<()> {
        let morsels = self.finish_rows(rows)?;
        self.morsels.lock().extend(morsels);
        Ok(())
    }

    /// All rows, in order.
    fn finish(&self) -> Result<ResultCollection> {
        let mut result = ResultCollection::new(self.types.clone());
        if let Some(serial) = self.serial.lock().take() {
            for (_, rows) in self.finish_rows(serial)? {
                result.combine(rows);
            }
        }
        let mut morsels = std::mem::take(&mut *self.morsels.lock());
        morsels.sort_by_key(|(batch, _)| *batch);
        for (_, rows) in morsels {
            result.combine(rows);
        }
        Ok(result)
    }
}

/// `PhysicalPositionalJoin`: the rows of both sides, side by side, in order. The shorter side
/// runs out into NULLs. The right side is gathered first, by all threads; each left chunk then keeps its
/// columns and gets the next right rows copied beside them.
#[derive(Debug)]
pub struct PhysicalPositionalJoin {
    types: Vec<LogicalType>,
    children: Vec<Box<dyn PhysicalOperator>>,
    gathered: GatheredSide,
    right: Mutex<PositionalReader>,
}

/// The right side of a positional join and how far the left side has read it.
#[derive(Debug, Default)]
struct PositionalReader {
    /// from `finalize` on
    rows: Option<ResultCollection>,
    /// the chunk after the cursor's
    next: usize,
    cursor: RowCursor,
}

impl PositionalReader {
    /// The cursor, and what reads the chunks after its own.
    fn parts(&mut self) -> (&mut RowCursor, impl FnMut() -> Result<Option<DataChunk>>) {
        let (rows, next) = (self.rows.as_ref(), &mut self.next);
        (&mut self.cursor, move || {
            let Some(rows) = rows.filter(|rows| *next < rows.chunk_count()) else {
                return Ok(None);
            };
            *next += 1;
            Ok(Some(rows.chunk(*next - 1)?.into_owned()))
        })
    }
}

/// Where a side of a positional join or scan is in its rows, which come in chunks of any size.
#[derive(Debug, Default)]
struct RowCursor {
    /// the chunk the next row is in, and its row there
    current: Option<DataChunk>,
    offset: usize,
}

impl RowCursor {
    /// The rows left of the current chunk, after reading the next one if it has none; 0 at the end of the side.
    fn rest(&mut self, next: &mut dyn FnMut() -> Result<Option<DataChunk>>) -> Result<usize> {
        loop {
            let rest = self.current.as_ref().map_or(0, |chunk| chunk.len() - self.offset);
            if rest > 0 {
                return Ok(rest);
            }
            pintaildb_common::interrupt::check()?;
            self.offset = 0;
            self.current = next()?;
            if self.current.is_none() {
                return Ok(0);
            }
        }
    }

    /// The next `count` rows as columns of `types`, with NULLs where the side has run out. Rows that are a whole
    /// chunk keep its vectors; others are copied.
    fn take(
        &mut self,
        types: &[LogicalType],
        count: usize,
        next: &mut dyn FnMut() -> Result<Option<DataChunk>>,
    ) -> Result<Vec<Vector>> {
        let rest = self.rest(next)?;
        if rest == 0 {
            return Ok(types.iter().map(|t| Vector::constant_null(t.clone())).collect());
        }
        if rest == count && self.offset == 0 {
            return Ok(self.current.take().expect("rows are left").into_columns());
        }
        let mut columns: Vec<Vector> = types.iter().map(|t| Vector::new(t.clone(), count)).collect();
        let mut filled = 0;
        while filled < count {
            let take = self.rest(next)?.min(count - filled);
            if take == 0 {
                break;
            }
            let chunk = self.current.as_ref().expect("rows are left");
            for (column, source) in columns.iter_mut().zip(chunk.columns()) {
                column.copy_range_from(source, self.offset, take, filled, StringCopy::Reference);
            }
            filled += take;
            self.offset += take;
        }
        for column in columns.iter_mut() {
            (filled..count).for_each(|row| column.set_null(row, true));
        }
        Ok(columns)
    }
}

/// `PhysicalPositionalScan`: a positional join whose sides are all scans of tables, read side by side by one thread
/// without gathering either.
#[derive(Debug)]
pub struct PhysicalPositionalScan {
    types: Vec<LogicalType>,
    /// the scans, which run inside this operator and are no children of it, as in C++
    tables: Vec<Box<dyn PhysicalOperator>>,
}

impl PhysicalOperator for PhysicalPositionalScan {
    fn name(&self) -> &'static str {
        "POSITIONAL_SCAN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        let sides: Vec<(SourceState, RowCursor)> = self
            .tables
            .iter()
            .map(|table| (table.source_state(), RowCursor::default()))
            .collect();
        Box::new(sides)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let sides: &mut Vec<(SourceState, RowCursor)> = state.downcast_mut().expect("positional scan state");
        let mut count = 0;
        for (table, (state, cursor)) in self.tables.iter().zip(sides.iter_mut()) {
            count = count.max(cursor.rest(&mut || table.get_data(state))?);
        }
        if count == 0 {
            return Ok(None);
        }
        let mut columns = Vec::with_capacity(self.types.len());
        for (table, (state, cursor)) in self.tables.iter().zip(sides.iter_mut()) {
            columns.extend(cursor.take(table.types(), count, &mut || table.get_data(state))?);
        }
        Ok(Some(DataChunk::from_columns(columns, count)))
    }
}

/// The operator of a positional join (`CreatePlan(LogicalPositionalJoin)`).
pub fn positional_join(types: Vec<LogicalType>, children: Vec<Box<dyn PhysicalOperator>>) -> Box<dyn PhysicalOperator> {
    if children
        .iter()
        .all(|child| matches!(child.name(), "TABLE_SCAN" | "POSITIONAL_SCAN"))
    {
        return Box::new(PhysicalPositionalScan {
            types,
            tables: children,
        });
    }
    Box::new(PhysicalPositionalJoin::new(types, children))
}

impl PhysicalPositionalJoin {
    pub fn new(types: Vec<LogicalType>, children: Vec<Box<dyn PhysicalOperator>>) -> Self {
        Self {
            gathered: GatheredSide::new(children[1].types().to_vec()),
            types,
            children,
            right: Mutex::default(),
        }
    }
}

impl PhysicalOperator for PhysicalPositionalJoin {
    fn name(&self) -> &'static str {
        "POSITIONAL_JOIN"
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
        self.gathered.append_serial(chunk)
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(self.gathered.new_rows())
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        let rows = local.downcast_mut().expect("positional join local state");
        self.gathered.append(rows, batch, chunk)
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        self.gathered
            .combine(*local.downcast().expect("positional join local state"))
    }
    fn finalize(&self) -> Result<()> {
        self.right.lock().rows = Some(self.gathered.finish()?);
        Ok(())
    }
    fn execute_stateful(&self, input: &DataChunk, _state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let count = input.len();
        let mut reader = self.right.lock();
        let (cursor, mut next) = reader.parts();
        let mut columns = input.columns().to_vec();
        columns.extend(cursor.take(&self.types[columns.len()..], count, &mut next)?);
        Ok((DataChunk::from_columns(columns, count), OperatorResult::NeedMoreInput))
    }
    fn has_unmatched_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(())
    }
    fn get_data(&self, _state: &mut SourceState) -> Result<Option<DataChunk>> {
        let mut reader = self.right.lock();
        let (cursor, mut next) = reader.parts();
        let rest = cursor.rest(&mut next)?;
        if rest == 0 {
            return Ok(None);
        }
        let (left, right) = self.types.split_at(self.children[0].types().len());
        let mut columns: Vec<Vector> = left.iter().map(|t| Vector::constant_null(t.clone())).collect();
        columns.extend(cursor.take(right, rest, &mut next)?);
        Ok(Some(DataChunk::from_columns(columns, rest)))
    }
}

/// A MARK join: the left rows and whether the predicate holds for some right row: TRUE if for
/// one it does, NULL if for none it does but it is NULL for one, and FALSE otherwise.
#[derive(Debug)]
pub struct PhysicalMarkJoin {
    pub types: Vec<LogicalType>,
    pub predicate: Option<BoundExpr>,
    /// How a pair of rows reads `predicate`.
    pub semantics: MarkSemantics,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub rows: Mutex<Vec<DataChunk>>,
}

/// How `PhysicalMarkJoin` reads its predicate for a pair of rows: TRUE is a match, and where no
/// pair matches, NULL makes the marker NULL.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MarkSemantics {
    /// a join condition: a UNION compares as the whole value, as the hash join's row matcher does
    JoinCondition,
    /// an SQL comparison: a UNION compares by `UnionComparator`, where a NULL member is NULL
    Sql,
    /// `JoinHashTable::ConstructMarkJoinResult` of an uncorrelated multi-column `=` MARK join: the
    /// pairs match as a join condition, and a left row without a match is refined with
    /// `MarkJoinRowComparison::CompareEquality`, the SQL comparison
    RowEquality,
}

impl PhysicalMarkJoin {
    /// `PhysicalNestedLoopJoin` and `PhysicalHashJoin` of a MARK join: picks how to read `predicate`
    /// the way the C++ plan's operator would.
    pub fn new(
        types: Vec<LogicalType>,
        predicate: Option<BoundExpr>,
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        let (predicate, semantics) = match predicate {
            Some(predicate) => {
                let (predicate, semantics) = mark_semantics(predicate);
                (Some(predicate), semantics)
            }
            None => (None, MarkSemantics::JoinCondition),
        };
        Self {
            types,
            predicate,
            semantics,
            children,
            rows: Mutex::default(),
        }
    }

    /// Whether `predicate` finds a right row for `row`: `None` for NULL.
    fn mark(&self, input: &DataChunk, row: usize, right: &[DataChunk]) -> Result<Option<bool>> {
        let Some(predicate) = &self.predicate else {
            return Ok(Some(right.iter().any(|c| !c.is_empty())));
        };
        let evaluate = |pairs: &DataChunk, sql: bool| -> Result<Vector> {
            if sql {
                execute(predicate, pairs)
            } else {
                super::expression_executor::as_join_condition(|| execute(predicate, pairs))
            }
        };
        let mut has_null = false;
        let mut refine = Vec::new();
        for chunk in right {
            if chunk.is_empty() {
                continue;
            }
            let count = chunk.len();
            let mut left = input.clone();
            left.slice(&SelectionVector::from_vec(vec![row as u32; count]), count);
            let mut columns = left.columns().to_vec();
            columns.extend_from_slice(chunk.columns());
            let pairs = DataChunk::from_columns(columns, count);
            let result = evaluate(&pairs, self.semantics == MarkSemantics::Sql)?;
            let (found, null) = mark_pairs(&result, count);
            if found {
                return Ok(Some(true));
            }
            has_null |= null;
            if self.semantics == MarkSemantics::RowEquality {
                refine.push(pairs);
            }
        }
        // `MarkJoinChunkHasUnknown`: the SQL comparison decides whether a pair is UNKNOWN
        if !has_null {
            for pairs in &refine {
                if mark_pairs(&evaluate(pairs, true)?, pairs.len()).1 {
                    has_null = true;
                    break;
                }
            }
        }
        Ok((!has_null).then_some(false))
    }
}

/// Whether a BOOLEAN result of `count` pairs has a TRUE, and whether it has a NULL.
fn mark_pairs(result: &Vector, count: usize) -> (bool, bool) {
    let format = result.to_unified(count);
    let data = format.data::<bool>();
    let mut null = false;
    for i in 0..count {
        if !format.is_valid(i) {
            null = true;
        } else if data[format.sel.get(i)] {
            return (true, null);
        }
    }
    (false, null)
}

/// How the C++ plan's operator compares the rows of a MARK join's predicate.
///
/// `<>` of a row is planned as a nested loop join, whose `MarkJoinNested` compares a TUPLE with
/// `MarkJoinRowComparison::CompareEquality`: unequal if a field is, else UNKNOWN if a field is NULL.
/// That is `a <> x OR b <> y`, by field and into nested rows, as SQL comparisons.
///
/// `=` of several columns is planned as a hash join with `InitializeUncorrelatedMarkJoin`, which
/// refines a left row without a match with the SQL comparison. The two only differ for a UNION,
/// whose NULL member is UNKNOWN in SQL but a value to the row matcher.
fn mark_semantics(predicate: BoundExpr) -> (BoundExpr, MarkSemantics) {
    use crate::planner::expression::BoundExprKind;
    use pintaildb_common::types::LogicalTypeId;
    if let BoundExprKind::Comparison {
        op: ComparisonOp::NotEqual,
        left,
        right,
    } = &predicate.kind
        && left.return_type.id() == LogicalTypeId::Tuple
        && let Some(row) = row_not_equal(left, right)
    {
        return (row, MarkSemantics::Sql);
    }
    let mut comparisons = Vec::new();
    and_children(&predicate, &mut comparisons);
    let union_equality = comparisons.len() > 1
        && comparisons.iter().all(|c| {
            matches!(
                &c.kind,
                BoundExprKind::Comparison {
                    op: ComparisonOp::Equal,
                    ..
                }
            )
        })
        && comparisons.iter().any(|c| {
            c.children()
                .iter()
                .any(|operand| operand.return_type.id() == LogicalTypeId::Union)
        });
    let semantics = if union_equality {
        MarkSemantics::RowEquality
    } else {
        MarkSemantics::JoinCondition
    };
    (predicate, semantics)
}

/// The operands of a conjunction of ANDs, flattened.
fn and_children<'a>(expr: &'a BoundExpr, out: &mut Vec<&'a BoundExpr>) {
    match &expr.kind {
        crate::planner::expression::BoundExprKind::Conjunction { and: true, children } => {
            for child in children {
                and_children(child, out);
            }
        }
        _ => out.push(expr),
    }
}

/// `CompareRowEqualityInternal` as `<>`: the fields of two rows of the same width compared
/// pairwise, ORed, into fields that are rows themselves.
fn row_not_equal(left: &BoundExpr, right: &BoundExpr) -> Option<BoundExpr> {
    use crate::planner::expression::BoundExprKind;
    use pintaildb_common::types::LogicalTypeId;
    if left.return_type.id() != LogicalTypeId::Tuple {
        return Some(BoundExpr::new(
            BoundExprKind::Comparison {
                op: ComparisonOp::NotEqual,
                left: Box::new(left.clone()),
                right: Box::new(right.clone()),
            },
            LogicalType::BOOLEAN,
        ));
    }
    let width = left.return_type.struct_children().len();
    if right.return_type.id() != LogicalTypeId::Tuple
        || right.return_type.struct_children().len() != width
        || width == 0
    {
        return None;
    }
    let children = (0..width)
        .map(|i| {
            let l = crate::function::nested::struct_extract_at_index(left.clone(), i)?;
            let r = crate::function::nested::struct_extract_at_index(right.clone(), i)?;
            row_not_equal(&l, &r)
        })
        .collect::<Option<Vec<_>>>()?;
    Some(BoundExpr::new(
        BoundExprKind::Conjunction { and: false, children },
        LogicalType::BOOLEAN,
    ))
}

impl PhysicalOperator for PhysicalMarkJoin {
    fn explain_details(&self) -> Vec<String> {
        vec!["Join Type: MARK".to_string()]
    }
    fn name(&self) -> &'static str {
        "BLOCKWISE_NL_JOIN"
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
        self.rows.lock().push(chunk.clone());
        Ok(())
    }
    fn execute_stateful(&self, input: &DataChunk, _state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let rows = self.rows.lock();
        let mut output = DataChunk::new(&self.types);
        for row in 0..input.len() {
            // each row goes through all build rows
            pintaildb_common::interrupt::check()?;
            let mut values = row_values(input, row);
            values.push(match self.mark(input, row, &rows)? {
                Some(found) => Value::boolean(found),
                None => Value::null(LogicalType::BOOLEAN),
            });
            output.append_row(&values)?;
        }
        Ok((output, OperatorResult::NeedMoreInput))
    }
}

/// `PhysicalLeftDelimJoin`: gathers the left side, hands the distinct values of its join keys to the
/// right side, and then runs `join` with its rows. The inputs are two pipelines in that order, and
/// the left rows come out as a source, since all of them have to be there before the right side
/// starts.
#[derive(Debug)]
pub struct PhysicalDelimJoin {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub join: PhysicalJoin,
    /// the left rows as they come in, and all of them once the right side starts
    gathered: GatheredSide,
    left: Mutex<ResultCollection>,
    pub delim: Arc<Mutex<ColumnDataCollection>>,
}

/// Where the source is: the left chunk `join` is at, and the state of `join` in that chunk.
struct DelimJoinSource {
    chunk: usize,
    state: OperatorState,
    /// once every left chunk went through the join: where the join's own rows after its input are (the rows of
    /// partitions it spilled)
    rest: Option<SourceState>,
}

impl PhysicalDelimJoin {
    pub fn new(
        types: Vec<LogicalType>,
        join_type: JoinType,
        conditions: Vec<JoinCondition>,
        predicate: Option<BoundExpr>,
        delim: Arc<Mutex<ColumnDataCollection>>,
        error_on_multiple_rows: bool,
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        // `join` is fed from here, so it only needs to know the types of its children
        let stub = |child: &dyn PhysicalOperator| -> Box<dyn PhysicalOperator> {
            Box::new(PhysicalEmptyResult {
                types: child.types().to_vec(),
            })
        };
        let stubs = vec![stub(children[0].as_ref()), stub(children[1].as_ref())];
        let mut join = PhysicalJoin::new(types.clone(), join_type, conditions, predicate, stubs);
        join.error_on_multiple_rows = error_on_multiple_rows;
        let left_types = children[0].types().to_vec();
        Self {
            types,
            children,
            join,
            gathered: GatheredSide::new(left_types.clone()),
            left: Mutex::new(ResultCollection::new(left_types)),
            delim,
        }
    }
}

impl PhysicalOperator for PhysicalDelimJoin {
    fn explain_details(&self) -> Vec<String> {
        vec![format!("Join Type: {}", self.join.join_type.name())]
    }
    fn name(&self) -> &'static str {
        "LEFT_DELIM_JOIN"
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
    fn sink_children(&self) -> Vec<usize> {
        vec![0, 1]
    }
    fn sink(&self, _chunk: &DataChunk) -> Result<()> {
        unreachable!("the inputs of a delim join go through sink_input")
    }
    fn sink_input(&self, input: usize, chunk: &DataChunk) -> Result<()> {
        if input == 1 {
            return self.join.sink(chunk);
        }
        self.gathered.append_serial(chunk)
    }
    /// `PhysicalLeftDelimJoin::Sink` keeps a collection per thread for the left side, and the right
    /// side is the build of the join, which threads can do.
    fn parallel_sink_input(&self, input: usize) -> bool {
        input == 0 || self.join.parallel_sink()
    }
    fn local_sink_state_input(&self, input: usize) -> LocalSinkState {
        if input == 1 {
            return self.join.local_sink_state();
        }
        Box::new(self.gathered.new_rows())
    }
    fn sink_local_input(
        &self,
        input: usize,
        local: &mut LocalSinkState,
        batch: usize,
        chunk: &DataChunk,
    ) -> Result<()> {
        if input == 1 {
            return self.join.sink_local(local, batch, chunk);
        }
        let rows = local.downcast_mut().expect("delim join local state");
        self.gathered.append(rows, batch, chunk)
    }
    fn combine_local_input(&self, input: usize, local: LocalSinkState) -> Result<()> {
        if input == 1 {
            return self.join.combine_local(local);
        }
        self.gathered
            .combine(*local.downcast().expect("delim join local state"))
    }
    fn finish_input(&self, input: usize) -> Result<()> {
        if input != 0 {
            return Ok(());
        }
        let left = self.gathered.finish()?;
        let types: Vec<LogicalType> = self
            .join
            .conditions
            .iter()
            .map(|c| c.left.return_type.clone())
            .collect();
        let mut distinct = ColumnDataCollection::new(types);
        let mut seen = RowKeySet::default();
        for index in 0..left.chunk_count() {
            pintaildb_common::interrupt::check()?;
            let chunk = left.chunk(index)?;
            let columns = self
                .join
                .conditions
                .iter()
                .map(|c| execute(&c.left, &chunk))
                .collect::<Result<Vec<_>>>()?;
            let references: Vec<&Vector> = columns.iter().collect();
            let rows: Vec<u32> = create_row_keys(&references, chunk.len())?
                .into_iter()
                .enumerate()
                .filter_map(|(row, key)| seen.insert(key).then_some(row as u32))
                .collect();
            if rows.is_empty() {
                continue;
            }
            let count = rows.len();
            let mut keys = DataChunk::from_columns(columns, chunk.len());
            keys.slice(&SelectionVector::from_vec(rows), count);
            distinct.append(&keys);
        }
        *self.delim.lock() = distinct;
        *self.left.lock() = left;
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        self.join.finalize()
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(DelimJoinSource {
            chunk: 0,
            state: self.join.operator_state(),
            rest: None,
        })
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let source = state.downcast_mut::<DelimJoinSource>().expect("delim join state");
        let left = self.left.lock();
        while source.chunk < left.chunk_count() {
            // the join can give nothing for chunk after chunk, which the pipeline would not see
            pintaildb_common::interrupt::check()?;
            let chunk = left.chunk(source.chunk)?;
            let (output, result) = self.join.execute_stateful(&chunk, &mut source.state)?;
            if result == OperatorResult::NeedMoreInput {
                source.chunk += 1;
            }
            if !output.is_empty() {
                return Ok(Some(output));
            }
        }
        drop(left);
        // the left rows whose partitions the join spilled come after the others, as a pipeline reads them
        if !self.join.has_unmatched_source() {
            return Ok(None);
        }
        let rest = source.rest.get_or_insert_with(|| self.join.source_state());
        loop {
            pintaildb_common::interrupt::check()?;
            match self.join.get_data(rest)? {
                Some(chunk) if chunk.is_empty() => continue,
                other => return Ok(other),
            }
        }
    }
}
