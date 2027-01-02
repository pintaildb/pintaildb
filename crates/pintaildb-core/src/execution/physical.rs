// Ported from cpp-baseline/src/execution/physical_operator.cpp and
// cpp-baseline/src/execution/operator/{scan/physical_table_scan,scan/physical_dummy_scan,
// scan/physical_expression_scan,filter/physical_filter,projection/physical_projection,
// persistent/physical_insert,schema/physical_create_table,helper/physical_result_collector}.cpp
// @ rust-port-baseline
//
//! Physical operators. Like the C++ baseline, an operator can be a source (produces chunks), an
//! operator (transforms chunks as they stream through) and a sink (consumes all chunks),
//! and pipelines are built from those roles. Execution is single-threaded for now, so the
//! global and local states are one.

use super::conjunction::{AsMarks, Keep, rows_of};
use super::constraints;
use super::expression_executor::{execute, execute_cached, select};
use super::held_rows::HeldRows;
use super::join_filter::{mask_of, select_blocks};
use super::ordered_partitions::{Morsel, OrderedPartitions, Partitions};
use super::ordered_rows::OrderedRows;
use super::result_collection::{Ends, Gatherer, ResultCollection};
use super::special_joins::GatheredSide;
use super::temporary::OperatorMemory;
use super::upsert::upsert;
use super::zone_map::{SourceZones, groups_to_scan};
use crate::catalog::{
    ColumnDefinition, ColumnStatistics, ColumnVectors, GeneratedColumn, OnCreateConflict, RowIds, ScanColumn,
    SchemaCatalogEntry, TableCatalogEntry, TableConstraint, TableCursor, TableSource, UsedType,
};
use crate::execution::external_sort::{LocalRows, MORSEL_ROWS, Merge, SortRows, SortedScan};
use crate::execution::group_table::{GroupTable, partition_of_hash};
use crate::execution::result_stream::{ResultSender, StreamItem};
use crate::execution::run_plan;
use crate::execution::shared_groups::{FinishedPartition, SharedGroups, SharedRows};
use crate::execution::temporary::{self, Buffered, PartitionedSpill, SpillFile};
use crate::function::aggregates::{
    AggregateState, ClusteredRows, SpilledStates, StateList, combine_states, value_keys,
};
use crate::function::run_states::{PackedStates, RunStates};
use crate::function::slot_rows::{KeyShape, KeyTable, SlotAggregate, SlotRows, is_key};
use crate::optimizer::reorder_filter;
use crate::planner::expression::{BoundAggregate, BoundExpr, BoundExprKind, ColumnBinding};
use crate::planner::logical::{
    BoundOrderByNode, COLUMN_IDENTIFIER_ROW_ID, COLUMN_IDENTIFIER_ROW_NUMBER, CteKey, LogicalOperator, OnConflict,
    PerfectHashGroup,
};
use crate::storage::buffer_pool::Offloadable;
use crate::storage::log_writer::can_serialize;
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::memory_tag::MemoryTag;
use pintaildb_common::row::TupleDataCollection;
use pintaildb_common::sort_key::{
    NullOrder, OrderModifiers, OrderType, RowKey, RowKeyMap, RowKeySet, SortKeys, SortedRows, create_row_key_buffer,
    create_row_keys, create_sort_keys, sort_collection,
};
use pintaildb_common::sync::SleepingMutex;
use pintaildb_common::types::{ListEntry, LogicalType, NativeType, PhysicalType};
use pintaildb_common::value::{Value, ValueData};
use pintaildb_common::vector::VectorCache;
use pintaildb_common::vector::{ChunkRows, DataChunk, SelectionVector, SharedStrs, StringCopy, Vector};
use pintaildb_common::{Error, ErrorKind, Result, STANDARD_VECTOR_SIZE};
use pintaildb_parser::ast::{JoinType, SampleMethod, SampleOptions, sql_identifier};
use std::any::Any;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// The state a source keeps between `get_data` calls (`GlobalSourceState`).
pub type SourceState = Box<dyn Any + Send>;

/// What the threads of a parallel source share (`GlobalSourceState`).
pub type SharedSourceState = Box<dyn Any + Send + Sync>;

/// What a thread of a parallel sink gathers on its own (`LocalSinkState`).
pub type LocalSinkState = Box<dyn Any + Send>;

/// The state an operator keeps while it works through an input chunk (`OperatorState`).
pub type OperatorState = Box<dyn Any + Send>;

/// What an operator wants after producing a chunk (`OperatorResultType`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperatorResult {
    NeedMoreInput,
    /// call it again with the same input
    HaveMoreOutput,
}

pub trait PhysicalOperator: fmt::Debug + Send + Sync {
    /// Lines of `EXPLAIN` under the name of the operator (`ParamsToString`).
    fn explain_details(&self) -> Vec<String> {
        Vec::new()
    }
    fn name(&self) -> &'static str;
    fn types(&self) -> &[LogicalType];
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &[]
    }

    /// Tells the operator, before it runs, which of its columns the one above reads (`reads[i]` of column `i`). It
    /// gives all of them all the same, and as they are; it may only spare work that makes others faster to read.
    fn set_columns_read(&mut self, _reads: &[bool]) {}

    /// Tells the operator, before it runs, which of its columns only sums of whole vectors read (`summed[i]` of column
    /// `i`), which add the rows a selection picks as fast as rows laid out one after another: it need not lay them out.
    fn set_columns_summed(&mut self, _summed: &[bool]) {}

    /// Tells the operator, before it runs, that the one above finds groups by the build row of a join that their columns
    /// come from (`groups[i]` of column `i`): a join whose build side has all of them gives them as dictionaries of its
    /// rows also where that side is large ([`super::group_table::GroupTable::find_or_create_joined`]). That pays only if
    /// a thread meets a build row again: `repeats` is how many rows there are for each, about.
    fn set_groups_joined(&mut self, _groups: &[bool], _repeats: u64) {}

    // Source interface
    fn is_source(&self) -> bool {
        false
    }
    fn source_state(&self) -> SourceState {
        Box::new(())
    }
    /// The next chunk, or `None` when the source is exhausted.
    fn get_data(&self, _state: &mut SourceState) -> Result<Option<DataChunk>> {
        unreachable!("{} is not a source", self.name())
    }

    /// A source that threads can read at once: what they share, and how many morsels it has.
    /// Morsels can be claimed in any order, so only an order-independent sink may read it.
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        None
    }
    /// The source as one whose rows arrive from elsewhere (an exchange), which threads can read at once without waiting
    /// for them.
    fn arriving_source(&self) -> Option<&dyn super::arrivals::ArrivingSource> {
        None
    }
    /// How many of the `threads` of a query may read [`Self::parallel_source`] at once, for a source whose morsels take
    /// memory.
    fn source_threads(&self, _state: &SharedSourceState, threads: usize) -> usize {
        threads
    }
    /// Whether the source finds its morsels as threads claim them, so that it has as many as
    /// [`Self::parallel_morsel`] finds rather than the count [`Self::parallel_source`] gave (the row groups of files
    /// still being listed, `MultiFileGlobalState`): threads claim morsels in turn until one is not there.
    fn open_ended(&self, _state: &SharedSourceState) -> bool {
        false
    }
    /// The chunks of morsel `index` of an [open-ended](Self::open_ended) source, in order, and whether it was there;
    /// none after the first that is not.
    fn parallel_morsel(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<bool> {
        self.parallel_chunks(state, index, emit).map(|()| true)
    }
    /// Whether morsel `index` of [`Self::parallel_source`] is always the same rows, whichever thread reads it when:
    /// then a copy of the source can read some of the morsels and leave the rest to other copies (a scan split by
    /// the distributed planner, `execution/exchange/plan.rs`). `Some(n)` says so, for runs of `n` morsels that go
    /// together (the parts of a row group, which share what they read); `None` where morsels are handed out in turn.
    fn morsel_unit(&self, _state: &SharedSourceState) -> Option<usize> {
        None
    }
    /// [`Self::parallel_source`] of share `share` of `shares`, for a source that can be split but hands its morsels out
    /// in turn, so that [`Self::morsel_unit`] cannot say which are whose. `None` where it cannot be split; every share
    /// has to decide that the same way, in whatever process and on however many threads it runs, so what could turn
    /// out otherwise elsewhere (a file that cannot be read) is an error.
    fn share_source(&self, _share: usize, _shares: usize) -> Result<Option<(SharedSourceState, usize)>> {
        Ok(None)
    }
    /// What [`Self::parallel_source`] gives, of a source of a single morsel that is worth a thread of its own: such a
    /// source runs on one thread, but beside others (the branches of a UNION ALL).
    fn lone_source(&self) -> Option<(SharedSourceState, usize)> {
        None
    }
    /// Morsel `index` of [`Self::parallel_source`]; `None` if it has no rows left.
    fn parallel_chunk(&self, _state: &SharedSourceState, _index: usize) -> Result<Option<DataChunk>> {
        unreachable!("{} is not a parallel source", self.name())
    }
    /// The chunks of morsel `index`, in order: a morsel of a source whose morsels are larger than a
    /// chunk (a row group of a database file) gives several.
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        match self.parallel_chunk(state, index)? {
            Some(chunk) => emit(chunk),
            None => Ok(()),
        }
    }
    /// `GetData` of a source that makes several chunks at a time: the next of them go into `emit` as they are
    /// made, rather than queued for [`Self::get_data`], so that each is done with before the next is read, and
    /// the readers' vectors go back into their buffers (C++ scans a vector at a time). `Some(false)` once there
    /// are no more; `None` where the source gives its chunks by `get_data` only.
    fn push_data(
        &self,
        _state: &mut SourceState,
        _emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Option<Result<bool>> {
        None
    }

    // Operator interface: one input chunk becomes one output chunk
    fn execute(&self, _input: DataChunk) -> Result<DataChunk> {
        unreachable!("{} is not an operator", self.name())
    }

    fn operator_state(&self) -> OperatorState {
        Box::new(())
    }

    /// Whether threads can run it at once on chunks in any order (`ParallelOperator`).
    fn parallel_operator(&self) -> bool {
        false
    }

    /// Like `execute`, for an operator that can turn one input chunk into many.
    fn execute_stateful(&self, input: &DataChunk, _state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        Ok((self.execute(input.clone())?, OperatorResult::NeedMoreInput))
    }

    /// `FinalExecute`: what the operator still has once its input is done, a chunk at a time.
    fn final_execute(&self, _state: &mut OperatorState) -> Result<Option<DataChunk>> {
        Ok(None)
    }

    /// Whether the operator needs no more input, so that its pipeline can stop early.
    fn is_finished(&self) -> bool {
        false
    }

    /// `PipelineSourceConsumption::MAY_STOP_EARLY`: whether it can stop wanting input before its source is done.
    fn may_stop_early(&self) -> bool {
        false
    }

    /// `CachingPhysicalOperator`: whether its pipeline holds back its small chunks of output and passes them on
    /// together, so that the operators above it don't run on a few rows at a time.
    fn caches_output(&self) -> bool {
        false
    }

    // Sink interface
    fn is_sink(&self) -> bool {
        false
    }
    /// `GetGlobalSinkState`: before any rows come; it can be called more than once, by each pipeline into the sink.
    fn begin_sink(&self) -> Result<()> {
        Ok(())
    }
    fn sink(&self, _chunk: &DataChunk) -> Result<()> {
        unreachable!("{} is not a sink", self.name())
    }
    fn finalize(&self) -> Result<()> {
        Ok(())
    }
    /// Whether threads can sink at once, each into a state of its own, in any order
    /// (`ParallelSink`). The states come together in `combine_local`. `sink_local` is told
    /// which morsel of the source a chunk comes from (its batch index), for a sink that keeps
    /// the order of its input.
    fn parallel_sink(&self) -> bool {
        false
    }
    fn local_sink_state(&self) -> LocalSinkState {
        unreachable!("{} is not a parallel sink", self.name())
    }
    fn sink_local(&self, _local: &mut LocalSinkState, _batch: usize, _chunk: &DataChunk) -> Result<()> {
        unreachable!("{} is not a parallel sink", self.name())
    }
    fn combine_local(&self, _local: LocalSinkState) -> Result<()> {
        unreachable!("{} is not a parallel sink", self.name())
    }
    /// The thread of `local` is to sink the rows of a morsel, after which `left` are still to be taken by any thread: for a
    /// sink that goes by how many rows are to come. Not told where that is not known.
    fn morsel_taken_local(&self, _local: &mut LocalSinkState, _left: usize) {}
    /// The thread of `local` sank all of morsel `batch` (`PhysicalOperator::NextBatch`), which may have had no rows.
    fn batch_done_local(&self, _local: &mut LocalSinkState, _batch: usize) -> Result<()> {
        Ok(())
    }
    /// How many of the `threads` of a query sink at once, for a sink that keeps the rows of each for a while.
    fn sink_threads(&self, threads: usize) -> usize {
        threads
    }
    /// Whether the thread of `local` should stop at the end of its morsel, until [`Self::wait_resume`] returns: a
    /// sink that can't take more rows for now (an exchange that holds too many). Clears the request.
    fn pause_local(&self, _local: &mut LocalSinkState) -> bool {
        false
    }
    /// Waits until the threads that [`Self::pause_local`] stopped can sink again.
    fn wait_resume(&self) -> Result<()> {
        Ok(())
    }
    /// Whether the threads of a parallel pipeline into this sink should stop taking morsels for now (`BlockSink`): a
    /// streaming result whose reader is behind. The pipeline then waits for the reader on its own thread
    /// ([`Self::wait_for_reader`]), and gives the rest of the morsels to the threads again.
    fn sink_paused(&self) -> bool {
        false
    }
    /// Waits, on the query's own thread, until the reader took what the threads of the pipeline left queued.
    fn wait_for_reader(&self) -> Result<()> {
        Ok(())
    }
    /// [`Self::parallel_sink`] for one of the inputs of a sink with several (a delim join).
    fn parallel_sink_input(&self, _input: usize) -> bool {
        self.sink_children().len() == 1 && self.parallel_sink()
    }
    fn local_sink_state_input(&self, _input: usize) -> LocalSinkState {
        self.local_sink_state()
    }
    fn sink_local_input(
        &self,
        _input: usize,
        local: &mut LocalSinkState,
        batch: usize,
        chunk: &DataChunk,
    ) -> Result<()> {
        self.sink_local(local, batch, chunk)
    }
    fn combine_local_input(&self, _input: usize, local: LocalSinkState) -> Result<()> {
        self.combine_local(local)
    }
    /// Which child feeds the sink. Joins are sinks for their right child, and the left child
    /// streams through them.
    fn sink_child(&self) -> usize {
        0
    }
    /// Which child's rows stream through an operator that is no source.
    fn streamed_child(&self) -> usize {
        0
    }
    /// All the children that feed the sink.
    fn sink_children(&self) -> Vec<usize> {
        vec![self.sink_child()]
    }
    /// `sink`, for an operator that tells its inputs apart.
    fn sink_input(&self, _input: usize, chunk: &DataChunk) -> Result<()> {
        self.sink(chunk)
    }

    /// All of input `input` went through `sink_input`.
    fn finish_input(&self, _input: usize) -> Result<()> {
        Ok(())
    }

    /// How many of its row groups a table scan reads, of how many there are.
    fn row_groups_scanned(&self) -> Option<(usize, usize)> {
        None
    }

    /// The files a scan of files opened, by their index, which `Total Files Read` counts.
    fn files_opened(&self) -> Option<Vec<u32>> {
        None
    }

    /// The rows that skipped this first step of an aggregate, which goes on in other fragments.
    fn rows_ungrouped(&self) -> u64 {
        0
    }

    /// `Dynamic Filters`: what the joins above gave a table scan, once they did.
    fn dynamic_filters(&self) -> Option<String> {
        None
    }

    /// `query.total_rows_scanned` of a scan that counts the rows it reads itself, before its filters; without
    /// one, the rows it gives on count.
    fn rows_read(&self) -> Option<u64> {
        None
    }

    /// `ReportsBytesScanned`: a scan of files that counts the bytes it reads of them.
    fn reports_bytes_scanned(&self) -> bool {
        false
    }

    /// The filters a scan got when the plan was made physical that are not in its logical plan: those of a
    /// Top-N above it, as `Filters` shows them.
    fn planned_filters(&self) -> Vec<String> {
        Vec::new()
    }

    /// Whether a join has rows to emit through `get_data` after its input is done
    /// (`IsSource` of RIGHT and FULL joins).
    fn has_unmatched_source(&self) -> bool {
        false
    }

    /// Whether a pipeline with this operator, or into this sink, can take its rows straight from the
    /// pipelines of a materialized CTE as they make them (`GetExternalInputSupport` and
    /// `GetExternalInputCost`).
    fn external_input(&self) -> ExternalInput {
        ExternalInput::Unsupported
    }

    /// Whether rows from elsewhere can go through it, as an operator of a pipeline that takes them.
    fn passes_external_input(&self) -> bool {
        self.external_input() != ExternalInput::Unsupported
    }

    /// Whether it is a UNION ALL, whose branches can be pipelines of their own.
    fn is_union(&self) -> bool {
        false
    }

    /// The materialized CTE this operator is, if it is one.
    fn as_materialized_cte(&self) -> Option<&PhysicalMaterializedCte> {
        None
    }

    /// The scan of a CTE's rows this operator is, if it is one.
    fn as_working_table(&self) -> Option<&PhysicalWorkingTable> {
        None
    }

    /// Lines of `EXPLAIN` that the operator only knows once its pipelines are built: how a CTE hands
    /// out its rows (`PhysicalCTE::ParamsToString` and `PhysicalCTEConsumerSource::ParamsToString`).
    fn fanout_details(&self) -> Vec<(String, String)> {
        Vec::new()
    }
}

/// `PipelineExternalInputSupport` and `PipelineExternalInputCost`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExternalInput {
    Unsupported,
    /// rows go through it as they come
    Pipelined,
    /// each pushed chunk is serialized through it (a hash join): with several consumers the CTE
    /// can be cheaper to store
    SerializedFanout,
}

/// Where a table scan is.
struct TableScanState {
    ids: Arc<RowIds>,
    next: usize,
    remaining: usize,
    /// per row group, whether its rows can pass the filter
    groups: Vec<bool>,
    /// what the file knows of its row groups, for a filtered scan where they are not those of the table: `groups` is
    /// of these then
    source_zones: Option<SourceZones>,
    /// The rows as they were when the scan started, if they are in a file: what the statement appends meanwhile
    /// (`INSERT INTO t FROM t`) adds row groups to those `TableCatalogEntry::source` gives.
    source: Option<Arc<dyn TableSource>>,
    /// Reads the table from `source`.
    cursor: Option<FileScan>,
    /// How far an index scan got in `index_rows`.
    next_index_row: usize,
    /// A filtered scan of a table in its file, a row group at a time: the next group, and the chunks
    /// of the last one that are still to come.
    filtered: Option<(usize, Vec<usize>, std::collections::VecDeque<DataChunk>)>,
    /// `ScanSamplingInfo`: the scan's random engine, and the phase of a sample of rows
    sampling: Option<(super::random_engine::RandomEngine, f64)>,
    /// the positions of the VARIANT fields the cursor does not read (`variant_field`), and those of the
    /// row group of the last chunk
    fields: Vec<usize>,
    field_group: Option<(usize, Vec<(usize, Vector)>)>,
    /// whether the chunks of the cursor are those of the file's row groups, in order
    group_aligned: bool,
    /// the last row group a Top-N above was checked for, whether it rules the group out, and what its rows must
    /// pass by the boundary then, which its vectors are checked by: once per group, at its first chunk
    top_n_group: Option<(usize, bool, Arc<Vec<BoundExpr>>)>,
}

/// What a scan reads of a file. `column_ids` lists all columns for the filter and the projection to
/// refer to by position, and what neither of them refers to isn't read.
struct FileScan {
    cursor: TableCursor,
    /// Per entry of `column_ids`, where the chunks of `cursor` have it, or a vector that nothing reads.
    columns: Vec<Result<usize, Vector>>,
    /// the outputs that are fields of STRUCTs, read without the others where the source can
    struct_fields: Vec<StructField>,
}

impl FileScan {
    /// The outputs that are fields in the chunk its cursor gave last, rather than the columns they are of.
    fn fields_given(scan: Option<&Self>) -> &[StructField] {
        scan.filter(|scan| scan.cursor.gave_fields())
            .map_or(&[], |scan| &scan.struct_fields)
    }
}

/// `PhysicalTableScan` over a table's in-memory rows.
#[derive(Debug)]
pub struct PhysicalTableScan {
    pub table: super::snapshot::ScannedTable,
    pub column_ids: Vec<usize>,
    /// the positions in `column_ids` that it outputs, without one all of them
    pub projection: Option<Vec<usize>>,
    pub types: Vec<LogicalType>,
    /// what rows must meet, on `column_ids`
    pub filter: Option<BoundExpr>,
    /// what no row of a row group the scan skips meets: `filter`, and the filters on several columns above it
    pub prune: Option<BoundExpr>,
    /// the rows to read, in order, instead of all of them
    pub index_rows: Option<Arc<Vec<usize>>>,
    /// a SYSTEM sample of the vectors or rows the scan reads
    pub sample: Option<crate::planner::logical::TableSample>,
    /// per position of `column_ids`, the field of the column it outputs in its place, if any
    pub extracts: Vec<Option<Arc<crate::planner::logical::PushedExtract>>>,
    /// `TableScanState::rows_scanned`: the rows of the vectors it read, before its filter
    pub rows_read: std::sync::atomic::AtomicU64,
    /// of how many row groups the scan reads how many, by its filter, once it has started
    pub groups_read: Mutex<Option<(usize, usize)>>,
    /// `prune` with each STRUCT field it reads (`struct_extract` of a column) as a position past `column_ids`, and
    /// the column and field of each of those positions, worked out once
    #[allow(
        clippy::type_complexity,
        reason = "computed once: the filter and the extracts it reads"
    )]
    pub vector_prune: std::sync::OnceLock<Option<(BoundExpr, Vec<(usize, crate::planner::logical::PushedExtract)>)>>,
    /// per position `vector_prune` reads, the zones of the vectors of its column, fetched once: the table does not
    /// change while the scan reads it, so each vector's check need not ask the table again
    pub vector_zones: std::sync::OnceLock<Vec<std::sync::OnceLock<Arc<Vec<crate::catalog::ColumnZone>>>>>,
    /// per column it outputs, whether only sums read it ([`PhysicalOperator::set_columns_summed`]); empty: none
    pub summed: Vec<bool>,
}

/// A field of a STRUCT column that a scan outputs and reads without the others.
struct StructField {
    /// its position in the scan's `column_ids`
    position: usize,
    /// the way to it ([`ScanColumn::field`])
    path: Vec<usize>,
    /// the cast of the field, at `Reference(0)`, that the scan outputs, if any
    cast: Option<BoundExpr>,
}

impl StructField {
    /// Of the output at `position`, which `extract` gives from the column; `None` where that is not a field of a STRUCT,
    /// or one of a type that is only read with its column.
    fn new(position: usize, extract: &BoundExpr) -> Option<Self> {
        /// The way to the field `expr` reads, which becomes `Reference(0)` in it.
        fn take_field(expr: &mut BoundExpr) -> Option<Vec<usize>> {
            if let BoundExprKind::Cast { child, .. } = &mut expr.kind {
                return take_field(child);
            }
            let path = super::zone_map::struct_path(expr).filter(|path| !path.is_empty())?;
            let ty = expr.return_type.clone();
            let mut alone = true;
            crate::catalog::each_type(&ty, &mut |ty| {
                use pintaildb_common::types::LogicalTypeId::{Geometry, Variant};
                alone &= !matches!(ty.id(), Geometry | Variant);
            });
            *expr = BoundExpr::new(BoundExprKind::Reference(0), ty);
            alone.then_some(path)
        }
        let mut cast = extract.clone();
        let path = take_field(&mut cast)?;
        Some(Self {
            position,
            path,
            cast: Some(cast).filter(|cast| !matches!(cast.kind, BoundExprKind::Reference(_))),
        })
    }
}

impl PhysicalTableScan {
    /// `RowGroup::CheckZonemapSegments`: whether no row of the vector of `count` rows from `first_row` can pass the
    /// filters of the scan, by the row ids it holds and the statistics of its columns' segments.
    fn vector_skips(&self, ids: &RowIds, first_row: usize, count: usize) -> bool {
        if self.prune.is_none() || count == 0 {
            return false;
        }
        let Some((prune, _)) = self.vector_fields() else {
            return false;
        };
        let zone = |index: usize| self.vector_zone(index, ids, first_row, count);
        super::zone_map::never_true(&zone, prune)
    }

    /// The filter of the scan that its vectors are checked by, and the STRUCT fields it reads apart.
    fn vector_fields(&self) -> Option<&(BoundExpr, Vec<(usize, crate::planner::logical::PushedExtract)>)> {
        let prune = self.prune.as_ref()?;
        self.vector_prune
            .get_or_init(|| struct_fields_of(prune, &self.column_ids))
            .as_ref()
    }

    /// The zone of the vector of `count` rows from `first_row` of the value at `index`: a column of the scan, or
    /// past those a field of [`Self::vector_fields`]. `None` where nothing is known of it.
    fn vector_zone(
        &self,
        index: usize,
        ids: &RowIds,
        first_row: usize,
        count: usize,
    ) -> Option<crate::catalog::ColumnZone> {
        let fields: &[(usize, crate::planner::logical::PushedExtract)] =
            self.vector_fields().map_or(&[], |(_, fields)| fields);
        let cache = self.vector_zones.get_or_init(|| {
            (0..self.column_ids.len() + fields.len())
                .map(|_| std::sync::OnceLock::new())
                .collect()
        });
        if let Some((column, extract)) = index.checked_sub(self.column_ids.len()).and_then(|at| fields.get(at)) {
            let zones = cache
                .get(index)?
                .get_or_init(|| super::zone_map::vector_zones_of(&self.table, *column, Some(extract)));
            return super::zone_map::zone_of_rows(zones, first_row, count).map(Cow::into_owned);
        }
        match *self.column_ids.get(index)? {
            COLUMN_IDENTIFIER_ROW_ID => Some(crate::catalog::ColumnZone {
                min: Some(pintaildb_common::value::Value::bigint(ids.id(first_row) as i64)),
                max: Some(pintaildb_common::value::Value::bigint(
                    ids.id(first_row + count - 1) as i64
                )),
                ..crate::catalog::ColumnZone::default()
            }),
            COLUMN_IDENTIFIER_ROW_NUMBER => None,
            column => {
                let extract = self.extracts.get(index).and_then(|e| e.as_deref());
                let zones = cache
                    .get(index)?
                    .get_or_init(|| super::zone_map::vector_zones_of(&self.table, column, extract));
                super::zone_map::zone_of_rows(zones, first_row, count).map(Cow::into_owned)
            }
        }
    }

    /// What the rows of a Top-N above must pass, by its boundary as it is now, one per Top-N that has one.
    fn top_n_passes(&self) -> Arc<Vec<BoundExpr>> {
        thread_local! {
            /// the passes a thread made last, by the scan and the stamps of the filters they are of: as no two states
            /// of filters have the same stamp, they hold while the scan's filters have those stamps
            static LAST: std::cell::RefCell<(usize, Vec<u64>, Arc<Vec<BoundExpr>>)> = Default::default();
        }
        // the conjuncts of the filter, without a list of them made for each vector
        let conjuncts = || match self.filter.as_ref().map(|f| &f.kind) {
            Some(BoundExprKind::Conjunction { and: true, children }) => children.iter().chain(None),
            Some(_) => [].iter().chain(self.filter.as_ref()),
            None => [].iter().chain(None),
        };
        let filters = || {
            conjuncts().filter_map(|conjunct| match &conjunct.kind {
                BoundExprKind::TopNFilter { child, filter } => Some((child, filter)),
                _ => None,
            })
        };
        if filters().next().is_none() {
            return Arc::default();
        }
        let scan = std::ptr::from_ref(self) as usize;
        LAST.with_borrow_mut(|(of, stamps, passes)| {
            if *of != scan || !stamps.iter().copied().eq(filters().map(|(_, filter)| filter.changes())) {
                // the stamps first, so that a boundary that moves meanwhile makes them stale, not the passes
                *of = scan;
                *stamps = filters().map(|(_, filter)| filter.changes()).collect();
                *passes = Arc::new(
                    filters()
                        .filter_map(|(child, filter)| filter.expression_on((**child).clone()))
                        .collect(),
                );
            }
            passes.clone()
        })
    }

    /// Whether no row of the vector of `count` rows from `first_row` passes one of `passes`, by its zones: a Top-N
    /// boundary rules out vectors of a row group whose other rows it keeps.
    fn top_n_vector_skips(&self, passes: &[BoundExpr], ids: &RowIds, first_row: usize, count: usize) -> bool {
        if passes.is_empty() || count == 0 {
            return false;
        }
        let zone = |index: usize| self.vector_zone(index, ids, first_row, count);
        passes.iter().any(|passes| match self.column_bound(passes) {
            // the vector's zone as it is cached, not a copy of it
            Some((op, column, constant)) => {
                let zone = self
                    .column_zones(column)
                    .and_then(|zones| super::zone_map::zone_of_rows(zones, first_row, count));
                super::zone_map::zone_comparison_fails(op, zone.as_deref(), constant)
            }
            None => super::zone_map::never_true(&zone, passes),
        })
    }

    /// Of `column op constant`, a comparison of a column the scan reads as it is stored (a Top-N's boundary, as
    /// `TopNFilter::expression_on` makes it), the comparison, the position of the column and the constant.
    fn column_bound<'a>(&self, expr: &'a BoundExpr) -> Option<(pintaildb_parser::ast::ComparisonOp, usize, &'a Value)> {
        let BoundExprKind::Comparison { op, left, right } = &expr.kind else {
            return None;
        };
        let (BoundExprKind::Reference(position), BoundExprKind::Constant(constant)) = (&left.kind, &right.kind) else {
            return None;
        };
        let column = *self.column_ids.get(*position)?;
        (column != COLUMN_IDENTIFIER_ROW_ID
            && column != COLUMN_IDENTIFIER_ROW_NUMBER
            && self.extracts.get(*position).is_none_or(Option::is_none))
        .then_some((*op, *position, constant))
    }

    /// The zones of the vectors of the column at `position` of the scan, read as it is stored: those
    /// [`Self::vector_zone`] gives one of.
    fn column_zones(&self, position: usize) -> Option<&Arc<Vec<crate::catalog::ColumnZone>>> {
        let fields: &[(usize, crate::planner::logical::PushedExtract)] =
            self.vector_fields().map_or(&[], |(_, fields)| fields);
        let cache = self.vector_zones.get_or_init(|| {
            (0..self.column_ids.len() + fields.len())
                .map(|_| std::sync::OnceLock::new())
                .collect()
        });
        let column = *self.column_ids.get(position)?;
        Some(
            cache
                .get(position)?
                .get_or_init(|| super::zone_map::vector_zones_of(&self.table, column, None)),
        )
    }

    /// Whether a Top-N above has a boundary that no row of row group `group` sorts before, by the group's zone
    /// maps: the group is not read (`DynamicFilterData::CheckStatistics`).
    fn top_n_skips(&self, passes: &[BoundExpr], group: usize, rows: usize) -> bool {
        passes
            .iter()
            .any(|passes| super::zone_map::group_never_true(&self.table, &self.column_ids, group, rows, passes))
    }

    /// The conjuncts of the scan's filter.
    fn filter_conjuncts(&self) -> Vec<&BoundExpr> {
        match self.filter.as_ref().map(|f| &f.kind) {
            Some(BoundExprKind::Conjunction { and: true, children }) => children.iter().collect(),
            Some(_) => self.filter.iter().collect(),
            None => Vec::new(),
        }
    }

    /// Whether a join filter that has its keys rules out row group `group` of a table in memory by the group's
    /// zones (`DynamicFilter::CheckStatistics`): the semi join of a Top-N's late materialization, by row id.
    fn join_filter_skips(&self, group: usize, rows: usize) -> bool {
        self.filter_conjuncts().into_iter().any(|conjunct| {
            matches!(&conjunct.kind, BoundExprKind::JoinFilter { filter, .. } if filter.is_active())
                && super::zone_map::group_never_true(&self.table, &self.column_ids, group, rows, conjunct)
        })
    }

    /// Whether a join filter on the row id that has its keys rules out the `count` rows from `first_row` of a
    /// table in memory, whose ids `ids` gives: as C++ checks each vector of a row group by its row ids.
    fn row_id_filter_skips(&self, ids: &RowIds, first_row: usize, count: usize) -> bool {
        let Some(at) = self.column_ids.iter().position(|&c| c == COLUMN_IDENTIFIER_ROW_ID) else {
            return false;
        };
        if count == 0 {
            return false;
        }
        let zone = |index: usize| {
            (index == at).then(|| crate::catalog::ColumnZone {
                min: Some(Value::bigint(ids.id(first_row) as i64)),
                max: Some(Value::bigint(ids.id(first_row + count - 1) as i64)),
                ..Default::default()
            })
        };
        self.filter_conjuncts().into_iter().any(|conjunct| {
            matches!(&conjunct.kind, BoundExprKind::JoinFilter { filter, child, .. }
                if filter.is_active() && matches!(child.kind, BoundExprKind::Reference(i) if i == at))
                && super::zone_map::never_true(&zone, conjunct)
        })
    }

    /// What the columns of a scan are for rows of a chunk that starts at `first_row`.
    fn scan_columns(
        &self,
        chunk: &DataChunk,
        ids: &RowIds,
        first_row: usize,
        columns: Option<&[Result<usize, Vector>]>,
    ) -> Result<Vec<Vector>> {
        (0..self.column_ids.len())
            .map(|position| self.scan_column(position, chunk, ids, first_row, columns))
            .collect()
    }

    /// The vector of [`Self::scan_columns`] at `position`.
    fn scan_column(
        &self,
        position: usize,
        chunk: &DataChunk,
        ids: &RowIds,
        first_row: usize,
        columns: Option<&[Result<usize, Vector>]>,
    ) -> Result<Vector> {
        // a column nothing reads, the row id included
        if let Some(Err(unread)) = columns.map(|columns| &columns[position]) {
            return Ok(unread.clone());
        }
        let i = self.column_ids[position];
        if i == COLUMN_IDENTIFIER_ROW_ID {
            return ids.vector(first_row, chunk.len());
        }
        if i == COLUMN_IDENTIFIER_ROW_NUMBER {
            return Vector::sequence(LogicalType::BIGINT, first_row as i64 + 1, 1);
        }
        Ok(match columns.map(|columns| &columns[position]) {
            None => chunk.column(i).clone(),
            Some(Ok(at)) => chunk.column(*at).clone(),
            Some(Err(_)) => unreachable!("taken above"),
        })
    }

    /// The filter, then the columns it may be the only one to read, of a chunk that was scanned.
    fn finish_chunk(&self, result: DataChunk) -> Result<Option<DataChunk>> {
        self.finish_chunk_with(result, &[], None)
    }

    /// The VARIANT columns of a chunk of the columns at `positions` that row group `group` of `source` stores
    /// shredded, marked as such (`SHREDDED_VECTOR`).
    fn mark_shredded(
        &self,
        positions: &[usize],
        mut chunk: DataChunk,
        group: Option<(&dyn TableSource, usize)>,
    ) -> DataChunk {
        let Some((source, group)) = group else {
            return chunk;
        };
        for (at, &position) in positions.iter().enumerate() {
            let column = self.column_ids[position];
            let pushed = self.extracts.get(position).is_some_and(Option::is_some);
            // a VARIANT a row group gives is flat, as `ColumnData::Select` gives it, and shredded if stored so
            if !pushed
                && self
                    .table
                    .columns
                    .get(column)
                    .is_some_and(|c| c.ty.id() == pintaildb_common::types::LogicalTypeId::Variant)
            {
                let rows = chunk.len();
                let vector = &mut chunk.columns_mut()[at];
                if vector.vector_type() == pintaildb_common::vector::VectorType::Dictionary {
                    vector.flatten(rows);
                }
                if source.variant_group_shredded(group, column) {
                    vector.set_shredded();
                }
            }
        }
        chunk
    }

    /// The VARIANT fields at `positions` of row group `group` of `rows` rows, computed: read from the typed
    /// part, or from the column where some value is not there.
    fn group_fields(
        &self,
        source: &dyn TableSource,
        group: usize,
        positions: &[usize],
        rows: usize,
    ) -> Result<Vec<(usize, Vector)>> {
        let mut fields = Vec::with_capacity(positions.len());
        for &position in positions {
            let extract = self.extracts[position].as_ref().expect("a pushed field");
            let (keys, rest) = extract.variant_path.as_ref().expect("a field by keys");
            let column = self.column_ids[position];
            let (expression, input) = match source.variant_field(group, column, keys)? {
                Some(field) => (rest, field),
                None => (
                    &extract.expression,
                    source.read_group(group, &[column])?.column(0).clone(),
                ),
            };
            let chunk = DataChunk::from_columns(vec![input], rows);
            fields.push((
                position,
                crate::execution::expression_executor::execute(expression, &chunk)?,
            ));
        }
        Ok(fields)
    }

    /// The fields of STRUCT columns that the scan outputs, which it can read without the others of the column.
    fn struct_fields(&self) -> Vec<StructField> {
        if self.extracts.iter().all(Option::is_none) {
            return Vec::new();
        }
        // (a filter reads the column of its position as it is stored)
        let filtered = self.filter.as_ref().map(referenced_positions).unwrap_or_default();
        let output = |position: &usize| self.projection.as_ref().is_none_or(|p| p.contains(position));
        self.extracts
            .iter()
            .enumerate()
            .filter(|(position, _)| output(position) && !filtered.contains(position))
            .filter_map(|(position, extract)| StructField::new(position, &extract.as_ref()?.expression))
            .collect()
    }

    /// Of a chunk whose columns at the positions of `fields` are those fields, what the scan outputs of them there: the
    /// fields, cast or not. Gives their positions.
    fn finish_fields(fields: &[StructField], columns: &mut [Vector], rows: usize) -> Result<Vec<usize>> {
        for field in fields {
            if let Some(cast) = &field.cast {
                let input = DataChunk::from_columns(vec![columns[field.position].clone()], rows);
                columns[field.position] = crate::execution::expression_executor::execute(cast, &input)?;
            }
        }
        Ok(fields.iter().map(|field| field.position).collect())
    }

    /// The positions of the scan's outputs that are VARIANT fields by keys, which can be read for themselves.
    fn variant_fields(&self) -> Vec<usize> {
        (0..self.column_ids.len())
            .filter(|&p| {
                self.extracts
                    .get(p)
                    .is_some_and(|e| e.as_ref().is_some_and(|e| e.variant_path.is_some()))
                    && self
                        .projection
                        .as_ref()
                        .is_some_and(|projection| projection.contains(&p))
            })
            .collect()
    }

    /// [`Self::finish_chunk`] of a chunk whose positions `done` have their fields already.
    fn finish_chunk_with(
        &self,
        mut result: DataChunk,
        done: &[usize],
        group: Option<(&dyn TableSource, usize)>,
    ) -> Result<Option<DataChunk>> {
        self.rows_read
            .fetch_add(result.len() as u64, std::sync::atomic::Ordering::Relaxed);
        // the filter reads what it scans, so the columns go after that and before the slice
        let mut selected = None;
        if let Some(filter) = &self.filter {
            let (sel, matched) = select(filter, &result)?;
            if matched == 0 {
                return Ok(None);
            }
            if matched != result.len() {
                selected = Some((sel, matched));
            }
        }
        let positions: Vec<usize> = match &self.projection {
            Some(positions) => positions.clone(),
            None => (0..result.column_count()).collect(),
        };
        if self.projection.is_some() {
            let columns = positions.iter().map(|&p| result.column(p).clone()).collect();
            result = DataChunk::from_columns(columns, result.len());
        }
        if let Some((sel, matched)) = selected {
            result.slice(&sel, matched);
        }
        let result = self.extract_fields(&positions, result, done)?;
        Ok(Some(self.mark_shredded(&positions, result, group)))
    }

    /// The fields pushed into the scan, of the columns they are of, in a chunk of the columns at `positions`.
    fn extract_fields(&self, positions: &[usize], result: DataChunk, done: &[usize]) -> Result<DataChunk> {
        if self.extracts.iter().all(Option::is_none) {
            return Ok(result);
        }
        let mut columns = Vec::with_capacity(positions.len());
        for (at, &position) in positions.iter().enumerate() {
            let column = result.column(at).clone();
            columns.push(match self.extracts.get(position) {
                Some(Some(extract)) if !done.contains(&position) => {
                    let input = DataChunk::from_columns(vec![column], result.len());
                    crate::execution::expression_executor::execute(&extract.expression, &input)?
                }
                _ => column,
            });
        }
        Ok(DataChunk::from_columns(columns, result.len()))
    }

    /// The next rows of an index scan that have any left after the filter: those of one chunk. Rows in a file are read
    /// from there, and the others stay in it.
    fn next_index_chunk(
        &self,
        rows: &[usize],
        next: &mut usize,
        ids: &RowIds,
        cursor: &mut Option<FileScan>,
    ) -> Result<Option<DataChunk>> {
        while *next < rows.len() {
            let index = rows[*next] / STANDARD_VECTOR_SIZE;
            let first_row = index * STANDARD_VECTOR_SIZE;
            let mut selected = Vec::new();
            while let Some(row) = rows.get(*next).filter(|row| **row / STANDARD_VECTOR_SIZE == index) {
                selected.push((*row - first_row) as u32);
                *next += 1;
            }
            let storage;
            let chunk = match cursor {
                Some(scan) => Cow::Owned(scan.cursor.chunk(index)?),
                None => {
                    storage = self.table.rows()?;
                    Cow::Borrowed(storage.chunk(index))
                }
            };
            let mut columns = self.scan_columns(&chunk, ids, first_row, cursor.as_ref().map(|c| &c.columns[..]))?;
            let done = Self::finish_fields(FileScan::fields_given(cursor.as_ref()), &mut columns, chunk.len())?;
            let mut result = DataChunk::from_columns(columns, chunk.len());
            let count = selected.len();
            result.slice(&SelectionVector::from_vec(selected), count);
            if let Some(result) = self.finish_chunk_with(result, &done, None)? {
                return Ok(Some(result));
            }
        }
        Ok(None)
    }

    /// [`Self::file_columns`], with the positions `skip` read some other way, and only the fields `fields` of theirs.
    #[allow(clippy::type_complexity, reason = "the three parts of a FileScan")]
    fn file_columns_without(
        &self,
        skip: &[usize],
        fields: &[StructField],
    ) -> (Vec<ScanColumn>, Vec<LogicalType>, Vec<Result<usize, Vector>>) {
        let mut used = vec![self.projection.is_none(); self.column_ids.len()];
        for &position in self.projection.iter().flatten() {
            used[position] = !skip.contains(&position);
        }
        if let Some(filter) = &self.filter {
            filter.clone().walk_mut(&mut |e| {
                if let BoundExprKind::Reference(position) = e.kind {
                    used[position] = true;
                }
            });
        }
        let mut read = Vec::new();
        let mut columns = Vec::with_capacity(self.column_ids.len());
        for (position, &column) in self.column_ids.iter().enumerate() {
            if column == COLUMN_IDENTIFIER_ROW_ID || column == COLUMN_IDENTIFIER_ROW_NUMBER {
                // stands for the sequence that `get_data` makes, when something reads it
                if used[position] {
                    columns.push(Ok(usize::MAX));
                } else {
                    columns.push(Err(Vector::new(LogicalType::BIGINT, 1)));
                }
            } else if used[position] {
                let field = fields.iter().find(|field| field.position == position);
                read.push(ScanColumn {
                    column,
                    field: field.map(|field| field.path.clone()).unwrap_or_default(),
                });
                columns.push(Ok(read.len() - 1));
            } else {
                columns.push(Err(Vector::new(
                    self.table.columns[column].ty.clone(),
                    STANDARD_VECTOR_SIZE,
                )));
            }
        }
        let types = read.iter().map(|c| self.table.columns[c.column].ty.clone()).collect();
        (read, types, columns)
    }

    /// [`PhysicalOperator::parallel_source`] of a table still in its file: a morsel is a row group,
    /// when the groups of the file are those of the table (all full but the last).
    fn parallel_file_source(&self, source: Arc<dyn TableSource>) -> Option<(SharedSourceState, usize)> {
        let group_rows = self.table.row_group_size();
        let groups = source.group_count();
        let rows = source.row_count();
        if groups == 0 || rows < MIN_PARALLEL_ROWS {
            return None;
        }
        // the zone maps are per group of the table, which are those of the file only when they line up
        let aligned = group_rows.is_multiple_of(STANDARD_VECTOR_SIZE) && TableCursor::is_aligned(&*source, group_rows);
        let starts = group_starts(&*source);
        let ids = self.table.row_ids(rows);
        let wanted = if aligned {
            groups_to_scan(&self.table, &self.column_ids, self.prune.as_ref(), rows)
        } else {
            self.source_zones(&source, &starts, &ids, rows)
                .groups_to_scan(self.prune.as_ref())
        };
        self.count_groups(&wanted);
        // the fields of VARIANTs by keys, which can be read from the typed part
        let fields = self.variant_fields();
        let struct_fields = self.struct_fields();
        let (read, types, columns) = self.file_columns_without(&fields, &struct_fields);
        let scan = FileScan {
            cursor: TableCursor::of_fields(source.clone(), read.clone(), types.clone(), group_rows),
            columns,
            struct_fields,
        };
        // a file of fewer groups than twice the threads: each group in parts, about four morsels for each thread, with
        // at least `MIN_PART_VECTORS` vectors in each, as a thread that takes less than that waits more than it works
        let threads = super::temporary::current().threads().max(1);
        let vectors = group_rows.min(rows).div_ceil(STANDARD_VECTOR_SIZE);
        let parts = if groups < 2 * threads {
            (4 * threads).div_ceil(groups).min(vectors / MIN_PART_VECTORS).max(1)
        } else {
            1
        };
        let shared = if parts > 1 {
            (0..groups)
                .map(|_| SharedGroup {
                    chunks: SleepingMutex::default(),
                    left: AtomicUsize::new(parts),
                })
                .collect()
        } else {
            Vec::new()
        };
        Some((
            Box::new(ParallelFileScan {
                source,
                read,
                types,
                scan,
                ids,
                rows,
                groups: wanted,
                starts,
                fields,
                parts,
                shared,
            }),
            groups * parts,
        ))
    }

    /// What the file knows of its row groups, where they are not those of the table.
    fn source_zones(
        &self,
        source: &Arc<dyn TableSource>,
        starts: &[usize],
        ids: &Arc<RowIds>,
        rows: usize,
    ) -> SourceZones {
        SourceZones::new(
            &self.table,
            source.clone(),
            &self.column_ids,
            starts.to_vec(),
            ids.clone(),
            rows,
        )
    }

    /// Notes which row groups the scan reads, for a profile.
    fn count_groups(&self, wanted: &[bool]) {
        *self.groups_read.lock() = Some((wanted.iter().filter(|wanted| **wanted).count(), wanted.len()));
    }

    /// The chunks of row group `index` of a file, as its morsel gives them: read whole, then by vector, or for a
    /// filter its rows that pass. Of only the rows `part` of the group, if given ([`Self::part_starts`]).
    fn scan_file_group(
        &self,
        state: &ParallelFileScan,
        index: usize,
        part: Option<std::ops::Range<usize>>,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        if !state.groups.get(index).is_none_or(|g| *g) {
            return Ok(());
        }
        let group_start = state.starts[index];
        if self.filter.is_some() {
            let group_rows = state.source.group_rows(index);
            let rows = group_rows.min(state.rows.saturating_sub(group_start));
            let part = part.map_or(0..rows, |part| part.start.min(rows)..part.end.min(rows));
            return self.scan_group_filtered(&*state.source, index, group_start, rows, part, &state.ids, emit);
        }
        // the vectors that stand for columns nothing reads, made here rather than cloned from those the threads share:
        // a vector's clone counts in its buffer, which all threads would count in at once, chunk after chunk
        let unread: Vec<Result<usize, Vector>> = state
            .scan
            .columns
            .iter()
            .map(|column| match column {
                Ok(at) => Ok(*at),
                Err(unread) => Err(Vector::new(unread.logical_type().clone(), 1)),
            })
            .collect();
        // a vector of each column at a time where the source can (`ColumnData::Scan`), else the group at once
        let mut vectors = if state.read.is_empty() {
            None
        } else {
            state.source.group_vectors(index, &state.read)?
        };
        let mut group = ColumnDataCollection::new(state.types.clone());
        if vectors.is_none() {
            let columns: Vec<usize> = state.read.iter().map(|read| read.column).collect();
            group.append_shared(&state.source.read_group(index, &columns)?);
        }
        // the fields that a reader gives; a group read at once has whole columns
        let struct_fields: &[StructField] = match &vectors {
            Some(_) => &state.scan.struct_fields,
            None => &[],
        };
        let group_rows = match &vectors {
            Some(vectors) => vectors.rows(),
            None => group.len(),
        };
        let fields = self.group_fields(&*state.source, index, &state.fields, group_rows)?;
        // without a filter, fields or extracts, a chunk is only the columns of the projection, made as they go out
        let projected = self
            .projection
            .as_ref()
            .filter(|_| self.filter.is_none() && fields.is_empty() && self.extracts.iter().all(Option::is_none));
        // the vectors of the part
        let wanted = match &part {
            Some(part) => part.start / STANDARD_VECTOR_SIZE..part.end.div_ceil(STANDARD_VECTOR_SIZE),
            None => 0..usize::MAX,
        };
        if let (Some(part), Some(vectors)) = (&part, &mut vectors) {
            vectors.read_part(part.clone())?;
        }
        let mut rows_read = 0;
        let mut chunks = group.chunks().skip(wanted.start);
        let mut next_vector: Option<DataChunk>;
        for local in wanted {
            let chunk = match &mut vectors {
                Some(vectors) => {
                    // the last chunk is let go first: while it holds the reader's buffers, the reader can't fill them
                    // again, and makes new ones
                    next_vector = None;
                    match vectors.next_chunk()? {
                        Some(chunk) => &*next_vector.insert(chunk),
                        None => break,
                    }
                }
                None => match chunks.next() {
                    Some(chunk) => chunk,
                    None => break,
                },
            };
            let first_row = group_start + local * STANDARD_VECTOR_SIZE;
            let count = chunk.len().min(state.rows.saturating_sub(first_row));
            if count == 0 {
                break;
            }
            if self.vector_skips(&state.ids, first_row, count) {
                continue;
            }
            if let Some(positions) = projected {
                let columns = positions
                    .iter()
                    .map(|&position| self.scan_column(position, chunk, &state.ids, first_row, Some(&unread)))
                    .collect::<Result<Vec<_>>>()?;
                let mut result = DataChunk::from_columns(columns, chunk.len());
                if count < chunk.len() {
                    result.slice(&SelectionVector::from_vec((0..count as u32).collect()), count);
                }
                rows_read += result.len();
                emit(self.mark_shredded(positions, result, Some((&*state.source, index))))?;
                continue;
            }
            let mut columns = self.scan_columns(chunk, &state.ids, first_row, Some(&unread))?;
            for (position, field) in &fields {
                columns[*position] = field.range(local * STANDARD_VECTOR_SIZE, chunk.len());
            }
            let mut done = Self::finish_fields(struct_fields, &mut columns, chunk.len())?;
            done.extend(&state.fields);
            let mut result = DataChunk::from_columns(columns, chunk.len());
            if count < chunk.len() {
                result.slice(&SelectionVector::from_vec((0..count as u32).collect()), count);
            }
            if let Some(result) = self.finish_chunk_with(result, &done, Some((&*state.source, index)))? {
                emit(result)?;
            }
        }
        // counted once for the group, rather than by every thread for every chunk
        self.rows_read
            .fetch_add(rows_read as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(())
    }

    /// Where the parts of group `group` start, and its end, if each is read on its own
    /// ([`TableSource::part_starts`]). With a filter each part is some of the filter's windows, whole ones.
    fn part_starts(&self, state: &ParallelFileScan, group: usize) -> Result<Option<Vec<usize>>> {
        if !state.fields.is_empty() {
            return Ok(None);
        }
        let starts = state.source.part_starts(group, &state.read, state.parts)?;
        if self.filter.is_none() || starts.is_none() {
            return Ok(starts);
        }
        let rows = state.source.group_rows(group);
        let windows = rows.div_ceil(FILTER_WINDOW);
        Ok(Some(
            (0..=state.parts)
                .map(|part| (part * windows / state.parts * FILTER_WINDOW).min(rows))
                .collect(),
        ))
    }

    /// The chunks of group `group` of a file that its morsels share, read by the first of them to ask.
    fn shared_group(&self, state: &ParallelFileScan, group: usize) -> Result<Arc<Vec<DataChunk>>> {
        // a group another thread is reading: read a later group no one has read yet meanwhile, so that groups are read
        // side by side as when each was one morsel
        if state.shared[group].chunks.try_lock().is_none() {
            for later in group + 1..state.shared.len() {
                if let Some(mut slot) = state.shared[later].chunks.try_lock()
                    && matches!(*slot, GroupChunks::Unread)
                {
                    *slot = match self.read_shared_group(state, later) {
                        Ok(chunks) => GroupChunks::Read(chunks),
                        Err(error) => GroupChunks::Failed(error),
                    };
                    break;
                }
            }
        }
        let mut slot = state.shared[group].chunks.lock();
        match &*slot {
            GroupChunks::Read(chunks) => return Ok(chunks.clone()),
            GroupChunks::Failed(error) => return Err(error.clone()),
            GroupChunks::Done => return Ok(Arc::new(Vec::new())),
            GroupChunks::Unread => {}
        }
        match self.read_shared_group(state, group) {
            Ok(chunks) => {
                *slot = GroupChunks::Read(chunks.clone());
                Ok(chunks)
            }
            Err(error) => {
                *slot = GroupChunks::Failed(error.clone());
                Err(error)
            }
        }
    }

    fn read_shared_group(&self, state: &ParallelFileScan, group: usize) -> Result<Arc<Vec<DataChunk>>> {
        let mut chunks = Vec::new();
        self.scan_file_group(state, group, None, &mut |chunk| {
            chunks.push(chunk);
            Ok(())
        })?;
        Ok(Arc::new(chunks))
    }
}

/// See [`PhysicalTableScan::filter_plan`].
struct FilterPlan<'a> {
    /// the conjuncts, those of the same columns that follow each other merged
    merged: Vec<FilterConjunct<'a>>,
    /// the fields of STRUCT columns that the conjuncts read without the others, each at a position past `column_ids`
    fields: Vec<FilterField>,
    /// per position, what stands in a chunk for a column no filter has read yet
    unread: Vec<Vector>,
}

/// A field of a STRUCT column that a filtered scan reads for its filter ([`FilterPlan::fields`]).
struct FilterField {
    column: ScanColumn,
    /// the field, of the column at `Reference(0)`
    expression: BoundExpr,
}

/// A conjunct of a [`FilterPlan`].
struct FilterConjunct<'a> {
    expr: std::borrow::Cow<'a, BoundExpr>,
    /// the positions it reads
    positions: Vec<usize>,
    /// of a column of integers compared with constants, the range of values it keeps
    range: Option<(i64, i64)>,
    /// those of `positions` that neither a later conjunct nor the output reads
    last_read: Vec<usize>,
}

/// The rows of a window that the first conjuncts of a filter keep ([`PhysicalTableScan::mark_part`]).
struct Marked {
    /// a bit for each row, 64 to a word; none before the first conjunct
    marks: Vec<u64>,
    /// how many rows are marked
    count: usize,
    /// how many conjuncts have been tested
    conjuncts: usize,
}

impl Marked {
    /// The lengths of the chunks that [`output_chunks`] makes of the rows by vector, for a window that starts with one.
    fn chunk_lengths(&self) -> impl Iterator<Item = usize> {
        let mut vectors = self
            .marks
            .chunks(STANDARD_VECTOR_SIZE / 64)
            .map(|words| words.iter().map(|word| word.count_ones() as usize).sum::<usize>())
            .peekable();
        std::iter::from_fn(move || {
            let mut length = vectors.next()?;
            while let Some(next) = vectors.next_if(|next| length + next <= STANDARD_VECTOR_SIZE) {
                length += next;
            }
            Some(length)
        })
        .filter(|&length| length > 0)
    }
}

/// The rows of a row group a filtered scan reads and filters at once: a few vectors, so that a thread holds a part of
/// the group rather than all of it, and the filters' work per pass is spread over enough rows.
const FILTER_WINDOW: usize = 16 * STANDARD_VECTOR_SIZE;

/// Of how many rows of a window of a filtered scan fewer than one have to be kept for the chunks of the window to
/// get their values as their own ([`PhysicalTableScan::filter_part`]).
const OWN_ROWS_FRACTION: usize = 8;

/// How many rows a filtered scan gives in a chunk at least, if there are more, where it reads lists, arrays or structs for
/// it: vectors are put together up to these, not up to a full chunk ([`output_chunks`]).
const ENOUGH_NESTED_ROWS: usize = 128;

/// Of a window of a filtered scan, one row in this many or fewer left: the columns of the filter's next parts are read
/// at those rows, not whole ([`PhysicalTableScan::mark_part`]).
const FEW_MARKED: usize = 8;

/// The positions in `column_ids` that an expression reads.
/// Whether an aggregate of this kind keeps a value of each of its rows, for what its states take: not those that keep
/// numbers or one value, nor `arg_min` and `arg_max`, which keep one row of a group.
fn keeps_rows(kind: crate::function::aggregates::AggregateKind) -> bool {
    !kind.is_order_independent() && !kind.keeps_best_row()
}

fn referenced_positions(expr: &BoundExpr) -> Vec<usize> {
    let mut positions = Vec::new();
    expr.clone().walk_mut(&mut |e| {
        if let BoundExprKind::Reference(position) = e.kind
            && !positions.contains(&position)
        {
            positions.push(position);
        }
    });
    positions
}

impl PhysicalTableScan {
    /// The chunks of the next row group a filtered scan reads (of those before `rows`, that the zone maps and a
    /// top N leave), into `emit`; `false` once no group is left. `source` is the table's as the scan started, whose
    /// groups start at `starts`; `zones` are those of its groups, unless these are the groups of the table.
    #[allow(clippy::too_many_arguments, reason = "the parts of the state of a scan")]
    fn next_filtered_group(
        &self,
        source: &dyn TableSource,
        next_group: &mut usize,
        starts: &[usize],
        rows: usize,
        groups: &[bool],
        zones: Option<&SourceZones>,
        ids: &RowIds,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<bool> {
        loop {
            if *next_group >= source.group_count() {
                return Ok(false);
            }
            let group = *next_group;
            *next_group += 1;
            let first_row = starts[group];
            if first_row >= rows || !groups.get(group).is_none_or(|g| *g) {
                continue;
            }
            let passes = self.top_n_passes();
            let skips = match zones {
                Some(zones) => passes.iter().any(|passes| zones.never_true(group, passes)),
                None => self.top_n_skips(&passes, group, rows),
            };
            if skips {
                continue;
            }
            let group_rows = source.group_rows(group).min(rows - first_row);
            self.scan_group_filtered(source, group, first_row, group_rows, 0..group_rows, ids, emit)?;
            return Ok(true);
        }
    }

    /// `TableScanState` with table filters, on a row group of a table in its file: the conjuncts of the
    /// filter one by one (those of one column first), each reading its columns only for the rows the ones
    /// before kept (`ColumnData::Select`), then the columns of the output for the rows left, in chunks.
    #[allow(clippy::too_many_arguments, reason = "the parts of a scan of one row group")]
    fn scan_group_filtered(
        &self,
        source: &dyn TableSource,
        group: usize,
        first_row: usize,
        group_rows: usize,
        part: std::ops::Range<usize>,
        ids: &RowIds,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        // these are read as the fields they are, whether the source gives the field or the column
        let struct_fields = self.struct_fields();
        let mut plan = self.filter_plan(Some(&struct_fields));
        let field_at = |position: usize| struct_fields.iter().find(|field| field.position == position);
        let done: Vec<usize> = struct_fields.iter().map(|field| field.position).collect();
        let read_at = |position: usize| ScanColumn {
            column: self.column_ids[position],
            field: field_at(position).map(|field| field.path.clone()).unwrap_or_default(),
        };
        // what the scan outputs at `position`, of the column that was read for it
        let field_of = |position: usize, column: Vector, rows: usize| match &self.extracts.get(position) {
            Some(Some(extract)) if field_at(position).is_some() => {
                let input = DataChunk::from_columns(vec![column], rows);
                crate::execution::expression_executor::execute(&extract.expression, &input)
            }
            _ => Ok(column),
        };
        // a column to ask the source for its reader: one that is read, as the reader of a STRUCT is one of all its fields
        let positions = self.column_ids.len();
        let stored = |position: &usize| {
            !matches!(
                self.column_ids[*position],
                COLUMN_IDENTIFIER_ROW_ID | COLUMN_IDENTIFIER_ROW_NUMBER
            )
        };
        let is_read = |position: &usize| {
            self.projection.as_ref().is_none_or(|p| p.contains(position))
                || plan.merged.iter().any(|conjunct| conjunct.positions.contains(position))
        };
        let first_column = (0..positions)
            .find(|position| stored(position) && is_read(position))
            .or_else(|| (!plan.fields.is_empty()).then_some(positions))
            .or_else(|| (0..positions).find(stored));
        // `RowGroup::Scan` with the filters: a vector at a time, each column read by a reader that keeps its place,
        // where the source has them for the group (no deleted rows) and no VARIANT fields are read per group
        let mut readers: Vec<Option<Box<dyn ColumnVectors>>> = plan.unread.iter().map(|_| None).collect();
        let windowed = match first_column {
            Some(position) if self.variant_fields().is_empty() => {
                let column = match position.checked_sub(positions) {
                    Some(field) => plan.fields[field].column.clone(),
                    None => read_at(position),
                };
                readers[position] = source.column_vectors(group, &column)?;
                if let Some(reader) = &mut readers[position] {
                    reader.read_part(part.clone());
                }
                readers[position].is_some()
            }
            _ => false,
        };
        if !windowed {
            // the columns are read whole
            plan = self.filter_plan(None);
            let whole_part = part.len() >= group_rows;
            let mut fetch = |position: usize, selection: &[u32]| -> Result<Vector> {
                match self.column_ids[position] {
                    COLUMN_IDENTIFIER_ROW_ID => {
                        let mut ids = ids.vector(first_row, group_rows)?;
                        ids.slice(&SelectionVector::from_vec(selection.to_vec()), selection.len());
                        Ok(ids)
                    }
                    COLUMN_IDENTIFIER_ROW_NUMBER => {
                        let mut numbers = Vector::sequence(LogicalType::BIGINT, first_row as i64 + 1, 1)?;
                        numbers.slice(&SelectionVector::from_vec(selection.to_vec()), selection.len());
                        Ok(numbers)
                    }
                    // a part of the group reads only its rows, which the threads of the other parts don't
                    column if !whole_part => {
                        let vector = source.fetch_rows_of_part(group, column, selection)?;
                        field_of(position, vector, selection.len())
                    }
                    column => field_of(position, source.fetch_rows(group, column, selection)?, selection.len()),
                }
            };
            return self.filter_part(
                source, group, first_row, group_rows, part, ids, &plan, &done, &mut fetch, false, emit,
            );
        }
        for start in part.clone().step_by(FILTER_WINDOW) {
            let window = start..(start + FILTER_WINDOW).min(part.end);
            let mut fetch = |position: usize, selection: &[u32]| -> Result<Vector> {
                let relative =
                    || SelectionVector::from_vec(selection.iter().map(|&row| row - window.start as u32).collect());
                let filter_field = position.checked_sub(positions).map(|field| &plan.fields[field]);
                match filter_field.map_or_else(|| self.column_ids[position], |field| field.column.column) {
                    COLUMN_IDENTIFIER_ROW_ID => {
                        let mut ids = ids.vector(first_row + window.start, window.len())?;
                        ids.slice(&relative(), selection.len());
                        Ok(ids)
                    }
                    COLUMN_IDENTIFIER_ROW_NUMBER => {
                        let first = (first_row + window.start) as i64 + 1;
                        let mut numbers = Vector::sequence(LogicalType::BIGINT, first, 1)?;
                        numbers.slice(&relative(), selection.len());
                        Ok(numbers)
                    }
                    column => {
                        if readers[position].is_none() {
                            let column = filter_field.map_or_else(|| read_at(position), |field| field.column.clone());
                            readers[position] = source.column_vectors(group, &column)?;
                            if let Some(reader) = &mut readers[position] {
                                reader.read_part(part.clone());
                            }
                        }
                        match &mut readers[position] {
                            // the vectors of the window that `selection` has rows of: the output's columns are read
                            // a chunk of them at a time, which [`output_chunks`] makes of whole vectors
                            Some(reader) => {
                                let vector_of = |row: &u32| *row as usize / STANDARD_VECTOR_SIZE;
                                let first = selection.first().map_or(0, vector_of) * STANDARD_VECTOR_SIZE;
                                let last = selection.last().map_or(0, |row| vector_of(row) + 1) * STANDARD_VECTOR_SIZE;
                                let window = first.max(window.start)..last.min(window.end);
                                let vector = reader.select(window, selection)?;
                                match field_at(position).and_then(|field| field.cast.as_ref()) {
                                    Some(cast) => {
                                        let input = DataChunk::from_columns(vec![vector], selection.len());
                                        crate::execution::expression_executor::execute(cast, &input)
                                    }
                                    None => Ok(vector),
                                }
                            }
                            None => {
                                let vector = source.fetch_rows_of_part(group, column, selection)?;
                                match filter_field {
                                    Some(field) => {
                                        let input = DataChunk::from_columns(vec![vector], selection.len());
                                        crate::execution::expression_executor::execute(&field.expression, &input)
                                    }
                                    None => field_of(position, vector, selection.len()),
                                }
                            }
                        }
                    }
                }
            };
            self.filter_part(
                source,
                group,
                first_row,
                group_rows,
                window.clone(),
                ids,
                &plan,
                &done,
                &mut fetch,
                true,
                emit,
            )?;
        }
        Ok(())
    }

    /// The conjuncts of the filter in the order a filtered scan evaluates them, with what they read, and the vectors
    /// that stand for columns no filter has read yet: made once for a row group, for each part of it the scan filters.
    /// With `outputs`, the fields the scan outputs, the fields that the filter reads of STRUCT columns are read without
    /// the others too.
    fn filter_plan(&self, outputs: Option<&[StructField]>) -> FilterPlan<'_> {
        use std::borrow::Cow;
        let filter = self.filter.as_ref().expect("a filtered scan has a filter");
        let of_fields = outputs.and_then(|outputs| self.filter_fields(filter, outputs));
        let (conjuncts, fields): (Vec<Cow<'_, BoundExpr>>, _) = match of_fields {
            Some((filter, fields)) => match filter.kind {
                BoundExprKind::Conjunction { and: true, children } => {
                    (children.into_iter().map(Cow::Owned).collect(), fields)
                }
                _ => (vec![Cow::Owned(filter)], fields),
            },
            None => match &filter.kind {
                BoundExprKind::Conjunction { and: true, children } => {
                    (children.iter().map(Cow::Borrowed).collect(), Vec::new())
                }
                _ => (vec![Cow::Borrowed(filter)], Vec::new()),
            },
        };
        let mut conjuncts: Vec<(Cow<'_, BoundExpr>, Vec<usize>)> = conjuncts
            .into_iter()
            .map(|conjunct| {
                let positions = referenced_positions(&conjunct);
                (conjunct, positions)
            })
            .collect();
        let type_of = |position: usize| -> LogicalType {
            if let Some(field) = position.checked_sub(self.column_ids.len()) {
                return fields[field].expression.return_type.clone();
            }
            match self.column_ids[position] {
                COLUMN_IDENTIFIER_ROW_ID | COLUMN_IDENTIFIER_ROW_NUMBER => LogicalType::BIGINT,
                column => self.table.columns[column].ty.clone(),
            }
        };
        // of those of as many columns, a join filter that has its keys goes first: it hashes an integer
        // and often drops most rows. Then come those of numbers, then those that read strings. A join
        // filter that drops too few rows for now goes last, so that its column is only read for the rows
        // the others keep. After those of any number of columns come those that make a text for each row, in the order
        // of `order_scan_filters`, unless one of the conjuncts can fail, whose guards may be among them, or is a barrier
        let texts_last = !conjuncts
            .iter()
            .any(|(conjunct, _)| reorder_filter::stays(conjunct) || reorder_filter::has_barrier(conjunct));
        let cost = |conjunct: &BoundExpr, positions: &[usize]| match &conjunct.kind {
            BoundExprKind::JoinFilter { filter, .. } => {
                if filter.is_active() && !filter.is_paused() {
                    0
                } else {
                    3
                }
            }
            _ if positions
                .iter()
                .all(|&position| type_of(position).id() != pintaildb_common::types::LogicalTypeId::Varchar) =>
            {
                1
            }
            _ => 2,
        };
        conjuncts.sort_by_cached_key(|(conjunct, positions)| {
            if texts_last && reorder_filter::makes_text(conjunct) {
                (usize::MAX, 0)
            } else {
                (positions.len(), cost(conjunct, positions))
            }
        });
        // those of the same columns that follow each other are one pass over their rows, each seeing the rows the
        // ones before it kept (`SelectAnd`), as they would one after another
        let mut merged: Vec<(std::borrow::Cow<'_, BoundExpr>, Vec<usize>)> = Vec::with_capacity(conjuncts.len());
        for (conjunct, positions) in conjuncts {
            match merged.last_mut() {
                Some((last, last_positions)) if *last_positions == positions => {
                    let mut children = match &last.kind {
                        BoundExprKind::Conjunction { and: true, children }
                            if matches!(last, std::borrow::Cow::Owned(_)) =>
                        {
                            children.clone()
                        }
                        _ => vec![last.as_ref().clone()],
                    };
                    children.push(conjunct.into_owned());
                    *last = std::borrow::Cow::Owned(BoundExpr::new(
                        BoundExprKind::Conjunction { and: true, children },
                        LogicalType::BOOLEAN,
                    ));
                }
                _ => merged.push((conjunct, positions)),
            }
        }
        let reads: Vec<Vec<usize>> = merged.iter().map(|(_, positions)| positions.clone()).collect();
        let in_output = |position: usize| {
            position < self.column_ids.len() && self.projection.as_ref().is_none_or(|p| p.contains(&position))
        };
        // comparisons of a column of integers with constants: the values it has are a range, which a loop over
        // them keeps (C++'s `ConstantFilter` in the scan)
        let merged = merged
            .into_iter()
            .enumerate()
            .map(|(at, (conjunct, positions))| {
                let read_later = |position: usize| reads[at + 1..].iter().any(|later| later.contains(&position));
                let last_read = positions
                    .iter()
                    .copied()
                    .filter(|&position| !in_output(position) && !read_later(position))
                    .collect();
                let range = match positions.as_slice() {
                    [position] => constant_range(&conjunct, *position),
                    _ => None,
                };
                FilterConjunct {
                    expr: conjunct,
                    positions,
                    range,
                    last_read,
                }
            })
            .collect();
        // what stands in a chunk for a column no filter has read yet
        let unread: Vec<Vector> = (0..self.column_ids.len() + fields.len())
            .map(|position| Vector::constant_null(type_of(position)))
            .collect();
        FilterPlan { merged, fields, unread }
    }

    /// `filter` with each field of a STRUCT column that it reads as a position past `column_ids`, and those fields; one
    /// that is also among `outputs` as it is stored has the position it has there, so that it is read once. `None` where
    /// the filter reads no such fields, or one of their columns as a whole too.
    fn filter_fields(&self, filter: &BoundExpr, outputs: &[StructField]) -> Option<(BoundExpr, Vec<FilterField>)> {
        let positions = self.column_ids.len();
        let (mut filter, extracts) = struct_fields_of(filter, &self.column_ids)?;
        let whole = |position: &usize| {
            self.column_ids
                .get(*position)
                .is_some_and(|column| extracts.iter().any(|(of, _)| of == column))
        };
        if extracts.is_empty() || referenced_positions(&filter).iter().any(whole) {
            return None;
        }
        let fields = extracts
            .into_iter()
            .map(|(column, extract)| {
                let field = StructField::new(0, &extract.expression)?.path;
                Some(FilterField {
                    column: ScanColumn { column, field },
                    expression: extract.expression,
                })
            })
            .collect::<Option<Vec<_>>>()?;
        filter.walk_mut(&mut |e| {
            if let BoundExprKind::Reference(position) = &mut e.kind
                && let Some(field) = position.checked_sub(positions)
            {
                let field = &fields[field].column;
                let same = |output: &&StructField| {
                    output.cast.is_none()
                        && output.path == field.field
                        && self.column_ids[output.position] == field.column
                };
                if let Some(output) = outputs.iter().find(same) {
                    *position = output.position;
                }
            }
        });
        Some((filter, fields))
    }

    /// The first conjuncts of the filter, as far as they are ranges, over all rows `all` of a window, while many of
    /// them are left: each column is read whole and tested where it is, into a bit for each row, instead of the rows
    /// left being listed and picked out of every column after each conjunct. Leaves in `fetched` the columns that
    /// something reads later, whole.
    fn mark_part(
        plan: &FilterPlan<'_>,
        all: &[u32],
        fetched: &mut [Option<Vector>],
        fetch: &mut dyn FnMut(usize, &[u32]) -> Result<Vector>,
    ) -> Result<Marked> {
        let mut marked = Marked {
            marks: Vec::new(),
            count: all.len(),
            conjuncts: 0,
        };
        for conjunct in &plan.merged {
            let (Some(range), [position]) = (conjunct.range, conjunct.positions.as_slice()) else {
                break;
            };
            if marked.count * FEW_MARKED <= all.len() {
                break;
            }
            if fetched[*position].is_none() {
                fetched[*position] = Some(fetch(*position, all)?);
            }
            let vector = fetched[*position].as_ref().expect("fetched above");
            let Some(mut marks) = test_range(vector, all.len(), range, AsMarks) else {
                break;
            };
            for &position in &conjunct.last_read {
                fetched[position] = None;
            }
            if marked.conjuncts > 0 {
                marks
                    .iter_mut()
                    .zip(&marked.marks)
                    .for_each(|(mark, so_far)| *mark &= so_far);
            }
            marked = Marked {
                count: marks.iter().map(|word| word.count_ones() as usize).sum(),
                marks,
                conjuncts: marked.conjuncts + 1,
            };
        }
        Ok(marked)
    }

    /// The filter of the scan over rows `part` of a group, reading the columns' rows with `fetch`, which gives at the
    /// positions `done` the pushed fields already, not their columns.
    #[allow(clippy::too_many_arguments, reason = "the parts of a scan of one row group")]
    fn filter_part(
        &self,
        source: &dyn TableSource,
        group: usize,
        first_row: usize,
        group_rows: usize,
        part: std::ops::Range<usize>,
        ids: &RowIds,
        plan: &FilterPlan<'_>,
        done_fields: &[usize],
        fetch: &mut dyn FnMut(usize, &[u32]) -> Result<Vector>,
        fetch_by_chunk: bool,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        // the vectors whose row ids the filters rule out are not read
        let mut rows: Vec<u32> = Vec::with_capacity(part.len());
        for start in part.clone().step_by(STANDARD_VECTOR_SIZE) {
            let count = STANDARD_VECTOR_SIZE.min(part.end - start);
            if !self.vector_skips(ids, first_row + start, count) {
                rows.extend(start as u32..(start + count) as u32);
            }
        }
        self.rows_read
            .fetch_add(rows.len() as u64, std::sync::atomic::Ordering::Relaxed);
        if rows.is_empty() {
            return Ok(());
        }
        let mut selection: Arc<Vec<u32>> = Arc::new(rows);
        let mut fetched: Vec<Option<Vector>> = vec![None; plan.unread.len()];
        let unread = &plan.unread;
        let output: Vec<usize> = match &self.projection {
            Some(positions) => positions.clone(),
            None => (0..self.column_ids.len()).collect(),
        };
        // the conjuncts that rows are marked for: for one of them alone, only where nothing needs a list of its rows
        let ranges = plan
            .merged
            .iter()
            .take_while(|conjunct| conjunct.range.is_some())
            .count();
        let only_counts = output.is_empty() && ranges == plan.merged.len();
        let mut done = 0;
        if fetch_by_chunk && selection.len() == part.len() && (ranges > 1 || only_counts) {
            let marked = Self::mark_part(plan, &selection, &mut fetched, fetch)?;
            done = marked.conjuncts;
            if marked.count == 0 {
                return Ok(());
            }
            if only_counts && done == plan.merged.len() {
                return marked
                    .chunk_lengths()
                    .try_for_each(|count| emit(DataChunk::from_columns(Vec::new(), count)));
            }
            if marked.count < selection.len() {
                keep_rows(&mut fetched, &[], &mut selection, rows_of(&marked.marks));
            }
        }
        for FilterConjunct {
            expr: conjunct,
            positions,
            range,
            last_read,
        } in &plan.merged[done..]
        {
            let range = *range;
            for &position in positions {
                if fetched[position].is_none() {
                    fetched[position] = Some(fetch(position, &selection)?);
                }
            }
            if let (Some(range), [position]) = (range, positions.as_slice()) {
                let vector = fetched[*position].as_ref().expect("fetched above");
                if let Some(kept) = select_range(vector, selection.len(), range) {
                    keep_rows(&mut fetched, last_read, &mut selection, kept);
                    if selection.is_empty() {
                        return Ok(());
                    }
                    continue;
                }
            }
            // a join filter of a column: one pass over the rows it has, without making chunks of them
            if let (
                BoundExprKind::JoinFilter {
                    child,
                    filter,
                    keep_null,
                },
                [position],
            ) = (&conjunct.kind, positions.as_slice())
                && matches!(child.kind, BoundExprKind::Reference(p) if p == *position)
            {
                let vector = fetched[*position].as_ref().expect("fetched above");
                if let Some(kept) = filter.select(vector, selection.len(), *keep_null) {
                    keep_rows(&mut fetched, last_read, &mut selection, kept);
                }
                if selection.is_empty() {
                    return Ok(());
                }
                continue;
            }
            let mut kept: Vec<u32> = Vec::with_capacity(selection.len());
            for start in (0..selection.len()).step_by(STANDARD_VECTOR_SIZE) {
                let count = STANDARD_VECTOR_SIZE.min(selection.len() - start);
                // the columns the conjunct reads, and in place of the others what stands for them
                let columns = (0..unread.len())
                    .map(|position| match &fetched[position] {
                        Some(vector) if positions.contains(&position) => vector.range(start, count),
                        _ => unread[position].clone(),
                    })
                    .collect();
                let chunk = DataChunk::from_columns(columns, count);
                let (sel, matched) = select(conjunct, &chunk)?;
                match sel.indices() {
                    Some(indices) => kept.extend(indices[..matched].iter().map(|&i| start as u32 + i)),
                    None => kept.extend((0..matched).map(|i| (start + sel.get(i)) as u32)),
                }
            }
            keep_rows(&mut fetched, last_read, &mut selection, kept);
            if selection.is_empty() {
                return Ok(());
            }
        }
        // the VARIANT fields of the rows left, of the row group's
        let fields: Vec<usize> = self
            .variant_fields()
            .into_iter()
            .filter(|&p| fetched[p].is_none())
            .collect();
        for (position, mut field) in self.group_fields(source, group, &fields, group_rows)? {
            field.slice(&SelectionVector::from_vec(selection.to_vec()), selection.len());
            fetched[position] = Some(field);
        }
        let given: Vec<usize> = fields.iter().chain(done_fields).copied().collect();
        // the columns only the output reads: with `fetch_by_chunk`, those of each chunk read for it, whose whole
        // vectors it has, so that a thread holds no more than a chunk's values and a reader writes the rows of numbers
        // where the chunk has them (C++ reads a vector at a time); otherwise all of them at once
        let late: Vec<usize> = output.iter().copied().filter(|&p| fetched[p].is_none()).collect();
        // rows that are few of a part of more than a vector (a window): the chunks get their values as their own, not
        // as slices of the part's vectors, each of which keeps all of the part's rows for as long as anything holds
        // the chunk, as a join build does (C++ scans a vector at a time, so a slice of it keeps 2048 rows). Of more
        // rows, the copies would cost more than the part's vectors they let go.
        let own = part.len() > STANDARD_VECTOR_SIZE && selection.len() * OWN_ROWS_FRACTION < part.len();
        // lists, arrays and structs are given a vector at a time where it keeps enough rows, as C++ does: the rows
        // of several in a chunk are copied together, elements and all, where those of one are picked by position
        let nested = |position: &usize| {
            !done_fields.contains(position)
                && self
                    .table
                    .columns
                    .get(self.column_ids[*position])
                    .is_some_and(|column| {
                        use pintaildb_common::types::PhysicalType::{Array, List, Struct};
                        matches!(column.ty.physical_type(), Array | List | Struct)
                    })
        };
        let enough = if late.iter().any(nested) {
            ENOUGH_NESTED_ROWS
        } else {
            STANDARD_VECTOR_SIZE
        };
        let chunks = output_chunks(&selection, fetch_by_chunk, enough);
        let mut first = 0;
        while first < chunks.len() {
            // the chunks of the batch: the one, or all of them
            let last = if fetch_by_chunk { first + 1 } else { chunks.len() };
            let batch = chunks[first].start..chunks[last - 1].end;
            let mut batch_columns: Vec<Option<Vector>> = vec![None; self.column_ids.len()];
            for &position in &late {
                batch_columns[position] = Some(fetch(position, &selection[batch.clone()])?);
            }
            let whole_batch = last - first == 1;
            for chunk in &chunks[first..last] {
                let count = chunk.len();
                let columns = output
                    .iter()
                    .enumerate()
                    .map(|(at, &position)| {
                        let mut column = match (&fetched[position], &mut batch_columns[position]) {
                            (Some(vector), _) => vector.range(chunk.start, count),
                            // a batch of the one chunk: its vectors as they are, not copied
                            (None, batch_column @ Some(_)) if whole_batch => {
                                batch_column.take().expect("matched as some")
                            }
                            (None, Some(vector)) => vector.range(chunk.start - batch.start, count),
                            (None, None) => unreachable!("an output column is fetched for the part or the batch"),
                        };
                        // a dictionary of a window's flat vector; one of row ids selects from a sequence, which holds
                        // nothing. Numbers the filters kept go into a flat vector of their own too, as C++'s
                        // `BitpackingSelect` reads them: every operator above reads them as they are, not through
                        // the selection. Sums don't need that of values without NULLs: they add them through the
                        // selection
                        let summed = !own && self.summed.get(at) == Some(&true);
                        if column.dictionary().is_some_and(|(_, child)| {
                            child.vector_type() == pintaildb_common::vector::VectorType::Flat
                                && (own || stored_as_number(child.physical_type()))
                                && !(summed && child.validity().all_valid())
                        }) {
                            column.flatten(count);
                        }
                        column
                    })
                    .collect();
                let chunk = self.extract_fields(&output, DataChunk::from_columns(columns, count), &given)?;
                emit(self.mark_shredded(&output, chunk, Some((source, group))))?;
            }
            first = last;
        }
        Ok(())
    }
}

/// The chunks a filtered scan emits of the rows `selection` (ascending, of a group) that it keeps, as ranges of
/// positions in it: a vector's worth of them each. `by_vector`, they start and end where the rows' vectors of the
/// group do, as many vectors as fit, so that the output's columns read for one ([`PhysicalTableScan::filter_part`])
/// decode whole vectors and no vector twice, and no more vectors once one has `enough` rows.
fn output_chunks(selection: &[u32], by_vector: bool, enough: usize) -> Vec<std::ops::Range<usize>> {
    if !by_vector {
        return (0..selection.len())
            .step_by(STANDARD_VECTOR_SIZE)
            .map(|start| start..(start + STANDARD_VECTOR_SIZE).min(selection.len()))
            .collect();
    }
    let vector_of = |position: usize| selection[position] as usize / STANDARD_VECTOR_SIZE;
    let mut chunks = Vec::new();
    let (mut start, mut end) = (0, 0);
    while end < selection.len() {
        // the rows of the next vector; a vector has no more rows than a chunk
        let vector = vector_of(end);
        let vector_end = end + selection[end..].partition_point(|&row| row as usize / STANDARD_VECTOR_SIZE == vector);
        if end - start >= enough || vector_end - start > STANDARD_VECTOR_SIZE {
            chunks.push(start..end);
            start = end;
        }
        end = vector_end;
    }
    if start < end {
        chunks.push(start..end);
    }
    chunks
}

/// Whether values of `ty` are numbers of a fixed width (`Vector::number_bytes`).
fn stored_as_number(ty: pintaildb_common::types::PhysicalType) -> bool {
    use pintaildb_common::types::PhysicalType::*;
    matches!(
        ty,
        Int8 | Int16 | Int32 | Int64 | Int128 | UInt8 | UInt16 | UInt32 | UInt64 | UInt128 | Float | Double
    )
}

/// Leaves of the rows `selection` those at the positions `kept` (ascending), and of the columns `fetched` for them these
/// rows, but none of `last_read`: nothing reads those columns any more.
fn keep_rows(fetched: &mut [Option<Vector>], last_read: &[usize], selection: &mut Arc<Vec<u32>>, kept: Vec<u32>) {
    for &position in last_read {
        fetched[position] = None;
    }
    if kept.len() == selection.len() {
        return;
    }
    let kept = Arc::new(kept);
    let keep = SelectionVector::Explicit(Arc::clone(&kept));
    for vector in fetched.iter_mut().flatten() {
        vector.slice(&keep, kept.len());
    }
    *selection = narrowed(selection, kept);
}

/// The rows of a group that `kept` (positions in `selection`, ascending) are. `selection` is ascending, so where it is
/// one run of rows (a window of the group, none of its vectors skipped) each is its first row plus the position:
/// `kept` itself from row 0, without a lookup per row otherwise.
fn narrowed(selection: &[u32], kept: Arc<Vec<u32>>) -> Arc<Vec<u32>> {
    match (selection.first(), selection.last()) {
        (Some(&first), Some(&last)) if (last - first) as usize + 1 == selection.len() => {
            if first == 0 {
                return kept;
            }
            Arc::new(kept.iter().map(|&k| k + first).collect())
        }
        _ => Arc::new(kept.iter().map(|&k| selection[k as usize]).collect()),
    }
}

/// The values of the column at `position` that `conjunct` keeps, as an inclusive range, if it is only comparisons
/// of the column, of a type held as an integer, with constants that are not NULL (`<`, `<=`, `>`, `>=`, `=` and
/// BETWEEN, joined by AND). `None` of anything else, which is evaluated as it is.
fn constant_range(conjunct: &BoundExpr, position: usize) -> Option<(i64, i64)> {
    fn integer(value: &Value) -> Option<i64> {
        match value.data() {
            ValueData::Int8(v) => Some(i64::from(*v)),
            ValueData::Int16(v) => Some(i64::from(*v)),
            ValueData::Int32(v) => Some(i64::from(*v)),
            ValueData::Int64(v) => Some(*v),
            _ => None,
        }
    }
    fn column_of(expr: &BoundExpr, position: usize) -> bool {
        matches!(expr.kind, BoundExprKind::Reference(p) if p == position)
            && matches!(
                expr.return_type.physical_type(),
                pintaildb_common::types::PhysicalType::Int8
                    | pintaildb_common::types::PhysicalType::Int16
                    | pintaildb_common::types::PhysicalType::Int32
                    | pintaildb_common::types::PhysicalType::Int64
            )
    }
    fn constant_of(expr: &BoundExpr, column: &BoundExpr) -> Option<i64> {
        match &expr.kind {
            BoundExprKind::Constant(value) if expr.return_type == column.return_type => integer(value),
            _ => None,
        }
    }
    fn narrow(expr: &BoundExpr, position: usize, range: &mut (i64, i64)) -> Option<()> {
        use pintaildb_parser::ast::ComparisonOp as Op;
        if let BoundExprKind::Conjunction { and: true, children } = &expr.kind {
            // each child narrows the same range
            return children.iter().try_for_each(|child| narrow(child, position, range));
        }
        let (lower, upper) = (&mut range.0, &mut range.1);
        match &expr.kind {
            BoundExprKind::Between {
                input,
                lower: low,
                upper: high,
                lower_inclusive,
                upper_inclusive,
            } if column_of(input, position) => {
                let low = constant_of(low, input)?;
                let high = constant_of(high, input)?;
                let low = if *lower_inclusive { low } else { low.checked_add(1)? };
                let high = if *upper_inclusive { high } else { high.checked_sub(1)? };
                *lower = (*lower).max(low);
                *upper = (*upper).min(high);
                Some(())
            }
            BoundExprKind::Comparison { op, left, right } => {
                let (op, value) = if column_of(left, position) {
                    (*op, constant_of(right, left)?)
                } else if column_of(right, position) {
                    let flipped = match op {
                        Op::LessThan => Op::GreaterThan,
                        Op::GreaterThan => Op::LessThan,
                        Op::LessThanOrEqual => Op::GreaterThanOrEqual,
                        Op::GreaterThanOrEqual => Op::LessThanOrEqual,
                        other => *other,
                    };
                    (flipped, constant_of(left, right)?)
                } else {
                    return None;
                };
                match op {
                    Op::Equal => {
                        *lower = (*lower).max(value);
                        *upper = (*upper).min(value);
                    }
                    Op::LessThan => *upper = (*upper).min(value.checked_sub(1)?),
                    Op::LessThanOrEqual => *upper = (*upper).min(value),
                    Op::GreaterThan => *lower = (*lower).max(value.checked_add(1)?),
                    Op::GreaterThanOrEqual => *lower = (*lower).max(value),
                    _ => return None,
                }
                Some(())
            }
            _ => None,
        }
    }
    let mut range = (i64::MIN, i64::MAX);
    narrow(conjunct, position, &mut range)?;
    Some(range)
}

/// The rows of the first `count` of `vector` whose values are in `range`, if it holds integers.
fn select_range(vector: &Vector, count: usize, range: (i64, i64)) -> Option<Vec<u32>> {
    /// The rows that pass, ascending.
    struct AsRows;
    impl Keep for AsRows {
        type Kept = Vec<u32>;
        #[inline]
        fn keep<T: NativeType>(self, values: &Vector, count: usize, test: impl Fn(T) -> bool) -> Vec<u32> {
            // room for the 64 rows past the last that `select_blocks` writes before it cuts them back
            let mut kept = Vec::with_capacity(count + 64);
            select_blocks::<T>(&values.to_unified(count), count, false, &mut kept, |block| {
                mask_of(&block.map(&test))
            });
            kept
        }
    }
    test_range(vector, count, range, AsRows)
}

/// What `keep` gives for the first `count` rows of `vector` with values in `lower..=upper`, if it holds integers.
fn test_range<K: Keep>(vector: &Vector, count: usize, (lower, upper): (i64, i64), keep: K) -> Option<K::Kept> {
    macro_rules! keep {
        ($t:ty) => {{
            // the bounds in the column's type: no value lies past what that holds
            if lower > i64::from(<$t>::MAX) || upper < i64::from(<$t>::MIN) {
                return Some(keep.keep::<$t>(vector, count, |_| false));
            }
            let low = lower.max(i64::from(<$t>::MIN)) as $t;
            let high = upper.min(i64::from(<$t>::MAX)) as $t;
            keep.keep::<$t>(vector, count, move |value| value >= low && value <= high)
        }};
    }
    Some(match vector.logical_type().physical_type() {
        PhysicalType::Int8 => keep!(i8),
        PhysicalType::Int16 => keep!(i16),
        PhysicalType::Int32 => keep!(i32),
        PhysicalType::Int64 => keep!(i64),
        _ => return None,
    })
}

/// What the threads of a [`PhysicalTableScan`] of a table in its file share.
struct ParallelFileScan {
    source: Arc<dyn TableSource>,
    /// the columns of the table that are read, or the fields of them, and the types of the columns
    read: Vec<ScanColumn>,
    types: Vec<LogicalType>,
    /// where the chunks have each column (its cursor is not used)
    scan: FileScan,
    ids: Arc<RowIds>,
    rows: usize,
    groups: Vec<bool>,
    /// the first row of each group of the file
    starts: Vec<usize>,
    /// the positions of fields of VARIANTs that are read for themselves (`variant_field`)
    fields: Vec<usize>,
    /// the morsels of each group: 1, or for a file of few groups more, each a part of the group's chunks, so that
    /// what reads them runs on more threads than the file has groups
    parts: usize,
    /// with `parts` above 1, per group its chunks once a thread read them, and how many of its morsels are left
    shared: Vec<SharedGroup>,
}

/// The chunks of a group of a file that its morsels share ([`ParallelFileScan::parts`]).
#[derive(Debug, Default)]
struct SharedGroup {
    chunks: SleepingMutex<GroupChunks>,
    left: AtomicUsize,
}

#[derive(Debug, Default)]
enum GroupChunks {
    #[default]
    Unread,
    Read(Arc<Vec<DataChunk>>),
    Failed(Error),
    /// every morsel of the group is done, and its chunks are gone
    Done,
}

/// The first row of each group of a source: groups of a file written on threads need not be full.
fn group_starts(source: &dyn TableSource) -> Vec<usize> {
    let mut starts = Vec::with_capacity(source.group_count());
    let mut start = 0;
    for group in 0..source.group_count() {
        starts.push(start);
        start += source.group_rows(group);
    }
    starts
}

/// What the threads of a [`PhysicalTableScan`] share.
struct ParallelTableScan {
    ids: Arc<RowIds>,
    rows: usize,
    groups: Vec<bool>,
    /// how many vectors a morsel has, in order: morsel `i` the ones from `i * vectors` on
    vectors: usize,
}

/// A morsel of a table in memory has up to this many vectors: claiming one costs the threads an atomic they all
/// change, and the pipeline's work for a batch, which for a vector that a filter or a Top-N skips is most of what it
/// costs (C++ claims a row group of 60 at a time).
const MORSEL_VECTORS: usize = 16;

/// A thread has at least this many morsels of a table in memory, so that those that finish first take some from
/// the others' share.
const MORSELS_PER_THREAD: usize = 16;

/// Tables of fewer rows than this aren't worth threads, and stay as they are: in order, and with floating point sums
/// that come out the same each time. A table of one row group but more rows goes in parts, so that the joins and
/// aggregates above its scan don't run on one thread.
const MIN_PARALLEL_ROWS: usize = 32 * STANDARD_VECTOR_SIZE;

/// The fewest vectors in a part of a row group that threads share.
const MIN_PART_VECTORS: usize = 4;

impl PhysicalTableScan {
    /// Vector `index` of a table in memory that threads scan, or `None` where the scan skips it.
    fn table_vector(&self, state: &ParallelTableScan, index: usize) -> Result<Option<DataChunk>> {
        if !state
            .groups
            .get(index / self.table.chunks_per_row_group())
            .is_none_or(|g| *g)
        {
            return Ok(None);
        }
        let first_row = index * STANDARD_VECTOR_SIZE;
        // every chunk but the last is full: whether one is read is known before the rows are taken
        let rows = STANDARD_VECTOR_SIZE.min(state.rows.saturating_sub(first_row));
        if self.vector_skips(&state.ids, first_row, rows)
            || self.top_n_vector_skips(&self.top_n_passes(), &state.ids, first_row, rows)
        {
            return Ok(None);
        }
        let storage = self.table.rows()?;
        let chunk = storage.chunk(index);
        let count = chunk.len().min(state.rows.saturating_sub(first_row));
        let columns = self.scan_columns(chunk, &state.ids, first_row, None)?;
        let mut result = DataChunk::from_columns(columns, chunk.len());
        if count < chunk.len() {
            result.slice(&SelectionVector::from_vec((0..count as u32).collect()), count);
        }
        self.finish_chunk(result)
    }
}

impl PhysicalOperator for PhysicalTableScan {
    fn set_columns_summed(&mut self, summed: &[bool]) {
        self.summed = summed.to_vec();
    }

    fn name(&self) -> &'static str {
        "TABLE_SCAN"
    }
    fn rows_read(&self) -> Option<u64> {
        Some(self.rows_read.load(std::sync::atomic::Ordering::Relaxed))
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        self.rows_read.store(0, std::sync::atomic::Ordering::Relaxed);
        if self.index_rows.is_some() || self.sample.is_some() || !self.filter.as_ref().is_none_or(parallel_expression) {
            return None;
        }
        if let Some(source) = self.table.source() {
            return self.parallel_file_source(source);
        }
        let rows = self.table.row_count();
        let chunks = rows.div_ceil(STANDARD_VECTOR_SIZE);
        if rows < MIN_PARALLEL_ROWS {
            return None;
        }
        let groups = groups_to_scan(&self.table, &self.column_ids, self.prune.as_ref(), rows);
        self.count_groups(&groups);
        let ids = self.table.row_ids(rows);
        let threads = super::temporary::current().threads().max(1);
        let vectors = (chunks / (threads * MORSELS_PER_THREAD)).clamp(1, MORSEL_VECTORS);
        let morsels = chunks.div_ceil(vectors);
        Some((
            Box::new(ParallelTableScan {
                ids,
                rows,
                groups,
                vectors,
            }),
            morsels,
        ))
    }
    fn morsel_unit(&self, state: &SharedSourceState) -> Option<usize> {
        Some(state.downcast_ref::<ParallelFileScan>().map_or(1, |state| state.parts))
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        let Some(state) = state.downcast_ref::<ParallelFileScan>() else {
            let table: &ParallelTableScan = state.downcast_ref().expect("parallel scan state");
            let chunks = table.rows.div_ceil(STANDARD_VECTOR_SIZE);
            for vector in index * table.vectors..((index + 1) * table.vectors).min(chunks) {
                if let Some(chunk) = self.table_vector(table, vector)? {
                    emit(chunk)?;
                }
            }
            return Ok(());
        };
        if state.parts == 1 {
            return self.scan_file_group(state, index, None, emit);
        }
        // part `part` of the group's chunks, those of the parts before it coming first, so that the morsels keep the
        // order of the rows
        let (group, part) = (index / state.parts, index % state.parts);
        // a filter reads only the rows the conjuncts before it kept: of a table of so few groups that most threads
        // would wait for those reading them, each morsel filters its own vectors of the group, as many as it would
        // have had of the chunks, reading only their rows (which costs more per row than a group read whole)
        if self.filter.is_some() && state.shared.len() * 2 <= super::temporary::current().threads().max(1) {
            if !state.groups.get(group).is_none_or(|g| *g) {
                return Ok(());
            }
            let group_start = state.starts[group];
            let rows = state
                .source
                .group_rows(group)
                .min(state.rows.saturating_sub(group_start));
            let vectors = rows.div_ceil(STANDARD_VECTOR_SIZE);
            let from = (part * vectors / state.parts * STANDARD_VECTOR_SIZE).min(rows);
            let to = ((part + 1) * vectors / state.parts * STANDARD_VECTOR_SIZE).min(rows);
            if from == to {
                return Ok(());
            }
            return self.scan_group_filtered(&*state.source, group, group_start, rows, from..to, &state.ids, emit);
        }
        // `RowGroup::Scan` of only the part's vectors, where the parts read hardly anything twice: no thread holds the
        // group's chunks, decoded, for the others
        if let Some(starts) = self.part_starts(state, group)? {
            let part = starts[part]..starts[part + 1];
            if part.is_empty() {
                return Ok(());
            }
            return self.scan_file_group(state, group, Some(part), emit);
        }
        let result = self.shared_group(state, group).and_then(|chunks| {
            let (from, to) = (
                part * chunks.len() / state.parts,
                (part + 1) * chunks.len() / state.parts,
            );
            chunks[from..to].iter().try_for_each(|chunk| emit(chunk.clone()))
        });
        // the last morsel of the group lets its chunks go
        if state.shared[group].left.fetch_sub(1, Ordering::AcqRel) == 1 {
            *state.shared[group].chunks.lock() = GroupChunks::Done;
        }
        result
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    /// The scan sees the rows the table had when it started, like a transaction's snapshot
    /// (so that `INSERT INTO t FROM t` ends): the next chunk and how many rows remain.
    fn source_state(&self) -> SourceState {
        self.rows_read.store(0, std::sync::atomic::Ordering::Relaxed);
        let source = self.table.source();
        let remaining = match &source {
            Some(source) => source.row_count(),
            None => self.table.row_count(),
        };
        // the VARIANT fields are read by row group, where the chunks are those of the file's groups
        let group_rows = self.table.row_group_size();
        let group_aligned = source.as_ref().is_some_and(|source| {
            group_rows.is_multiple_of(STANDARD_VECTOR_SIZE) && TableCursor::is_aligned(&**source, group_rows)
        });
        let fields = if group_aligned && self.filter.is_none() {
            self.variant_fields()
        } else {
            Vec::new()
        };
        // (a cursor only goes forward, and the rows of an index need not)
        let forward = self.index_rows.as_ref().is_none_or(|rows| rows.is_sorted());
        let cursor = source.clone().filter(|_| forward).map(|source| {
            let struct_fields = self.struct_fields();
            let (read, types, columns) = self.file_columns_without(&fields, &struct_fields);
            FileScan {
                cursor: TableCursor::of_fields(source, read, types, self.table.row_group_size()),
                columns,
                struct_fields,
            }
        });
        let ids = self.table.row_ids(remaining);
        // a filter on a table in its file is applied while its row groups are read, but after a sample, which goes by
        // the vectors of the table and so is taken where those are read one after another
        let filtered = source
            .as_ref()
            .filter(|_| self.filter.is_some() && self.index_rows.is_none() && self.sample.is_none())
            .map(|source| (0, group_starts(&**source), std::collections::VecDeque::new()));
        let source_zones = match (&source, &filtered) {
            (Some(source), Some((_, starts, _))) if !group_aligned => {
                Some(self.source_zones(source, starts, &ids, remaining))
            }
            _ => None,
        };
        let groups = match &source_zones {
            Some(zones) => zones.groups_to_scan(self.prune.as_ref()),
            None => groups_to_scan(&self.table, &self.column_ids, self.prune.as_ref(), remaining),
        };
        match &source {
            // read in the table's groups, but whole: a profile counts those of the file
            Some(source) if !group_aligned && groups.iter().all(|wanted| *wanted) => {
                self.count_groups(&vec![true; source.group_count()]);
            }
            _ => self.count_groups(&groups),
        }
        // `TableScanState::Initialize`: a seeded sample seeds the scan's engine, and a sample of rows
        // starts at a random phase of its own engine
        let sampling = self.sample.as_ref().map(|sample| {
            let seed = sample.options.seed.map_or(-1, |seed| seed as i64);
            let engine = super::random_engine::RandomEngine::new(seed);
            let phase = if sample.options.is_percentage {
                0.0
            } else {
                super::random_engine::RandomEngine::new(seed).next_random()
            };
            (engine, phase)
        });
        Box::new(TableScanState {
            ids,
            next: 0,
            remaining,
            groups,
            source_zones,
            source,
            cursor,
            next_index_row: 0,
            filtered,
            sampling,
            fields,
            field_group: None,
            group_aligned,
            top_n_group: None,
        })
    }
    fn dynamic_filters(&self) -> Option<String> {
        dynamic_filters_of(self.filter.as_ref())
    }
    fn planned_filters(&self) -> Vec<String> {
        top_n_filters_of(self.filter.as_ref())
    }
    fn row_groups_scanned(&self) -> Option<(usize, usize)> {
        if self.index_rows.is_some() {
            return None;
        }
        if let Some((read, groups)) = *self.groups_read.lock() {
            return (groups > 0).then_some((read, groups));
        }
        let rows = self.table.row_count();
        let groups = groups_to_scan(&self.table, &self.column_ids, self.prune.as_ref(), rows);
        (!groups.is_empty()).then(|| (groups.iter().filter(|g| **g).count(), groups.len()))
    }
    fn push_data(
        &self,
        state: &mut SourceState,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Option<Result<bool>> {
        let TableScanState {
            ids,
            remaining,
            groups,
            source_zones,
            source,
            filtered,
            ..
        } = state.downcast_mut().expect("table scan state");
        let (next_group, starts, pending) = filtered.as_mut().filter(|_| self.index_rows.is_none())?;
        // what `get_data` queued goes first
        while let Some(chunk) = pending.pop_front() {
            if let Err(error) = emit(chunk) {
                return Some(Err(error));
            }
        }
        let source = source.as_deref().expect("a filtered scan reads a file");
        let zones = source_zones.as_ref();
        Some(self.next_filtered_group(source, next_group, starts, *remaining, groups, zones, ids, emit))
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let TableScanState {
            ids,
            next,
            remaining,
            groups,
            source_zones,
            source,
            cursor,
            next_index_row,
            filtered,
            sampling,
            fields,
            field_group,
            group_aligned,
            top_n_group,
        } = state.downcast_mut().expect("table scan state");
        if let Some(rows) = &self.index_rows {
            return self.next_index_chunk(rows, next_index_row, ids, cursor);
        }
        if let Some((next_group, starts, pending)) = filtered {
            let source = source.as_deref().expect("a filtered scan reads a file");
            loop {
                if let Some(chunk) = pending.pop_front() {
                    return Ok(Some(chunk));
                }
                let zones = source_zones.as_ref();
                let more = self.next_filtered_group(
                    source,
                    next_group,
                    starts,
                    *remaining,
                    groups,
                    zones,
                    ids,
                    &mut |chunk| {
                        pending.push_back(chunk);
                        Ok(())
                    },
                )?;
                if !more {
                    return Ok(None);
                }
            }
        }
        while *remaining > 0 {
            // all chunks but the last are full, so that a chunk tells where its rows are
            let index = *next;
            let first_row = index * STANDARD_VECTOR_SIZE;
            let group = index / self.table.chunks_per_row_group();
            let wanted = groups.get(group).is_none_or(|g| *g) && {
                if top_n_group.as_ref().is_none_or(|(checked, ..)| *checked != group) {
                    let rows = self.table.row_count();
                    let passes = self.top_n_passes();
                    let skips = self.top_n_skips(&passes, group, rows) || self.join_filter_skips(group, rows);
                    *top_n_group = Some((group, skips, passes));
                }
                let (_, skips, passes) = top_n_group.as_ref().expect("just set");
                let count = STANDARD_VECTOR_SIZE.min(*remaining);
                !skips
                    && !self.row_id_filter_skips(ids, first_row, count)
                    && !self.top_n_vector_skips(passes, ids, first_row, count)
            };
            *next += 1;
            // `RowGroup::Scan`: a SYSTEM sample skips whole vectors, or keeps rows of one at its rate
            let mut sample_selection = None;
            if let (Some(sample), Some((engine, phase))) = (&self.sample, sampling.as_mut()) {
                let count = STANDARD_VECTOR_SIZE.min(*remaining);
                if sample.options.is_percentage {
                    let rate = sample.options.sample_size.parse::<f64>().unwrap_or(0.0) / 100.0;
                    if engine.next_random() > rate {
                        *remaining -= count;
                        continue;
                    }
                } else if sample.rate <= 0.0 {
                    *remaining -= count;
                    continue;
                } else if sample.rate < 1.0 {
                    // `SystemRowsSelection`: a row is kept where the running count of the rate steps
                    let selected: Vec<u32> = (0..count)
                        .filter(|i| {
                            let row = (first_row + i) as f64;
                            (((row + 1.0) * sample.rate + *phase).floor()) > ((row * sample.rate + *phase).floor())
                        })
                        .map(|i| i as u32)
                        .collect();
                    if selected.is_empty() {
                        *remaining -= count;
                        continue;
                    }
                    sample_selection = Some(selected);
                }
            }
            if !wanted || self.vector_skips(ids, first_row, STANDARD_VECTOR_SIZE.min(*remaining)) {
                *remaining -= STANDARD_VECTOR_SIZE.min(*remaining);
                continue;
            }
            let storage;
            let chunk = match cursor {
                Some(scan) => Cow::Owned(scan.cursor.chunk(index)?),
                None => {
                    storage = self.table.rows()?;
                    Cow::Borrowed(storage.chunk(index))
                }
            };
            let count = chunk.len().min(*remaining);
            *remaining -= count;
            let mut columns = self.scan_columns(&chunk, ids, first_row, cursor.as_ref().map(|c| &c.columns[..]))?;
            if !fields.is_empty() {
                let per_group = self.table.chunks_per_row_group();
                let group = index / per_group;
                if field_group.as_ref().is_none_or(|(at, _)| *at != group) {
                    let source = source.as_deref().expect("a scan of a file");
                    let rows = source.group_rows(group);
                    *field_group = Some((group, self.group_fields(source, group, fields, rows)?));
                }
                let (_, group_fields) = field_group.as_ref().expect("just set");
                let local = (index % per_group) * STANDARD_VECTOR_SIZE;
                for (position, field) in group_fields {
                    columns[*position] = field.range(local, chunk.len());
                }
            }
            let mut done = Self::finish_fields(FileScan::fields_given(cursor.as_ref()), &mut columns, chunk.len())?;
            done.extend(&*fields);
            let mut result = DataChunk::from_columns(columns, chunk.len());
            if let Some(selected) = sample_selection {
                let kept = selected.len();
                result.slice(&SelectionVector::from_vec(selected), kept);
            } else if count < chunk.len() {
                result.slice(&SelectionVector::from_vec((0..count as u32).collect()), count);
            }
            let group = source
                .as_deref()
                .filter(|_| *group_aligned)
                .map(|source| (source, index / self.table.chunks_per_row_group()));
            match self.finish_chunk_with(result, &done, group)? {
                Some(result) => return Ok(Some(result)),
                None => continue,
            }
        }
        Ok(None)
    }
}

/// Whether threads can evaluate `expr` at once. What is volatile gives other results in another
/// order, and a correlated subquery runs a plan for each row it gets.
pub(super) fn parallel_expression(expr: &BoundExpr) -> bool {
    use crate::planner::expression::BoundExprKind;
    fn has_subquery(expr: &BoundExpr) -> bool {
        // an uncorrelated subquery runs once and every thread reads what it gave
        let correlated = match &expr.kind {
            BoundExprKind::Subquery {
                subquery, correlated, ..
            } => subquery.volatile || !correlated.is_empty() || !subquery.correlated.is_empty(),
            _ => false,
        };
        correlated || expr.children().into_iter().any(has_subquery)
    }
    !expr.is_volatile() && !has_subquery(expr)
}

/// How much a blocking operator or table may hold, roughly, unless it spills: then `memory_limit`
/// bounds it (see "Spilling" in `docs/ARCHITECTURE.md`). More than this fails instead of
/// exhausting the machine.
const MAX_BUFFERED_BYTES: usize = 2 << 30;

pub(super) fn check_buffered(collection: &ColumnDataCollection) -> Result<()> {
    check_buffered_rows(collection.types(), collection.len())
}

pub(super) fn check_buffered_rows(types: &[LogicalType], rows: usize) -> Result<()> {
    let row_size: usize = types.iter().map(|t| t.physical_type().size().max(8)).sum();
    if rows.saturating_mul(row_size) > MAX_BUFFERED_BYTES {
        return Err(crate::unported(
            "keeping more than 2 GiB of rows, which needs spilling to disk,",
        ));
    }
    Ok(())
}

/// A key per row that is equal exactly for rows with equal values, NULLs included.
pub(crate) fn group_keys(columns: &[&Vector], count: usize) -> Result<Vec<Vec<u8>>> {
    let modifiers = OrderModifiers {
        order: OrderType::Ascending,
        nulls: NullOrder::NullsLast,
    };
    let columns: Vec<(&Vector, OrderModifiers)> = columns.iter().map(|&v| (v, modifiers)).collect();
    create_sort_keys(&columns, count)
}

/// `PhysicalEmptyResult`.
#[derive(Debug)]
pub struct PhysicalEmptyResult {
    pub types: Vec<LogicalType>,
}

impl PhysicalOperator for PhysicalEmptyResult {
    fn name(&self) -> &'static str {
        "EMPTY_RESULT"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn get_data(&self, _state: &mut SourceState) -> Result<Option<DataChunk>> {
        Ok(None)
    }
}

/// The files of a CSV scan whose threads read a file each: all of them counted, or found as threads claim them.
struct CsvFileMorsels {
    open_ended: bool,
}

/// The `read_csv` table function.
#[derive(Debug)]
pub struct PhysicalCsvScan {
    pub types: Vec<LogicalType>,
    pub scan: Arc<super::csv::CsvScanData>,
}

impl PhysicalOperator for PhysicalCsvScan {
    fn name(&self) -> &'static str {
        "READ_CSV"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(super::csv::CsvScanState::default())
    }
    fn reports_bytes_scanned(&self) -> bool {
        true
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let state = state.downcast_mut().expect("csv scan state");
        let chunk = super::csv::scan_chunk(&self.scan, state);
        let bytes = super::csv::take_bytes_scanned(state);
        if bytes > 0
            && let Some(profiler) = super::profiler::current()
        {
            profiler.add_bytes_scanned(self, bytes);
        }
        chunk
    }
    /// One file in parts, or the files a file each: files still being listed are found as threads claim them.
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        if let Some(morsels) = super::csv::parallel_morsels(&self.scan) {
            let count = morsels.len();
            return Some((Box::new(morsels), count));
        }
        match super::csv::parallel_files(&self.scan)? {
            Some(count) => Some((Box::new(CsvFileMorsels { open_ended: false }), count)),
            None => Some((Box::new(CsvFileMorsels { open_ended: true }), 0)),
        }
    }
    fn open_ended(&self, state: &SharedSourceState) -> bool {
        state
            .downcast_ref::<CsvFileMorsels>()
            .is_some_and(|files| files.open_ended)
    }
    fn parallel_morsel(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<bool> {
        if state.downcast_ref::<CsvFileMorsels>().is_none() {
            return self.parallel_chunks(state, index, emit).map(|()| true);
        }
        super::csv::scan_file(&self.scan, index, emit, &mut |bytes| {
            if bytes > 0
                && let Some(profiler) = super::profiler::current()
            {
                profiler.add_bytes_scanned(self, bytes);
            }
        })
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        if state.downcast_ref::<CsvFileMorsels>().is_some() {
            return self.parallel_morsel(state, index, emit).map(|_| ());
        }
        let morsels: &super::csv::CsvMorsels = state.downcast_ref().expect("csv morsels");
        let bytes = super::csv::morsel_bytes(&self.scan, morsels, index);
        if bytes > 0
            && let Some(profiler) = super::profiler::current()
        {
            profiler.add_bytes_scanned(self, bytes);
        }
        super::csv::scan_morsel(&self.scan, morsels, index, emit)
    }
}

/// The `range` and `generate_series` table functions.
#[derive(Debug)]
pub struct PhysicalRange {
    pub types: Vec<LogicalType>,
    pub start: i128,
    pub increment: i128,
    pub count: u64,
}

impl PhysicalOperator for PhysicalRange {
    fn name(&self) -> &'static str {
        "RANGE"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0u64)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let done = state.downcast_mut::<u64>().expect("range state");
        if *done >= self.count {
            return Ok(None);
        }
        let chunk = self.chunk_at(*done);
        *done += chunk.len() as u64;
        Ok(Some(chunk))
    }
    /// Threads make the values of a range of at least two morsels, each of [`RANGE_MORSEL_ROWS`] (as C++'s
    /// `range` makes those of the morsels of its `ParallelTableFunction` state).
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        let morsels = self.count.div_ceil(RANGE_MORSEL_ROWS);
        (morsels >= 2).then(|| (Box::new(()) as SharedSourceState, morsels as usize))
    }
    fn parallel_chunks(
        &self,
        _state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        let mut done = index as u64 * RANGE_MORSEL_ROWS;
        let end = self.count.min(done + RANGE_MORSEL_ROWS);
        while done < end {
            let chunk = self.chunk_at(done);
            done += chunk.len() as u64;
            emit(chunk)?;
        }
        Ok(())
    }
}

/// The values of a morsel of [`PhysicalRange`]: those of a row group, in full chunks.
const RANGE_MORSEL_ROWS: u64 = 60 * STANDARD_VECTOR_SIZE as u64;

impl PhysicalRange {
    /// The chunk of the values from the one at position `done` on.
    fn chunk_at(&self, done: u64) -> DataChunk {
        let count = (self.count - done).min(STANDARD_VECTOR_SIZE as u64) as usize;
        let mut column = Vector::new(LogicalType::BIGINT, count);
        let first = self.start + done as i128 * self.increment;
        for (i, slot) in column.data_mut::<i64>().iter_mut().enumerate().take(count) {
            *slot = (first + i as i128 * self.increment) as i64;
        }
        DataChunk::from_columns(vec![column], count)
    }
}

/// `PhysicalDummyScan`: one row, for a SELECT without FROM.
#[derive(Debug)]
pub struct PhysicalDummyScan {
    pub types: Vec<LogicalType>,
}

impl PhysicalOperator for PhysicalDummyScan {
    fn name(&self) -> &'static str {
        "DUMMY_SCAN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(false)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let done = state.downcast_mut::<bool>().expect("dummy scan state");
        if *done {
            return Ok(None);
        }
        *done = true;
        let columns = self.types.iter().map(|t| Vector::constant_null(t.clone())).collect();
        Ok(Some(DataChunk::from_columns(columns, 1)))
    }
}

/// `PhysicalColumnDataScan`: chunks that are there already, as they are.
#[derive(Debug)]
pub struct PhysicalChunkScan {
    pub types: Vec<LogicalType>,
    pub chunks: Arc<Vec<DataChunk>>,
}

impl PhysicalOperator for PhysicalChunkScan {
    fn name(&self) -> &'static str {
        "COLUMN_DATA_SCAN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let next = state.downcast_mut::<usize>().expect("chunk scan state");
        let chunk = self.chunks.get(*next).cloned();
        *next += 1;
        Ok(chunk)
    }
}

// Ported from the `PhysicalTableScan` of a table function, as cpp-baseline/src/main/capi/v1/table_function-c.cpp's
// `CTableFunctionInit`, `CTableFunctionLocalInit` and `CTableFunction` run in it @ rust-port-baseline

/// `PhysicalTableScan` of a table function the client registered: its init runs when the scan starts, and then
/// its function gives chunks until it gives an empty one.
#[derive(Debug)]
pub struct PhysicalUserTableScan {
    pub types: Vec<LogicalType>,
    pub scan: crate::function::udf::UserTableScan,
}

impl PhysicalOperator for PhysicalUserTableScan {
    fn name(&self) -> &'static str {
        "TABLE_SCAN"
    }
    fn explain_details(&self) -> Vec<String> {
        let mut details = vec![format!("Function: {}", self.scan.name)];
        if let Some((cardinality, _)) = self.scan.cardinality {
            details.push(format!("~{cardinality} rows"));
        }
        details
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        // the init runs with the first chunk, as an error of it is an error of the query
        Box::new(None::<Box<dyn crate::function::udf::TableUdfRun>>)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let run = state
            .downcast_mut::<Option<Box<dyn crate::function::udf::TableUdfRun>>>()
            .expect("table function scan state");
        let projection = self.scan.projection.as_deref();
        if run.is_none() {
            let column_ids: Vec<usize> = match projection {
                Some(read) => read.to_vec(),
                None => (0..self.types.len()).collect(),
            };
            *run = Some(self.scan.scan.init(&column_ids)?);
        }
        let run = run.as_mut().expect("initialized above");
        let Some(read) = projection else {
            let mut chunk = DataChunk::new(&self.types);
            run.next(&mut chunk)?;
            return Ok((!chunk.is_empty()).then_some(chunk));
        };
        // the function gives the columns read; the others, which nothing reads, are NULL
        let read_types: Vec<LogicalType> = read.iter().map(|&column| self.types[column].clone()).collect();
        let mut chunk = DataChunk::new(&read_types);
        run.next(&mut chunk)?;
        if chunk.is_empty() {
            return Ok(None);
        }
        let count = chunk.len();
        let mut given = chunk
            .columns_mut()
            .iter_mut()
            .zip(&read_types)
            .map(|(column, ty)| std::mem::replace(column, Vector::constant_null(ty.clone())));
        let mut columns = Vec::with_capacity(self.types.len());
        let mut next_read = read.iter().peekable();
        for (column, ty) in self.types.iter().enumerate() {
            if next_read.next_if(|&&r| r == column).is_some() {
                columns.push(given.next().expect("a column per column read"));
            } else {
                columns.push(Vector::constant_null(ty.clone()));
            }
        }
        Ok(Some(DataChunk::from_columns(columns, count)))
    }
}

/// `PhysicalExpressionScan`: the rows of a VALUES list, evaluated in order.
#[derive(Debug)]
pub struct PhysicalExpressionScan {
    pub types: Vec<LogicalType>,
    pub expressions: crate::planner::logical::Rows,
}

impl PhysicalOperator for PhysicalExpressionScan {
    fn name(&self) -> &'static str {
        "EXPRESSION_SCAN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let next = state.downcast_mut::<usize>().expect("expression scan state");
        if *next >= self.expressions.len() {
            return Ok(None);
        }
        let end = (*next + STANDARD_VECTOR_SIZE).min(self.expressions.len());
        let mut chunk = DataChunk::new(&self.types);
        let single_row = DataChunk::from_columns(Vec::new(), 1);
        for row in &self.expressions[*next..end] {
            let values = row
                .iter()
                .map(|e| Ok(execute(e, &single_row)?.get_value(0)))
                .collect::<Result<Vec<Value>>>()?;
            chunk.append_row(&values)?;
        }
        *next = end;
        Ok(Some(chunk))
    }
}

/// `PhysicalFilter`.
#[derive(Debug)]
pub struct PhysicalFilter {
    pub types: Vec<LogicalType>,
    /// the condition as the query has it, for its text
    pub condition: BoundExpr,
    /// the condition as it is evaluated, with lookups for its lists of constants
    pub test: BoundExpr,
    pub children: Vec<Box<dyn PhysicalOperator>>,
}

impl PhysicalOperator for PhysicalFilter {
    fn set_groups_joined(&mut self, groups: &[bool], repeats: u64) {
        self.children[0].set_groups_joined(groups, repeats);
    }
    fn caches_output(&self) -> bool {
        true
    }

    fn external_input(&self) -> ExternalInput {
        ExternalInput::Pipelined
    }
    fn explain_details(&self) -> Vec<String> {
        vec![self.condition.to_string()]
    }
    fn name(&self) -> &'static str {
        "FILTER"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn parallel_operator(&self) -> bool {
        parallel_expression(&self.condition)
    }
    fn execute(&self, mut input: DataChunk) -> Result<DataChunk> {
        let (sel, count) = select(&self.test, &input)?;
        if count != input.len() {
            input.slice(&sel, count);
        }
        Ok(input)
    }
}

/// `PhysicalUnnest`: the input's columns, repeated, and then the elements of the lists.
#[derive(Debug)]
pub struct PhysicalUnnest {
    pub types: Vec<LogicalType>,
    pub expressions: Vec<BoundExpr>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
}

/// The lists of an input chunk that [`PhysicalUnnest`] reads an output chunk at a time (`UnnestOperatorState`).
struct UnnestState {
    lists: Vec<UnnestList>,
    /// per row of the input, the rows it gives: the length of its longest list
    lengths: Vec<usize>,
    row: usize,
    /// how many of the rows of `row` are out
    position: usize,
}

/// A column of lists: the elements of all of them, and where those of each row are.
struct UnnestList {
    entries: Vec<ListEntry>,
    /// `None` without elements
    elements: Option<Vector>,
}

impl UnnestList {
    fn new(mut lists: Vector, count: usize) -> Self {
        lists.flatten(count);
        let (entries, elements) = match lists.physical_type() {
            PhysicalType::List => {
                let entries = &lists.data::<ListEntry>()[..count];
                // what a NULL row holds may be anything
                let entry = |row| {
                    if lists.is_valid(row) {
                        entries[row]
                    } else {
                        ListEntry::default()
                    }
                };
                ((0..count).map(entry).collect(), lists.list_child())
            }
            PhysicalType::Array => {
                let size = lists.logical_type().array_size().expect("ARRAY has a size") as u64;
                let entry = |row| ListEntry::new(row as u64 * size, if lists.is_valid(row) { size } else { 0 });
                ((0..count).map(entry).collect(), lists.array_child())
            }
            // UNNEST(NULL)
            _ => (vec![ListEntry::default(); count], &lists),
        };
        // elements that are all an untyped NULL have no values
        let any = entries.iter().any(|e: &ListEntry| e.length > 0) && *elements.logical_type() != LogicalType::SQLNULL;
        Self {
            elements: any.then(|| elements.clone()),
            entries,
        }
    }

    /// The elements that `runs` of (input row, first position, count) read, `count` in all: NULL after the end of
    /// a list.
    fn read(&self, ty: &LogicalType, runs: &[(usize, usize, usize)], count: usize) -> Vector {
        let Some(elements) = &self.elements else {
            return Vector::constant_null(ty.clone());
        };
        let mut sel = Vec::with_capacity(count);
        let mut nulls = Vec::new();
        for &(row, first, rows) in runs {
            let entry = self.entries[row];
            let there = (entry.length as usize).saturating_sub(first).min(rows);
            let start = (entry.offset as usize + first) as u32;
            sel.extend((0..there as u32).map(|i| start + i));
            // any element will do for a row made NULL below
            nulls.extend(sel.len()..sel.len() + rows - there);
            sel.resize(sel.len() + rows - there, 0);
        }
        let mut result = elements.clone();
        result.slice(&SelectionVector::from_vec(sel), count);
        // values of its own, so that a chunk that is kept doesn't keep the elements of all lists
        result.flatten(count);
        nulls.into_iter().for_each(|row| result.set_null(row, true));
        result
    }
}

impl PhysicalUnnest {
    fn start(&self, input: &DataChunk) -> Result<UnnestState> {
        let count = input.len();
        let lists = self
            .expressions
            .iter()
            .map(|e| Ok(UnnestList::new(execute(e, input)?, count)))
            .collect::<Result<Vec<_>>>()?;
        let length = |row: usize| lists.iter().map(|l| l.entries[row].length as usize).max().unwrap_or(0);
        Ok(UnnestState {
            lengths: (0..count).map(length).collect(),
            lists,
            row: 0,
            position: 0,
        })
    }
}

impl PhysicalOperator for PhysicalUnnest {
    fn name(&self) -> &'static str {
        "UNNEST"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn operator_state(&self) -> OperatorState {
        Box::new(None::<UnnestState>)
    }
    fn execute_stateful(&self, input: &DataChunk, state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let state = state.downcast_mut::<Option<UnnestState>>().expect("unnest state");
        let current = match state {
            Some(current) => current,
            None => state.insert(self.start(input)?),
        };
        let mut runs = Vec::new();
        let mut rows = Vec::with_capacity(STANDARD_VECTOR_SIZE);
        while rows.len() < STANDARD_VECTOR_SIZE && current.row < current.lengths.len() {
            let left = current.lengths[current.row] - current.position;
            let taken = left.min(STANDARD_VECTOR_SIZE - rows.len());
            if taken > 0 {
                runs.push((current.row, current.position, taken));
                rows.resize(rows.len() + taken, current.row as u32);
                current.position += taken;
            }
            if taken == left {
                current.row += 1;
                current.position = 0;
            }
        }
        let count = rows.len();
        let mut output = input.clone();
        output.slice(&SelectionVector::from_vec(rows), count);
        let mut columns = output.columns().to_vec();
        let types = &self.types[columns.len()..];
        columns.extend(
            current
                .lists
                .iter()
                .zip(types)
                .map(|(list, ty)| list.read(ty, &runs, count)),
        );
        let more = current.lengths[current.row..].iter().any(|&length| length > 0);
        let result = if more {
            OperatorResult::HaveMoreOutput
        } else {
            *state = None;
            OperatorResult::NeedMoreInput
        };
        Ok((DataChunk::from_columns(columns, count), result))
    }
}

/// `PhysicalRecursiveCTE`: gathers the child's rows, then runs the recursive part on the rows of
/// the last round until it adds nothing.
#[derive(Debug)]
pub struct PhysicalRecursiveCte {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    union_all: bool,
    working: Arc<Mutex<ColumnDataCollection>>,
    recurring: Arc<Mutex<ColumnDataCollection>>,
    key: CteKey,
    recursive: LogicalOperator,
    /// the rows of the current round
    data: Mutex<ColumnDataCollection>,
    /// what UNION has seen so far
    seen: Mutex<HashSet<Vec<u8>>>,
    /// whether the recursive part ran yet: it runs once even over an anchor of no rows, where an aggregate without
    /// groups still makes one
    recursed: std::sync::atomic::AtomicBool,
}

// The USING KEY recursion below is ported from
// cpp-baseline/src/execution/operator/set/physical_recursive_cte_keyed.cpp and
// physical_recursive_cte_delta.cpp @ rust-port-baseline (`RecursiveCTEKeyedState`), without the
// pre-aggregation, the direct probes of the state and the reuse of candidate rows, which are
// ways of doing the same work faster.

/// The state of a USING KEY recursion (`RecursiveCTEKeyedState::ht`): a group per key, with a
/// state per aggregate, and what the states were finalized to by the last commit.
struct KeyedState {
    groups: HashMap<Vec<u8>, usize>,
    count: usize,
    /// per key column, the value of each group, by its id
    keys: Vec<Vector>,
    /// per aggregate, the state of each group
    states: Vec<Vec<AggregateState>>,
    /// per aggregate, the finalized state of each group as of the last commit
    /// (`RecursiveCTEFinalizedValues`), which `recurring.name` and the result read
    finalized: Vec<Vector>,
}

impl KeyedState {
    fn new(key: &CteKey) -> Self {
        let vector = |ty: &LogicalType| Vector::new(ty.clone(), STANDARD_VECTOR_SIZE);
        Self {
            groups: HashMap::new(),
            count: 0,
            keys: key.keys.iter().map(|&c| vector(&key.internal_types[c])).collect(),
            states: vec![Vec::new(); key.payload.len()],
            finalized: key.payload.iter().map(|(_, a)| vector(&a.return_type)).collect(),
        }
    }
}

impl PhysicalRecursiveCte {
    pub fn new(
        types: Vec<LogicalType>,
        children: Vec<Box<dyn PhysicalOperator>>,
        union_all: bool,
        working: Arc<Mutex<ColumnDataCollection>>,
        recurring: Arc<Mutex<ColumnDataCollection>>,
        key: CteKey,
        recursive: LogicalOperator,
    ) -> Self {
        // the anchor's rows, which are of the types of the rows a USING KEY aggregates
        let input_types = if key.is_empty() {
            types.clone()
        } else {
            key.internal_types.clone()
        };
        let data = Mutex::new(ColumnDataCollection::new(input_types));
        Self {
            types,
            children,
            union_all,
            working,
            recurring,
            key,
            recursive,
            data,
            seen: Mutex::default(),
            recursed: std::sync::atomic::AtomicBool::new(false),
        }
    }

    /// `CommitUsingKeyUpdates`: adds the candidate `rows` to the states of their keys, and
    /// finalizes the states. Returns the groups whose finalized row changed and the first new group
    /// (`FinalizeUsingKeyDelta`).
    fn commit(&self, rows: &ColumnDataCollection, state: &mut KeyedState) -> Result<(Vec<usize>, usize)> {
        let before = state.count;
        // the groups there were before, in the order the rows first touched them
        let mut touched = Vec::new();
        let mut is_touched = vec![false; before];
        for chunk in rows.chunks() {
            let count = chunk.len();
            // the keys group by their collated values
            let columns = self
                .key
                .keys
                .iter()
                .zip(&self.key.key_normalizers)
                .map(|(&c, normalizer)| match normalizer {
                    Some(normalizer) => execute(normalizer, chunk).map(Cow::Owned),
                    None => Ok(Cow::Borrowed(chunk.column(c))),
                })
                .collect::<Result<Vec<Cow<Vector>>>>()?;
            let columns: Vec<&Vector> = columns.iter().map(|c| c.as_ref()).collect();
            let encoded = group_keys(&columns, count)?;
            let first_new = state.count;
            let mut new_rows = Vec::new();
            let mut targets = Vec::with_capacity(count);
            for (row, key) in encoded.into_iter().enumerate() {
                let next = state.count;
                let id = *state.groups.entry(key).or_insert(next);
                if id == next {
                    state.count += 1;
                    new_rows.push(row as u32);
                } else if id < before && !std::mem::replace(&mut is_touched[id], true) {
                    touched.push(id);
                }
                targets.push((row, id));
            }
            if !new_rows.is_empty() {
                let new_count = new_rows.len();
                let sel = SelectionVector::from_vec(new_rows);
                for (values, &column) in state.keys.iter_mut().zip(&self.key.keys) {
                    values.copy_from(chunk.column(column), &sel, new_count, first_new, StringCopy::Deep);
                }
            }
            for ((_, aggregate), states) in self.key.payload.iter().zip(state.states.iter_mut()) {
                states.resize(state.count, aggregate.function.kind.initial_state());
                let input = aggregate.children.first().map(|c| execute(c, chunk)).transpose()?;
                aggregate.function.update(input.as_ref(), count, &targets, states)?;
            }
        }
        let mut finalized = Vec::with_capacity(self.key.payload.len());
        for ((_, aggregate), states) in self.key.payload.iter().zip(&state.states) {
            let mut column = Vector::new(aggregate.return_type.clone(), state.count.max(1));
            let input = aggregate.children.first().map(|c| &c.return_type);
            aggregate
                .function
                .finalize_into(states, &aggregate.return_type, input, &mut column)?;
            finalized.push(column);
        }
        // a group changed when one of its finalized values is distinct from what it was
        let mut changed = vec![false; touched.len()];
        if !touched.is_empty() {
            let sel = SelectionVector::from_vec(touched.iter().map(|&id| id as u32).collect());
            let count = touched.len();
            let compared = |values: &Vector, comparison: &Option<BoundExpr>| -> Result<Vec<Vec<u8>>> {
                let mut values = values.clone();
                values.slice(&sel, count);
                if let Some(comparison) = comparison {
                    values = execute(comparison, &DataChunk::from_columns(vec![values], count))?;
                }
                group_keys(&[&values], count)
            };
            for ((old, new), comparison) in state
                .finalized
                .iter()
                .zip(&finalized)
                .zip(&self.key.payload_comparisons)
            {
                let old_keys = compared(old, comparison)?;
                let new_keys = compared(new, comparison)?;
                for ((changed, old), new) in changed.iter_mut().zip(old_keys).zip(new_keys) {
                    *changed |= old != new;
                }
            }
        }
        state.finalized = finalized;
        let changed = touched
            .into_iter()
            .zip(changed)
            .filter_map(|(id, changed)| changed.then_some(id))
            .collect();
        Ok((changed, before))
    }

    /// The finalized rows of the groups `ids`, all of them for `None` (`AssembleStateRows`).
    fn state_rows(&self, state: &KeyedState, ids: Option<&[usize]>) -> ColumnDataCollection {
        let mut result = ColumnDataCollection::new(self.types.clone());
        let total = ids.map_or(state.count, <[usize]>::len);
        let sources = self
            .key
            .keys
            .iter()
            .zip(&state.keys)
            .chain(self.key.payload.iter().map(|(c, _)| c).zip(&state.finalized));
        let sources: Vec<(usize, &Vector)> = sources.map(|(&c, v)| (c, v)).collect();
        for start in (0..total).step_by(STANDARD_VECTOR_SIZE) {
            let count = (total - start).min(STANDARD_VECTOR_SIZE);
            let sel = ids
                .map(|ids| SelectionVector::from_vec(ids[start..start + count].iter().map(|&id| id as u32).collect()));
            let mut columns: Vec<Option<Vector>> = vec![None; self.types.len()];
            for &(column, source) in &sources {
                let mut vector = Vector::new(self.types[column].clone(), count);
                match &sel {
                    Some(sel) => vector.copy_from(source, sel, count, 0, StringCopy::Reference),
                    None => vector.copy_range_from(source, start, count, 0, StringCopy::Reference),
                }
                columns[column] = Some(vector);
            }
            let columns = columns.into_iter().map(|c| c.expect("a key or an aggregate")).collect();
            result.append(&DataChunk::from_columns(columns, count));
        }
        result
    }

    /// USING KEY: runs all rounds, and leaves the rows of all keys in `data`. Every round commits
    /// its rows to the states; the next one reads them all with UNION ALL, and with UNION the
    /// finalized rows of the keys that are new or whose row changed (`GetUsingKeyDataInternal`).
    fn run_keyed(&self) -> Result<()> {
        let mut state = KeyedState::new(&self.key);
        let mut first = true;
        let mut rows = std::mem::replace(
            &mut *self.data.lock(),
            ColumnDataCollection::new(self.key.internal_types.clone()),
        );
        loop {
            let (changed, first_new) = self.commit(&rows, &mut state)?;
            *self.recurring.lock() = self.state_rows(&state, None);
            if self.key.once {
                // the recursive part does not recurse: its rows join the anchor's, once
                let mut plan = self.recursive.clone();
                plan.clear_subquery_results();
                let rows = run_plan(plan)?;
                self.commit(&rows, &mut state)?;
                break;
            }
            let next = if self.union_all {
                rows
            } else {
                let mut ids = changed;
                ids.extend(first_new..state.count);
                self.state_rows(&state, Some(&ids))
            };
            // the recursive part runs once even after an anchor without rows
            if next.is_empty() && !first {
                break;
            }
            first = false;
            *self.working.lock() = next;
            let mut plan = self.recursive.clone();
            plan.clear_subquery_results();
            rows = run_plan(plan)?;
        }
        *self.data.lock() = self.state_rows(&state, None);
        Ok(())
    }

    /// The rows of `rows` that UNION keeps: the ones not `seen` before.
    fn new_rows(&self, rows: ColumnDataCollection, seen: &mut HashSet<Vec<u8>>) -> Result<ColumnDataCollection> {
        if self.union_all {
            return Ok(rows);
        }
        let mut fresh = ColumnDataCollection::new(self.types.clone());
        for chunk in rows.chunks() {
            let columns: Vec<&Vector> = chunk.columns().iter().collect();
            let keys = group_keys(&columns, chunk.len())?;
            let keep: Vec<u32> = keys
                .into_iter()
                .enumerate()
                .filter(|(_, key)| seen.insert(key.clone()))
                .map(|(row, _)| row as u32)
                .collect();
            let count = keep.len();
            if count > 0 {
                let mut chunk = chunk.clone();
                chunk.slice(&SelectionVector::from_vec(keep), count);
                fresh.append(&chunk);
            }
        }
        Ok(fresh)
    }
}

impl PhysicalOperator for PhysicalRecursiveCte {
    fn name(&self) -> &'static str {
        "REC_CTE"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let mut data = self.data.lock();
        data.append(chunk);
        check_buffered(&data)
    }
    fn finalize(&self) -> Result<()> {
        // each run starts over: a plan run again, or a recursion inside a subquery run per outer row, must not see
        // the recurring rows or the seen rows of the last run
        self.recurring.lock().reset();
        self.seen.lock().clear();
        self.recursed.store(false, std::sync::atomic::Ordering::SeqCst);
        if !self.key.is_empty() {
            return self.run_keyed();
        }
        let mut data = self.data.lock();
        let anchor = std::mem::replace(&mut *data, ColumnDataCollection::new(self.types.clone()));
        *data = self.new_rows(anchor, &mut self.seen.lock())?;
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    /// A round runs when the rows of the last one have gone, so a LIMIT above can stop recursion
    /// that would never end.
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        loop {
            if let Some(chunk) = scan_collection(&self.data, state) {
                return Ok(Some(chunk));
            }
            if !self.key.is_empty() {
                return Ok(None);
            }
            let round = std::mem::replace(&mut *self.data.lock(), ColumnDataCollection::new(self.types.clone()));
            let first = !self.recursed.swap(true, std::sync::atomic::Ordering::SeqCst);
            if round.is_empty() && !first {
                return Ok(None);
            }
            {
                let mut recurring = self.recurring.lock();
                for chunk in round.chunks() {
                    recurring.append(chunk);
                }
            }
            *self.working.lock() = round;
            let mut plan = self.recursive.clone();
            plan.clear_subquery_results();
            let rows = run_plan(plan)?;
            *self.data.lock() = self.new_rows(rows, &mut self.seen.lock())?;
            *state.downcast_mut::<usize>().expect("collection scan state") = 0;
        }
    }
}

/// `PhysicalCTE`: the rows of its first child go into the CTE's table before its second child
/// runs, whose CTE scans read them; its own rows are those of the second child, which go through it to what is above
/// it as they come.
#[derive(Debug)]
pub struct PhysicalMaterializedCte {
    /// what its rows take of the memory limit
    pub buffered: Buffered,
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub name: String,
    pub table_index: usize,
    /// what the CTE scans read
    pub data: Arc<Mutex<ColumnDataCollection>>,
    /// the rows of the first child until it is done
    definition: Mutex<ColumnDataCollection>,
    /// the rows threads sank, by the morsel they came from, until they go into `definition` in the order of their
    /// morsels, the order one thread would have given them
    batches: Mutex<LocalBatches>,
    /// how many rows threads sank, for the memory limit
    parallel_rows: AtomicUsize,
    /// whether its rows can go straight to the pipelines that read them (`PhysicalCTE::exchange`):
    /// not in or around a recursive CTE
    pub exchange: bool,
    /// whether its definition writes (`cte_body_has_side_effects`): it then runs to its end even if
    /// nothing reads its rows any more
    pub side_effects: bool,
    /// the bytes its rows take, by the estimate (`EstimateMaterializationSize`)
    pub estimated_size: u64,
    /// how its rows go to what reads them, once the pipelines are built
    pub fanout: Mutex<CteFanout>,
    /// whether its rows are kept for scans that read them after it is done: not when every scan of
    /// it takes them as they come (`STREAMING_FANOUT`)
    pub store: AtomicBool,
}

/// How a materialized CTE hands out its rows (`PipelineBroadcastExchangeConsumerSummary`): its
/// scans either take them as they come (direct) or read them once it is done (materialized).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CteFanout {
    /// whether the pipelines are built and each scan has its mode (`CTEPipelineSelectionState`)
    pub resolved: bool,
    pub direct: usize,
    pub materialized: usize,
}

impl CteFanout {
    /// `PhysicalCTE::GetExecutionMode`
    pub fn execution_mode(&self) -> &'static str {
        if self.direct == 0 {
            "MATERIALIZED"
        } else if self.materialized > 0 {
            "HYBRID_FANOUT"
        } else {
            "STREAMING_FANOUT"
        }
    }
}

/// The groups of some parts whose hash another group of them has: a table of every hash of the parts, open
/// addressing with linear probing, built in one pass, which marks such groups as it finds them. A slot holds a hash
/// with its two lowest bits set aside, one for a slot in use and one for a hash seen again, and the group that had
/// it first; hashes that differ only in those bits are taken for the same: such a group then goes through the group
/// table, which finds it apart from the other. A shared hash is never missed.
struct SharedHashes {
    slots: Vec<u64>,
    /// per slot, the group (by its place among the groups of all the parts) whose hash it took first
    owners: Vec<u32>,
    /// per group of the parts, in their order, whether another group has its hash: a bit each
    marked: Vec<u64>,
    mask: usize,
    shared: usize,
}

impl SharedHashes {
    const USED: u64 = 1;
    const AGAIN: u64 = 2;

    /// The hashes of the `total` groups of `parts`.
    fn of(parts: &[PartData], total: usize) -> Self {
        let capacity = (total * 2).next_power_of_two().max(16);
        let mut table = Self {
            slots: vec![0; capacity],
            owners: vec![0; capacity],
            marked: vec![0; total.div_ceil(64)],
            mask: capacity - 1,
            shared: 0,
        };
        // the slots a few hashes on are asked for ahead, as each is in a random place of a table larger than the cache
        const AHEAD: usize = 16;
        let mut group = 0u32;
        for part in parts {
            for (i, &hash) in part.hashes.iter().enumerate() {
                if let Some(&next) = part.hashes.get(i + AHEAD) {
                    pintaildb_common::prefetch(&table.slots[table.start(next)]);
                }
                table.insert(hash, group);
                group += 1;
            }
        }
        table
    }

    /// Adds `hash` of group `group`, marking it and the group that had it first when it is there.
    fn insert(&mut self, hash: u64, group: u32) {
        let key = (hash | Self::USED) & !Self::AGAIN;
        let mut at = self.start(hash);
        loop {
            let slot = &mut self.slots[at];
            if *slot == 0 {
                *slot = key;
                self.owners[at] = group;
                return;
            }
            if *slot & !Self::AGAIN == key {
                if *slot & Self::AGAIN == 0 {
                    *slot |= Self::AGAIN;
                    self.shared += 1;
                    let owner = self.owners[at] as usize;
                    self.marked[owner / 64] |= 1 << (owner % 64);
                }
                self.marked[group as usize / 64] |= 1 << (group % 64);
                return;
            }
            at = (at + 1) & self.mask;
        }
    }

    /// Where the probe for `hash` starts: bits above the two set aside, and below those that chose the partition.
    fn start(&self, hash: u64) -> usize {
        (hash >> 2) as usize & self.mask
    }

    /// How many hashes more than one group has.
    fn len(&self) -> usize {
        self.shared
    }

    /// Of the `count` groups from group `first` on (by their place among the groups of all the parts), those whose
    /// hash another group has, counted from `first`.
    fn rows_of(&self, first: usize, count: usize) -> Vec<u32> {
        let mut rows = Vec::new();
        let end = first + count;
        let mut at = first;
        while at < end {
            let word = at / 64;
            // the bits of this word from `at` to before `end`
            let mut bits = self.marked[word] >> (at % 64);
            let span = (64 - at % 64).min(end - at);
            if span < 64 {
                bits &= (1u64 << span) - 1;
            }
            while bits != 0 {
                rows.push((at - first) as u32 + bits.trailing_zeros());
                bits &= bits - 1;
            }
            at += span;
        }
        rows
    }
}

/// What a task of a merge finds groups that other parts may have in ([`PhysicalAggregate::absorb_apart`]).
struct MergeLookup {
    /// the groups whose hash another group of the parts has, by their values
    table: GroupTable,
    /// per entry of `table`, the id of its group in the merge, or `usize::MAX` before it has one
    ids_of_table: Vec<usize>,
    shared: SharedHashes,
}

/// From how many rows the morsels a CTE's threads sank are put together on threads.
const PARALLEL_CTE_ROWS: usize = 1 << 16;

impl PhysicalMaterializedCte {
    pub fn new(
        types: Vec<LogicalType>,
        children: Vec<Box<dyn PhysicalOperator>>,
        name: String,
        table_index: usize,
        data: Arc<Mutex<ColumnDataCollection>>,
    ) -> Self {
        let definition = Mutex::new(ColumnDataCollection::new(children[0].types().to_vec()));
        Self {
            buffered: Buffered::new(MemoryTag::ColumnData),
            types,
            children,
            name,
            table_index,
            data,
            definition,
            batches: Default::default(),
            parallel_rows: AtomicUsize::new(0),
            exchange: true,
            side_effects: false,
            estimated_size: 0,
            fanout: Mutex::new(CteFanout::default()),
            store: AtomicBool::new(true),
        }
    }

    /// Whether the rows of the definition are kept: only while a scan reads them after it is done.
    fn keeps(&self) -> bool {
        self.store.load(Ordering::Relaxed)
    }

    /// The rows threads sank, into the collection in the order of their morsels, before rows that come after them
    /// (a join's rows that matched nothing, sunk once its probe is done).
    fn take_batches(&self) {
        let mut batches = std::mem::take(&mut *self.batches.lock());
        if batches.is_empty() {
            return;
        }
        batches.sort_by_key(|(batch, _)| *batch);
        let mut target = self.definition.lock();
        let rows: usize = batches.iter().map(|(_, rows)| rows.len()).sum();
        let chunks: usize = batches.iter().map(|(_, rows)| rows.chunk_count()).sum();
        // the scans of a CTE read its chunks one after another, so those that morsels ended on can stay partial, unless
        // they are so many that what reads them would work on few rows at a time
        if rows >= chunks * (pintaildb_common::STANDARD_VECTOR_SIZE / 2) {
            for (_, rows) in batches {
                target.append_chunks(rows);
            }
            return;
        }
        let threads = super::temporary::current().threads();
        if threads < 2 || rows < PARALLEL_CTE_ROWS {
            for (_, rows) in batches {
                target.combine(rows);
            }
            return;
        }
        // many rows, of morsels that end on partial chunks, which one thread would copy after each other: the
        // chunks they make are made on the query's threads
        let types = target.types().to_vec();
        let parts = std::iter::once(std::mem::replace(
            &mut *target,
            ColumnDataCollection::new(types.clone()),
        ))
        .chain(batches.into_iter().map(|(_, rows)| rows))
        .collect();
        let concat = pintaildb_common::column_data::Concat::new(types.clone(), parts);
        match super::workers::parts(threads, concat.chunk_count(), |index| Ok(concat.build(index))) {
            Ok(chunks) => *target = concat.finish(chunks),
            // stopped: the query fails anyway, and its rows are not read
            Err(_) => *target = ColumnDataCollection::new(types),
        }
    }
}

impl PhysicalOperator for PhysicalMaterializedCte {
    fn name(&self) -> &'static str {
        "CTE"
    }
    fn as_materialized_cte(&self) -> Option<&PhysicalMaterializedCte> {
        Some(self)
    }
    /// `PhysicalCTE::ParamsToString`, after the CTE name and table index. There is no exchange
    /// buffer, so there are no buffered consumers.
    fn fanout_details(&self) -> Vec<(String, String)> {
        let entry = |key: &str, value: String| (key.to_string(), value);
        let fanout = self.fanout.lock();
        if self.exchange && !fanout.resolved {
            let mut details = vec![entry("Execution Mode", "PIPELINE_DEPENDENT".to_string())];
            if self.side_effects {
                details.push(entry("Run To Completion", "true".to_string()));
            }
            return details;
        }
        let mut details = vec![entry("Execution Mode", fanout.execution_mode().to_string())];
        if fanout.direct > 0 {
            if self.side_effects {
                details.push(entry("Run To Completion", "true".to_string()));
            }
            details.push(entry("Fanout Mode", "DIRECT".to_string()));
            details.push(entry("Consumers", fanout.direct.to_string()));
            details.push(entry("Direct Consumers", fanout.direct.to_string()));
            details.push(entry("Buffered Consumers", "0".to_string()));
            details.push(entry("Chunk Storage", "NONE".to_string()));
        }
        if self.exchange && fanout.materialized > 0 {
            details.push(entry("Materialized Consumers", fanout.materialized.to_string()));
        }
        details
    }
    fn explain_details(&self) -> Vec<String> {
        vec![
            format!("CTE Name: {}", self.name),
            format!("Table Index: {}", self.table_index),
        ]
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        if !self.keeps() {
            return Ok(());
        }
        self.take_batches();
        self.buffered.add_chunk(chunk);
        let mut data = self.definition.lock();
        data.append_dense(chunk);
        check_buffered(&data)
    }
    /// `PhysicalCTE` is a parallel sink that keeps the order of its input: each thread keeps the rows of a morsel
    /// together, as [`PhysicalResultCollector`] does.
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        Box::new(LocalBatches::new())
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        if !self.keeps() {
            return Ok(());
        }
        let local: &mut LocalBatches = local.downcast_mut().expect("CTE local state");
        if local.last().is_none_or(|(last, _)| *last != batch) {
            local.push((batch, ColumnDataCollection::new(self.children[0].types().to_vec())));
        }
        self.buffered.add_chunk(chunk);
        local.last_mut().expect("just pushed").1.append_dense(chunk);
        let rows = self.parallel_rows.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len();
        check_buffered_rows(self.children[0].types(), rows)
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        let local = *local.downcast::<LocalBatches>().expect("CTE local state");
        self.batches.lock().extend(local);
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        self.take_batches();
        let types = self.children[0].types().to_vec();
        *self.data.lock() = std::mem::replace(&mut *self.definition.lock(), ColumnDataCollection::new(types));
        Ok(())
    }
    fn streamed_child(&self) -> usize {
        1
    }
    /// The rows of its query, from any thread. As the sink of its definition it takes none from elsewhere
    /// ([`Self::external_input`]): it keeps their order, and it has direct consumers of its own.
    fn passes_external_input(&self) -> bool {
        true
    }
    fn parallel_operator(&self) -> bool {
        true
    }
    fn execute(&self, input: DataChunk) -> Result<DataChunk> {
        Ok(input)
    }
}

/// The rows of the last round of a recursive CTE, of a materialized CTE, or of a delim join.
#[derive(Debug)]
pub struct PhysicalWorkingTable {
    pub types: Vec<LogicalType>,
    pub working: Arc<Mutex<ColumnDataCollection>>,
    /// as a consumer of a materialized CTE that pushes its rows into this scan's pipeline: which
    /// one (`PhysicalCTEConsumerSource::consumer_idx`)
    pub direct: Mutex<Option<usize>>,
}

impl PhysicalWorkingTable {
    pub fn new(types: Vec<LogicalType>, working: Arc<Mutex<ColumnDataCollection>>) -> Self {
        Self {
            types,
            working,
            direct: Mutex::new(None),
        }
    }
}

impl PhysicalOperator for PhysicalWorkingTable {
    fn name(&self) -> &'static str {
        "CTE_SCAN"
    }
    fn as_working_table(&self) -> Option<&PhysicalWorkingTable> {
        Some(self)
    }
    /// `PhysicalCTEConsumerSource::ParamsToString`, after the CTE index: the profiler shows the
    /// parameters of the source that ran, which is the consumer source of a direct consumer.
    fn fanout_details(&self) -> Vec<(String, String)> {
        match *self.direct.lock() {
            Some(consumer) => vec![
                ("CTE Mode".to_string(), "DIRECT".to_string()),
                ("Consumer".to_string(), consumer.to_string()),
            ],
            None => Vec::new(),
        }
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        Ok(scan_collection(&self.working, state))
    }
    /// `PhysicalColumnDataScan` of a materialized CTE on threads: its chunks, a morsel each, so that what reads them
    /// (an aggregate, a join's build) runs on threads too. Few chunks are not worth the threads.
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        const PARALLEL_CHUNKS: usize = 8;
        let working = self.working.lock();
        if working.chunk_count() < PARALLEL_CHUNKS {
            return None;
        }
        let chunks: Vec<DataChunk> = working.chunks().cloned().collect();
        let count = chunks.len();
        Some((Box::new(chunks), count))
    }
    fn parallel_chunk(&self, state: &SharedSourceState, index: usize) -> Result<Option<DataChunk>> {
        let chunks = state.downcast_ref::<Vec<DataChunk>>().expect("CTE scan chunks");
        Ok(chunks.get(index).cloned())
    }
}

/// A join whose right side runs once per combination of correlated values of the left side.
#[derive(Debug)]
pub struct PhysicalLateralJoin {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub join_type: JoinType,
    pub right: LogicalOperator,
    pub bindings: Vec<ColumnBinding>,
    pub correlated: Vec<BoundExpr>,
    pub predicate: Option<BoundExpr>,
    pub results: Mutex<HashMap<Vec<u8>, Arc<ColumnDataCollection>>>,
}

impl PhysicalLateralJoin {
    /// The rows of the right side for a row of the left one.
    fn right_rows(&self, key: &[u8], values: Vec<Value>, volatile: bool) -> Result<Arc<ColumnDataCollection>> {
        if !volatile && let Some(rows) = self.results.lock().get(key) {
            return Ok(rows.clone());
        }
        let mut plan = self.right.clone();
        let columns: Vec<_> = self.bindings.iter().copied().zip(values).collect();
        plan.substitute_columns(&columns);
        let rows = Arc::new(run_plan(plan)?);
        if !volatile {
            self.results.lock().insert(key.to_vec(), rows.clone());
        }
        Ok(rows)
    }

    fn join_chunk(&self, input: &DataChunk) -> Result<VecDeque<DataChunk>> {
        let count = input.len();
        let left_count = input.column_count();
        let columns = self
            .correlated
            .iter()
            .map(|c| execute(c, input))
            .collect::<Result<Vec<_>>>()?;
        let keys = group_keys(&columns.iter().collect::<Vec<_>>(), count)?;
        let volatile = self.right.is_volatile();
        let mut output = VecDeque::new();
        for (row, key) in keys.iter().enumerate() {
            let values = columns.iter().map(|c| c.get_value(row)).collect();
            let rows = self.right_rows(key, values, volatile)?;
            let mut matched = false;
            for chunk in rows.chunks() {
                let mut left = input.clone();
                left.slice(&SelectionVector::from_vec(vec![row as u32; chunk.len()]), chunk.len());
                let mut joined = left.columns().to_vec();
                joined.extend(chunk.columns().iter().cloned());
                let mut joined = DataChunk::from_columns(joined, chunk.len());
                if let Some(predicate) = &self.predicate {
                    let (selection, selected) =
                        super::expression_executor::as_join_condition(|| select(predicate, &joined))?;
                    if selected != joined.len() {
                        joined.slice(&selection, selected);
                    }
                }
                if !joined.is_empty() {
                    matched = true;
                    output.push_back(joined);
                }
            }
            if !matched && self.join_type == JoinType::Left {
                let mut left = input.clone();
                left.slice(&SelectionVector::from_vec(vec![row as u32]), 1);
                let mut joined = left.columns().to_vec();
                joined.extend(
                    self.types[left_count..]
                        .iter()
                        .map(|t| Vector::constant_null(t.clone())),
                );
                output.push_back(DataChunk::from_columns(joined, 1));
            }
        }
        Ok(output)
    }
}

impl PhysicalOperator for PhysicalLateralJoin {
    fn name(&self) -> &'static str {
        "LATERAL_JOIN"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn operator_state(&self) -> OperatorState {
        Box::new(VecDeque::<DataChunk>::new())
    }
    fn execute_stateful(&self, input: &DataChunk, state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let pending = state.downcast_mut::<VecDeque<DataChunk>>().expect("lateral join state");
        if pending.is_empty() {
            *pending = self.join_chunk(input)?;
        }
        let Some(chunk) = pending.pop_front() else {
            return Ok((DataChunk::from_columns(Vec::new(), 0), OperatorResult::NeedMoreInput));
        };
        let result = if pending.is_empty() {
            OperatorResult::NeedMoreInput
        } else {
            OperatorResult::HaveMoreOutput
        };
        Ok((chunk, result))
    }
}

/// `PhysicalUnion`: collects the rows of its children, and emits them in that order. Below an aggregate it keeps no
/// rows: its children's pipelines push them through it into the aggregate (`streams_union`).
#[derive(Debug)]
pub struct PhysicalUnion {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    rows: OrderedRows,
}

impl PhysicalUnion {
    pub fn new(types: Vec<LogicalType>, children: Vec<Box<dyn PhysicalOperator>>) -> Self {
        Self {
            rows: OrderedRows::new(types.clone()),
            types,
            children,
        }
    }
}

impl PhysicalOperator for PhysicalUnion {
    fn name(&self) -> &'static str {
        "UNION"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn is_union(&self) -> bool {
        true
    }
    fn external_input(&self) -> ExternalInput {
        ExternalInput::Pipelined
    }
    fn parallel_operator(&self) -> bool {
        true
    }
    fn execute(&self, input: DataChunk) -> Result<DataChunk> {
        Ok(input)
    }
    fn is_sink(&self) -> bool {
        true
    }
    fn sink_children(&self) -> Vec<usize> {
        (0..self.children.len()).collect()
    }
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        self.rows.sink(chunk)
    }
    fn parallel_sink_input(&self, _input: usize) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        self.rows.start_thread()
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        self.rows.sink_on_thread(local, batch, chunk)
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        self.rows.end_thread(local)
    }
    fn finish_input(&self, _input: usize) -> Result<()> {
        self.rows.end_input();
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        self.rows.finish().map(|_| ())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let next = state.downcast_mut::<usize>().expect("union scan state");
        let chunk = self.rows.chunks().get(*next).cloned();
        *next += 1;
        Ok(chunk)
    }
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        self.rows.parallel_source()
    }
    fn parallel_chunk(&self, state: &SharedSourceState, index: usize) -> Result<Option<DataChunk>> {
        Ok(OrderedRows::parallel_chunk(state, index))
    }
}

/// EXCEPT and INTERSECT: C++ plans them as joins, with a window for the `ALL` forms.
#[derive(Debug)]
pub struct PhysicalExceptIntersect {
    /// what its rows take of the memory limit
    pub buffered: Buffered,
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    except: bool,
    all: bool,
    /// the rows of the first child, and of the result once it is final
    data: Mutex<ColumnDataCollection>,
    /// how often each row of the second child occurs
    counts: Mutex<std::collections::HashMap<Vec<u8>, usize>>,
    /// what rows match by (their collated columns); empty for the rows themselves
    keys: Vec<BoundExpr>,
}

impl PhysicalExceptIntersect {
    pub fn new(
        types: Vec<LogicalType>,
        children: Vec<Box<dyn PhysicalOperator>>,
        except: bool,
        all: bool,
        keys: Vec<BoundExpr>,
    ) -> Self {
        let data = Mutex::new(ColumnDataCollection::new(types.clone()));
        Self {
            buffered: Buffered::new(MemoryTag::ColumnData),
            types,
            children,
            except,
            all,
            data,
            counts: Mutex::default(),
            keys,
        }
    }

    /// The match keys of the rows of `chunk`.
    fn row_keys(&self, chunk: &DataChunk) -> Result<Vec<Vec<u8>>> {
        if self.keys.is_empty() {
            let columns: Vec<&Vector> = chunk.columns().iter().collect();
            return group_keys(&columns, chunk.len());
        }
        let vectors = self
            .keys
            .iter()
            .map(|key| super::expression_executor::execute(key, chunk))
            .collect::<Result<Vec<_>>>()?;
        let columns: Vec<&Vector> = vectors.iter().collect();
        group_keys(&columns, chunk.len())
    }
}

impl PhysicalOperator for PhysicalExceptIntersect {
    fn name(&self) -> &'static str {
        if self.except { "EXCEPT" } else { "INTERSECT" }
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
        unreachable!("the input is told apart")
    }
    fn sink_input(&self, input: usize, chunk: &DataChunk) -> Result<()> {
        if input == 0 {
            self.buffered.add_chunk(chunk);
            let mut data = self.data.lock();
            data.append(chunk);
            return check_buffered(&data);
        }
        let keys = self.row_keys(chunk)?;
        let mut counts = self.counts.lock();
        for key in keys {
            *counts.entry(key).or_default() += 1;
        }
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        let mut data = self.data.lock();
        let mut counts = self.counts.lock();
        let mut result = ColumnDataCollection::new(self.types.clone());
        for index in 0..data.chunk_count() {
            let mut chunk = data.chunk(index).clone();
            let keys = self.row_keys(&chunk)?;
            let mut keep = Vec::new();
            for (row, key) in keys.iter().enumerate() {
                let found = match counts.get_mut(key) {
                    Some(count) if *count > 0 => {
                        if self.all {
                            *count -= 1;
                        }
                        true
                    }
                    _ => false,
                };
                if found != self.except {
                    keep.push(row as u32);
                }
            }
            let count = keep.len();
            chunk.slice(&SelectionVector::from_vec(keep), count);
            if count > 0 {
                result.append(&chunk);
            }
        }
        *data = result;
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        Ok(scan_collection(&self.data, state))
    }
}

/// `PhysicalProjection`.
#[derive(Debug)]
pub struct PhysicalProjection {
    pub types: Vec<LogicalType>,
    pub expressions: Vec<BoundExpr>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
}

impl PhysicalOperator for PhysicalProjection {
    fn set_groups_joined(&mut self, groups: &[bool], repeats: u64) {
        let mut below = vec![false; self.children[0].types().len()];
        for (expression, _) in self.expressions.iter().zip(groups).filter(|&(_, &group)| group) {
            super::mark_columns_read(expression, &mut below);
        }
        self.children[0].set_groups_joined(&below, repeats);
    }
    fn external_input(&self) -> ExternalInput {
        ExternalInput::Pipelined
    }
    fn name(&self) -> &'static str {
        "PROJECTION"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn parallel_operator(&self) -> bool {
        self.expressions.iter().all(parallel_expression)
    }
    fn execute(&self, input: DataChunk) -> Result<DataChunk> {
        let columns = self
            .expressions
            .iter()
            .map(|e| execute(e, &input))
            .collect::<Result<Vec<_>>>()?;
        Ok(DataChunk::from_columns(columns, input.len()))
    }
    /// Per expression, the buffer of the vector it gave last ([`execute_cached`]).
    fn operator_state(&self) -> OperatorState {
        Box::new(ProjectionCaches(
            self.expressions.iter().map(|_| VectorCache::default()).collect(),
        ))
    }
    /// As [`Self::execute`], on the chunk as it is given rather than a copy of it, and with its casts into the
    /// buffers they gave last, once those are free.
    fn execute_stateful(&self, input: &DataChunk, state: &mut OperatorState) -> Result<(DataChunk, OperatorResult)> {
        let columns = match state.downcast_mut::<ProjectionCaches>() {
            Some(ProjectionCaches(caches)) if caches.len() == self.expressions.len() => self
                .expressions
                .iter()
                .zip(caches.iter_mut())
                .map(|(e, cache)| execute_cached(e, input, cache))
                .collect::<Result<Vec<_>>>()?,
            _ => self
                .expressions
                .iter()
                .map(|e| execute(e, input))
                .collect::<Result<Vec<_>>>()?,
        };
        Ok((
            DataChunk::from_columns(columns, input.len()),
            OperatorResult::NeedMoreInput,
        ))
    }
}

/// The state of a [`PhysicalProjection`] on a thread: a cache per expression.
struct ProjectionCaches(Vec<VectorCache>);

/// `LogicalOperatorKind::ColumnSelect`.
#[derive(Debug)]
pub struct PhysicalColumnSelect {
    pub types: Vec<LogicalType>,
    pub positions: Vec<usize>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
}

impl PhysicalOperator for PhysicalColumnSelect {
    fn set_groups_joined(&mut self, groups: &[bool], repeats: u64) {
        let mut below = vec![false; self.children[0].types().len()];
        for (&position, &group) in self.positions.iter().zip(groups) {
            below[position] |= group;
        }
        self.children[0].set_groups_joined(&below, repeats);
    }
    fn name(&self) -> &'static str {
        "COLUMN_SELECT"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn parallel_operator(&self) -> bool {
        true
    }
    fn execute(&self, input: DataChunk) -> Result<DataChunk> {
        let columns = self.positions.iter().map(|&p| input.column(p).clone()).collect();
        Ok(DataChunk::from_columns(columns, input.len()))
    }
}

/// `PhysicalSecureView`: the boundary of a secure view, which passes its rows on as they are. Plans show it in
/// place of the operators inside the view.
#[derive(Debug)]
pub struct PhysicalSecureView {
    pub types: Vec<LogicalType>,
    pub view_name: String,
    pub pushed_filters: Vec<String>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
}

impl PhysicalOperator for PhysicalSecureView {
    fn external_input(&self) -> ExternalInput {
        ExternalInput::Pipelined
    }
    fn name(&self) -> &'static str {
        "SECURE_VIEW"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn parallel_operator(&self) -> bool {
        true
    }
    fn execute(&self, input: DataChunk) -> Result<DataChunk> {
        Ok(input)
    }
}

/// The input column a resolved ORDER BY or DISTINCT expression reads.
fn reference_index(expr: &BoundExpr) -> usize {
    match expr.kind {
        crate::planner::expression::BoundExprKind::Reference(i) => i,
        _ => unreachable!("ORDER BY and DISTINCT targets are columns of their input"),
    }
}

/// Emits the chunks of a collection one by one (the source half of a blocking operator).
pub(super) fn scan_collection(collection: &Mutex<ColumnDataCollection>, state: &mut SourceState) -> Option<DataChunk> {
    let next = state.downcast_mut::<usize>().expect("collection scan state");
    let collection = collection.lock();
    if *next >= collection.chunk_count() {
        return None;
    }
    let chunk = collection.chunk(*next).clone();
    *next += 1;
    Some(chunk)
}

/// `PhysicalOrder`: gathers its input (sink), sorts it, and emits it in order (source).
#[derive(Debug)]
pub struct PhysicalOrder {
    pub types: Vec<LogicalType>,
    pub orders: Vec<(usize, OrderModifiers)>,
    /// `PhysicalTopN`: the limit and the offset of the rows it gives
    pub top: Option<(u64, u64)>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    /// the rows of a Top-N
    data: Mutex<ColumnDataCollection>,
    /// the rows of a sort
    rows: SortRows,
    /// a Top-N's boundary (`TopNHeap`'s boundary value): the sort key of the last row it keeps, once
    /// it has as many rows as it needs, so that rows that sort after it are not kept
    boundary: Mutex<Option<Vec<u8>>>,
    /// the filter of the boundary that the scans below apply (`PhysicalTopN::dynamic_filter`)
    pub dynamic: Option<Arc<super::join_filter::TopNFilter>>,
    /// a Top-N on threads: their boundary, and the rows they kept
    threads: TopNThreads,
}

/// A Top-N sorts what it has when it has twice what it needs, and at least this.
const TOP_N_MIN_BUFFERED_ROWS: u64 = 1 << 12;

/// A Top-N that keeps more rows than this takes them from one thread: each thread keeps as many.
const TOP_N_PARALLEL_ROWS: u64 = 1 << 16;

/// What the threads of a Top-N share. Their rows have the morsel they came from as a column after their own, which is
/// the last of their orders. A thread takes its morsels in order, so that no two rows of different threads tie, and
/// the rows kept are those that one thread would have kept.
#[derive(Debug, Default)]
struct TopNThreads {
    /// the smallest boundary of the threads
    boundary: SleepingMutex<Option<Arc<Vec<u8>>>>,
    /// how often `boundary` changed: a thread looks at it only when it did
    changes: AtomicUsize,
    kept: Mutex<Vec<ColumnDataCollection>>,
}

/// The rows a thread of a Top-N has.
struct LocalTopN {
    data: ColumnDataCollection,
    /// the boundary as the thread last saw it, after so many changes
    boundary: Option<Arc<Vec<u8>>>,
    changes: usize,
}

/// The rows of a collection after the first `offset`, at most `count` of them.
fn rows_of_collection(collection: &ColumnDataCollection, offset: u64, count: u64) -> ColumnDataCollection {
    let mut result = ColumnDataCollection::new(collection.types().to_vec());
    let (mut skip, mut left) = (offset as usize, usize::try_from(count).unwrap_or(usize::MAX));
    for index in 0..collection.chunk_count() {
        let chunk = collection.chunk(index);
        if skip >= chunk.len() {
            skip -= chunk.len();
            continue;
        }
        let take = left.min(chunk.len() - skip);
        if take == 0 {
            break;
        }
        let mut rows = chunk.clone();
        let selected: Vec<u32> = (skip..skip + take).map(|row| row as u32).collect();
        rows.slice(&SelectionVector::from_vec(selected), take);
        result.append(&rows);
        skip = 0;
        left -= take;
    }
    result
}

impl PhysicalOrder {
    pub fn new(orders: Vec<BoundOrderByNode>, top: Option<(u64, u64)>, child: Box<dyn PhysicalOperator>) -> Self {
        let types = child.types().to_vec();
        let orders: Vec<_> = orders.iter().map(|o| (reference_index(&o.expr), o.modifiers)).collect();
        Self {
            rows: SortRows::new(types.clone(), orders.clone()),
            orders,
            top,
            data: Mutex::new(ColumnDataCollection::new(types.clone())),
            boundary: Mutex::default(),
            dynamic: None,
            threads: TopNThreads::default(),
            types,
            children: vec![child],
        }
    }

    /// The orders of a Top-N on threads: its own, then the morsel.
    fn thread_orders(&self) -> Vec<(usize, OrderModifiers)> {
        let mut orders = self.orders.clone();
        orders.push((self.types.len(), OrderModifiers::ASC_NULLS_LAST));
        orders
    }

    /// A Top-N's next rows on a thread: as [`Self::sink`], with a boundary the threads share.
    fn sink_top_n(&self, local: &mut LocalTopN, batch: usize, chunk: &DataChunk) -> Result<()> {
        let (limit, offset) = self.top.expect("a Top-N");
        let keep = limit.saturating_add(offset);
        if keep == 0 {
            return Ok(());
        }
        let orders = self.thread_orders();
        let mut columns = chunk.columns().to_vec();
        // as many rows as the chunk: a constant would be made a vector of a full chunk to compare and to copy
        columns.push(Vector::from_fn::<i64>(LogicalType::BIGINT, chunk.len(), |_| {
            batch as i64
        }));
        let mut rows = DataChunk::from_columns(columns, chunk.len());
        if self.threads.changes.load(Ordering::Acquire) != local.changes {
            let boundary = self.threads.boundary.lock();
            local.boundary = boundary.clone();
            local.changes = self.threads.changes.load(Ordering::Relaxed);
        }
        if let Some(bound) = &local.boundary {
            let columns: Vec<(&Vector, OrderModifiers)> = orders.iter().map(|&(c, m)| (rows.column(c), m)).collect();
            let selected = pintaildb_common::sort_key::rows_sorting_before(&columns, rows.len(), bound)?;
            if selected.is_empty() {
                return Ok(());
            }
            if selected.len() < rows.len() {
                let count = selected.len();
                rows.slice(&SelectionVector::from_vec(selected), count);
            }
        }
        local.data.append(&rows);
        let held = local.data.len() as u64;
        let first_boundary = local.boundary.is_none() && held >= keep;
        if first_boundary || held > self.top_n_buffered_rows(keep) {
            // by the orders of the query alone: a thread takes its morsels in order and the sort keeps ties in the
            // order they came, so the morsel decides nothing more here, and keys without it are shorter
            local.data = rows_of_collection(&sort_collection(&local.data, &self.orders)?, 0, keep);
            if local.data.len() as u64 == keep {
                self.lower_boundary(local, &orders)?;
            }
        }
        Ok(())
    }

    /// The last row a thread keeps is the boundary of all, if it sorts before the one they have.
    fn lower_boundary(&self, local: &mut LocalTopN, orders: &[(usize, OrderModifiers)]) -> Result<()> {
        let last = local.data.chunk(local.data.chunk_count() - 1);
        let mut one = last.clone();
        one.slice(&SelectionVector::from_vec(vec![last.len() as u32 - 1]), 1);
        let columns: Vec<(&Vector, OrderModifiers)> = orders.iter().map(|&(c, m)| (one.column(c), m)).collect();
        let key = create_sort_keys(&columns, 1)?.pop().expect("one row has one key");
        let mut boundary = self.threads.boundary.lock();
        if boundary.as_ref().is_none_or(|bound| key < **bound) {
            *boundary = Some(Arc::new(key));
            self.threads.changes.fetch_add(1, Ordering::Release);
            // under the lock, so that the scans' filter only gets smaller too
            if let (Some(dynamic), Some(&(column, _))) = (&self.dynamic, self.orders.first()) {
                dynamic.set(one.get_value(column, 0));
            }
        }
        local.boundary = boundary.clone();
        local.changes = self.threads.changes.load(Ordering::Relaxed);
        Ok(())
    }

    /// The rows the threads of a Top-N kept, in order, before those a thread sank on its own after them.
    fn take_top_n(&self, data: &mut ColumnDataCollection, keep: u64) -> Result<()> {
        let kept = std::mem::take(&mut *self.threads.kept.lock());
        let mut kept = kept.into_iter().filter(|rows| !rows.is_empty());
        let Some(mut rows) = kept.next() else {
            return Ok(());
        };
        kept.for_each(|others| rows.combine(others));
        let sorted = sort_collection(&rows, &self.thread_orders())?;
        let mut all = ColumnDataCollection::new(self.types.clone());
        for chunk in rows_of_collection(&sorted, 0, keep).chunks() {
            let columns = chunk.columns()[..self.types.len()].to_vec();
            all.append(&DataChunk::from_columns(columns, chunk.len()));
        }
        all.combine(std::mem::replace(data, ColumnDataCollection::new(self.types.clone())));
        *data = all;
        Ok(())
    }

    /// How many rows a Top-N that keeps `keep` holds before it sorts them and lowers its boundary. With scans below
    /// that skip by the boundary (`TopNHeap`, which moves its boundary with each chunk), as soon as it holds twice
    /// what it keeps: once the boundary is near the end, few rows get in, and those few must still move it.
    fn top_n_buffered_rows(&self, keep: u64) -> u64 {
        if self.dynamic.is_some() {
            keep.saturating_mul(2)
        } else {
            keep.saturating_mul(2).max(TOP_N_MIN_BUFFERED_ROWS)
        }
    }

    /// The sort key of each row of `chunk`.
    fn sort_keys(&self, chunk: &DataChunk) -> Result<Vec<Vec<u8>>> {
        let columns: Vec<(&Vector, OrderModifiers)> = self
            .orders
            .iter()
            .map(|&(column, m)| (chunk.column(column), m))
            .collect();
        create_sort_keys(&columns, chunk.len())
    }
}

impl PhysicalOperator for PhysicalOrder {
    fn name(&self) -> &'static str {
        if self.top.is_some() { "TOP_N" } else { "ORDER_BY" }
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let Some((limit, offset)) = self.top else {
            return self.rows.sink(chunk);
        };
        let keep = limit.saturating_add(offset);
        // rows that sort after the boundary never get in: a tie comes after the rows kept, as the
        // sort keeps ties in order
        let mut boundary = self.boundary.lock();
        let mut rows = std::borrow::Cow::Borrowed(chunk);
        if let Some(bound) = boundary.as_ref() {
            let columns: Vec<(&Vector, OrderModifiers)> = self
                .orders
                .iter()
                .map(|&(column, m)| (chunk.column(column), m))
                .collect();
            let selected = pintaildb_common::sort_key::rows_sorting_before(&columns, chunk.len(), bound)?;
            if selected.is_empty() {
                return Ok(());
            }
            if selected.len() < chunk.len() {
                let count = selected.len();
                let mut sliced = chunk.clone();
                sliced.slice(&SelectionVector::from_vec(selected), count);
                rows = std::borrow::Cow::Owned(sliced);
            }
        }
        let mut data = self.data.lock();
        data.append(&rows);
        // what is behind the first rows now never gets back in. The first time it has the rows it keeps it has
        // a boundary, as `TopNHeap` does, for the rows to come and the scans below
        let first_boundary = boundary.is_none() && data.len() as u64 >= keep;
        if keep > 0 && (first_boundary || data.len() as u64 > self.top_n_buffered_rows(keep)) {
            *data = rows_of_collection(&sort_collection(&data, &self.orders)?, 0, keep);
            if data.len() as u64 == keep {
                let last = data.chunk(data.chunk_count() - 1);
                let row = last.len() - 1;
                let mut one = last.clone();
                one.slice(&SelectionVector::from_vec(vec![row as u32]), 1);
                *boundary = self.sort_keys(&one)?.pop();
                // `TopNBoundaryValue::UpdateValue`: the scans get its first sort key
                if let (Some(dynamic), Some(&(column, _))) = (&self.dynamic, self.orders.first()) {
                    dynamic.set(one.get_value(column, 0));
                }
            }
        }
        check_buffered(&data)
    }
    fn finalize(&self) -> Result<()> {
        let Some((limit, offset)) = self.top else {
            return self.rows.finish();
        };
        let mut data = self.data.lock();
        self.take_top_n(&mut data, limit.saturating_add(offset))?;
        // on the workers, the sort uses them all; a query on one thread sorts on its own thread, and so do the few
        // rows of a Top-N, which waking the workers for took longer than sorting them
        let sorted = if super::temporary::current().threads() > 1 && data.len() as u64 > TOP_N_PARALLEL_ROWS {
            super::workers::install(|| sort_collection(&data, &self.orders))?
        } else {
            sort_collection(&data, &self.orders)?
        };
        *data = rows_of_collection(&sorted, offset, limit);
        Ok(())
    }
    /// A sort takes its rows from all threads, and so does a Top-N of few rows.
    fn parallel_sink(&self) -> bool {
        self.top
            .is_none_or(|(limit, offset)| limit.saturating_add(offset) <= TOP_N_PARALLEL_ROWS)
    }
    fn local_sink_state(&self) -> LocalSinkState {
        if self.top.is_none() {
            return Box::new(self.rows.start_thread());
        }
        if let Some(dynamic) = &self.dynamic {
            dynamic.pass_ties();
        }
        let mut types = self.types.clone();
        types.push(LogicalType::BIGINT);
        Box::new(LocalTopN {
            data: ColumnDataCollection::new(types),
            boundary: None,
            changes: 0,
        })
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        if self.top.is_some() {
            return self.sink_top_n(local.downcast_mut().expect("Top-N local state"), batch, chunk);
        }
        let local: &mut LocalRows = local.downcast_mut().expect("sort local state");
        self.rows.sink_on_thread(local, batch, chunk)
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        if self.top.is_some() {
            let local = *local.downcast::<LocalTopN>().expect("Top-N local state");
            self.threads.kept.lock().push(local.data);
            return Ok(());
        }
        self.rows
            .end_thread(*local.downcast::<LocalRows>().expect("sort local state"));
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        if self.top.is_some() {
            Box::new(0usize)
        } else {
            Box::new(SortedScan::default())
        }
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        if self.top.is_some() {
            return Ok(scan_collection(&self.data, state));
        }
        match self.rows.sorted() {
            Some(rows) => {
                let scan: &mut SortedScan = state.downcast_mut().expect("sort scan state");
                Ok(scan.next_chunk(&rows))
            }
            None => self.rows.next_merged(),
        }
    }
    /// The sorted rows, a row group a morsel, in order; if the sort spilled, a part of the merge a morsel.
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        let (rows, morsels) = match self.rows.sorted() {
            Some(rows) => {
                let morsels = rows.len().div_ceil(MORSEL_ROWS);
                (SortOutput::Sorted(rows), morsels)
            }
            None => {
                let merge = self.rows.merged()?;
                let morsels = merge.parts();
                (SortOutput::Merged(merge), morsels)
            }
        };
        (morsels > 1).then(|| (Box::new(rows) as SharedSourceState, morsels))
    }
    fn source_threads(&self, state: &SharedSourceState, threads: usize) -> usize {
        match state.downcast_ref().expect("sorted rows") {
            SortOutput::Sorted(_) => threads,
            SortOutput::Merged(merge) => threads.min(merge.at_once()),
        }
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        let chunks = match state.downcast_ref().expect("sorted rows") {
            SortOutput::Sorted(rows) => {
                let start = index * MORSEL_ROWS;
                rows.gather(start..rows.len().min(start + MORSEL_ROWS))
            }
            SortOutput::Merged(merge) => merge.part(index)?,
        };
        chunks.into_iter().try_for_each(emit)
    }
}

/// What threads read of a sort: its rows in memory, or the merge of its runs.
enum SortOutput {
    Sorted(Arc<SortedRows>),
    Merged(Arc<Merge>),
}

/// `PhysicalLimitPercent`: the first part of its input, once it knows how long that is.
#[derive(Debug)]
pub struct PhysicalLimitPercent {
    /// what its rows take of the memory limit
    pub buffered: Buffered,
    pub types: Vec<LogicalType>,
    pub percent: f64,
    pub offset: u64,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub data: Mutex<ColumnDataCollection>,
}

impl PhysicalOperator for PhysicalLimitPercent {
    fn name(&self) -> &'static str {
        "LIMIT_PERCENT"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        self.buffered.add_chunk(chunk);
        let mut data = self.data.lock();
        data.append(chunk);
        check_buffered(&data)
    }
    fn finalize(&self) -> Result<()> {
        let mut data = self.data.lock();
        let total = data.len() as u64;
        let available = total.saturating_sub(self.offset);
        // `GetDataInternal`: the percentage is of the rows with those of the offset, if any remain
        let count = if available > 0 { available + self.offset } else { 0 };
        let limit = (((count as f64) * self.percent / 100.0) as u64).min(count);
        let mut kept = ColumnDataCollection::new(self.types.clone());
        let mut position = 0u64;
        for chunk in data.chunks() {
            let rows: Vec<u32> = (0..chunk.len() as u64)
                .filter(|row| {
                    let index = position + row;
                    index >= self.offset && index < self.offset + limit
                })
                .map(|row| row as u32)
                .collect();
            position += chunk.len() as u64;
            if !rows.is_empty() {
                let count = rows.len();
                let mut chunk = chunk.clone();
                chunk.slice(&SelectionVector::from_vec(rows), count);
                kept.append(&chunk);
            }
        }
        *data = kept;
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        Ok(scan_collection(&self.data, state))
    }
}

/// `PhysicalReservoirSample` and `PhysicalStreamingSample`. The same seed gives the same sample, but
/// not the one C++ gives: its random engine is not ported. Rows come out in their input order.
#[derive(Debug)]
pub struct PhysicalSample {
    /// what its rows take of the memory limit
    pub buffered: Buffered,
    pub types: Vec<LogicalType>,
    pub options: SampleOptions,
    /// of a SYSTEM sample of rows, the fraction of rows it keeps
    pub rate: f64,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub data: Mutex<ColumnDataCollection>,
}

impl PhysicalSample {
    pub fn new(options: SampleOptions, child: Box<dyn PhysicalOperator>) -> Self {
        let types = child.types().to_vec();
        Self {
            buffered: Buffered::new(MemoryTag::ColumnData),
            options,
            rate: 1.0,
            data: Mutex::new(ColumnDataCollection::new(types.clone())),
            types,
            children: vec![child],
        }
    }
}

/// A SplitMix64 stream.
fn next_random(state: &mut u64) -> u64 {
    *state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = *state;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

impl PhysicalOperator for PhysicalSample {
    fn name(&self) -> &'static str {
        match self.options.method {
            SampleMethod::Reservoir => "RESERVOIR_SAMPLE",
            _ => "STREAMING_SAMPLE",
        }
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        self.buffered.add_chunk(chunk);
        let mut data = self.data.lock();
        data.append(chunk);
        check_buffered(&data)
    }
    fn finalize(&self) -> Result<()> {
        let mut data = self.data.lock();
        let total = data.len();
        let mut random = self.options.seed.unwrap_or_else(|| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_nanos() as u64)
        });
        let size: f64 = self.options.sample_size.parse().unwrap_or(0.0);
        let mut keep = vec![false; total];
        if self.options.method != SampleMethod::Reservoir {
            // `PhysicalStreamingSample`: with the engine of the seed, a die per chunk (SYSTEM) or row
            // (BERNOULLI), or the rows where the running count of the rate steps (SYSTEM of rows)
            let seed = self.options.seed.map_or(-1, |seed| seed as i64);
            let mut engine = super::random_engine::RandomEngine::new(seed);
            let percentage = size / 100.0;
            let mut offset = 0;
            if self.options.method == SampleMethod::System && !self.options.is_percentage {
                let rate = self.rate.clamp(0.0, 1.0);
                let phase = super::random_engine::RandomEngine::new(seed).next_random();
                for (seen, row) in keep.iter_mut().enumerate() {
                    *row = rate >= 1.0
                        || (rate > 0.0
                            && ((seen + 1) as f64 * rate + phase).floor() > (seen as f64 * rate + phase).floor());
                }
            } else {
                for chunk in data.chunks() {
                    let rows = offset..offset + chunk.len();
                    offset += chunk.len();
                    if self.options.method == SampleMethod::System {
                        let kept = engine.next_random() <= percentage;
                        keep[rows].iter_mut().for_each(|row| *row = kept);
                    } else {
                        for row in &mut keep[rows] {
                            *row = engine.next_random() <= percentage;
                        }
                    }
                }
            }
        } else {
            let wanted = if self.options.is_percentage {
                ((total as f64) * size / 100.0).round() as usize
            } else {
                size as usize
            };
            // the first `wanted` of a shuffle
            let mut rows: Vec<usize> = (0..total).collect();
            for i in 0..wanted.min(total) {
                let other = i + (next_random(&mut random) % (total - i) as u64) as usize;
                rows.swap(i, other);
                keep[rows[i]] = true;
            }
        }
        let mut sampled = ColumnDataCollection::new(self.types.clone());
        let mut offset = 0;
        for chunk in data.chunks() {
            let selected: Vec<u32> = (0..chunk.len())
                .filter(|i| keep[offset + i])
                .map(|i| i as u32)
                .collect();
            offset += chunk.len();
            let mut chunk = chunk.clone();
            let count = selected.len();
            chunk.slice(&SelectionVector::from_vec(selected), count);
            sampled.append(&chunk);
        }
        *data = sampled;
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        Ok(scan_collection(&self.data, state))
    }
}

/// `PhysicalStreamingLimit`: skips `offset` rows, then passes `limit` rows on.
#[derive(Debug)]
pub struct PhysicalLimit {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    /// rows still to skip, and rows still to pass (`None`: all)
    pub remaining: Mutex<(u64, Option<u64>)>,
    /// The error of a LIMIT or OFFSET that did not fold, for the first row that reaches it.
    pub failure: Option<Error>,
}

impl PhysicalOperator for PhysicalLimit {
    fn may_stop_early(&self) -> bool {
        true
    }

    fn name(&self) -> &'static str {
        "LIMIT"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn children(&self) -> &[Box<dyn PhysicalOperator>] {
        &self.children
    }
    fn execute(&self, mut input: DataChunk) -> Result<DataChunk> {
        if let Some(failure) = &self.failure
            && !input.is_empty()
        {
            return Err(failure.clone());
        }
        let mut remaining = self.remaining.lock();
        let (offset, limit) = &mut *remaining;
        let len = input.len() as u64;
        let skip = (*offset).min(len);
        *offset -= skip;
        let take = limit.map_or(len - skip, |l| l.min(len - skip));
        if let Some(l) = limit {
            *l -= take;
        }
        if skip > 0 || take < len {
            let sel = SelectionVector::from_vec((skip..skip + take).map(|i| i as u32).collect());
            input.slice(&sel, take as usize);
        }
        Ok(input)
    }
    fn is_finished(&self) -> bool {
        self.remaining.lock().1 == Some(0)
    }
}

/// `PhysicalHashAggregate` as used for DISTINCT: keeps the first row of each distinct value
/// of the targets.
#[derive(Debug)]
pub struct PhysicalDistinct {
    /// what its rows take of the memory limit
    pub buffered: Buffered,
    pub types: Vec<LogicalType>,
    pub targets: Vec<usize>,
    /// DISTINCT ON keeps the first row of each group in this order (`first(x ORDER BY ...)`); without
    /// one, the first row it sees
    pub orders: Vec<(usize, pintaildb_common::sort_key::OrderModifiers)>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub seen: Mutex<RowKeySet>,
    pub data: Mutex<ColumnDataCollection>,
}

impl PhysicalDistinct {
    pub fn new(targets: &[BoundExpr], orders: &[BoundOrderByNode], child: Box<dyn PhysicalOperator>) -> Self {
        let types = child.types().to_vec();
        Self {
            buffered: Buffered::new(MemoryTag::ColumnData),
            targets: targets.iter().map(reference_index).collect(),
            orders: orders.iter().map(|o| (reference_index(&o.expr), o.modifiers)).collect(),
            seen: Mutex::default(),
            data: Mutex::new(ColumnDataCollection::new(types.clone())),
            types,
            children: vec![child],
        }
    }
}

impl PhysicalOperator for PhysicalDistinct {
    fn name(&self) -> &'static str {
        "HASH_GROUP_BY"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        // in an order, the rows are sorted before the first of each group is kept
        if !self.orders.is_empty() {
            self.buffered.add_chunk(chunk);
            let mut data = self.data.lock();
            data.append(chunk);
            return check_buffered(&data);
        }
        let columns: Vec<&Vector> = self.targets.iter().map(|&i| chunk.column(i)).collect();
        let keys = create_row_keys(&columns, chunk.len())?;
        let mut seen = self.seen.lock();
        let new_rows: Vec<u32> = keys
            .into_iter()
            .enumerate()
            .filter_map(|(i, key)| seen.insert(key).then_some(i as u32))
            .collect();
        if !new_rows.is_empty() {
            let mut rows = chunk.clone();
            let count = new_rows.len();
            rows.slice(&SelectionVector::from_vec(new_rows), count);
            self.buffered.add_chunk(&rows);
            let mut data = self.data.lock();
            data.append(&rows);
            check_buffered(&data)?;
        }
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn finalize(&self) -> Result<()> {
        if self.orders.is_empty() {
            return Ok(());
        }
        let mut data = self.data.lock();
        let sorted = sort_collection(&data, &self.orders)?;
        let mut kept = ColumnDataCollection::new(self.types.clone());
        let mut seen = self.seen.lock();
        for chunk in sorted.chunks() {
            let columns: Vec<&Vector> = self.targets.iter().map(|&i| chunk.column(i)).collect();
            let keys = create_row_keys(&columns, chunk.len())?;
            let first: Vec<u32> = keys
                .into_iter()
                .enumerate()
                .filter_map(|(i, key)| seen.insert(key).then_some(i as u32))
                .collect();
            if !first.is_empty() {
                let mut rows = chunk.clone();
                let count = first.len();
                rows.slice(&SelectionVector::from_vec(first), count);
                kept.append(&rows);
            }
        }
        *data = kept;
        Ok(())
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        Ok(scan_collection(&self.data, state))
    }
}

/// `PhysicalHashAggregate` and `PhysicalUngroupedAggregate`: computes aggregates per group
/// (sink) and emits a row per group (source). Groups are found by the sort key of their
/// values, so NULLs group together and equal values compare like the C++ baseline's. Each grouping set
/// aggregates on its own; together they cover the ungrouped case, as one set without groups.
#[derive(Debug)]
pub struct PhysicalAggregate {
    pub types: Vec<LogicalType>,
    pub groups: Vec<BoundExpr>,
    pub aggregates: Vec<BoundAggregate>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    grouping_sets: Vec<GroupingSet>,
    state: Mutex<Vec<AggregateSinkState>>,
    /// the states of threads that are put together by partition when the aggregate finishes
    locals: Mutex<Vec<AggregateSinkState>>,
    /// whether the state of a thread went into `state` (one that spilled), so that `state` has more
    /// than what pipelines on one thread sank
    merged_locals: AtomicBool,
    /// whether a state left its slots, as the limit gave it no more ([`Self::leave_slots`]): those of other threads have
    /// to be groups as well then, to be put together with its, and no state starts with slots any more, such as that of
    /// the rows of a file
    slots_left: AtomicBool,
    /// of an aggregate that goes by the order of its rows ([`Self::merges_in_order`]), the states of the morsels that
    /// are done
    morsels: Mutex<super::morsel_order::MorselRuns<AggregateSinkState>>,
    /// per aggregate, the digest that threads make of its values together ([`Self::makes_digest`])
    digests: Vec<Option<super::ordered_digests::OrderedDigest>>,
    /// the groups of an aggregate whose threads take the rows of a group in order ([`Self::takes_rows_in_order`]), by
    /// partition of [`SpillTarget::partition_of_hash`]
    ordered: Option<OrderedPartitions<OrderedGroups>>,
    /// the columns of the input that it reads: only those of the rows for `ordered` are kept, as a scan of files gives
    /// more ([`Self::narrow`])
    ordered_columns: Vec<usize>,
    output: Mutex<Vec<DataChunk>>,
    /// where rows go past the memory limit, for an aggregate that can spill
    spill: Option<AggregateSpill>,
    /// `PhysicalPerfectHashAggregate`, which C++ plans for groups of small integer ranges: their ranges, by which
    /// the tables of groups find most rows' groups at once ([`GroupTable::enable_direct`])
    pub perfect_hash: Option<Vec<PerfectHashGroup>>,
    /// the range of the one group column of a hash aggregate, when the statistics have it and it is not too large:
    /// threads that find its values to be most of the range keep their states by slot ([`Self::starts_dense`])
    pub dense: Option<Vec<PerfectHashGroup>>,
    /// the most rows a hash aggregate with such a range can get, if that is known ([`Self::slots_are_many`])
    pub most_rows: Option<u64>,
    /// whether the groups of a perfect hash aggregate go to states by slot ([`Self::slot_ranges`]): `SLOTS_UNDECIDED`
    /// until the first chunk a thread sinks says, then the same for every thread, as states by slot and tables of
    /// groups don't go together
    slot_choice: std::sync::atomic::AtomicU8,
    /// the groups of threads that found them to be many ([`Self::start_shared`])
    shared: Mutex<Option<Arc<SharedGroups>>>,
    /// whether the first thread to ask for those found that the rows to come are not for them ([`SHARED_ROWS_EACH`],
    /// [`OWN_GROUPS_PART`])
    own_tables: std::sync::atomic::AtomicBool,
    /// `PhysicalPartitionedAggregate`, which C++ plans when every file of the scan below holds one value of the groups
    /// (hive partitions): each chunk the scan gives is of one group
    pub partitioned: bool,
}

/// [`PhysicalAggregate::slot_choice`]: not yet known, states by slot, tables of groups.
const SLOTS_UNDECIDED: u8 = 0;
const SLOTS_CHOSEN: u8 = 1;
const SLOTS_NOT_CHOSEN: u8 = 2;

/// A perfect hash aggregate of several group columns whose first chunk has rows of at most this many slots keeps its
/// groups in tables, not by slot: rows of so few groups add up in a group's state each after the one before, where the
/// tables give them as bytes and the aggregates add each group's values apart (`ClusteredRows`, `DIRECT_GROUPS`).
/// TPC-H Q1, of 4 groups in some hundreds of slots, took twice as long by slot. One group column keeps its slots: it
/// adds every aggregate's values in one pass ([`PhysicalAggregate::sink_slots_at_once`]), twice as fast as tables for
/// 4 or 16 groups.
const FEW_SLOT_GROUPS: usize = 16;

/// From how many groups the states of threads are put together by partition, on threads.
const PARTITIONED_MERGE_GROUPS: usize = 10_000;

/// How many groups the table of a thread's state holds before they go to their partitions and the table starts
/// again, so that the table rows look up stays in the caches (`RadixHTConfig::SinkCapacity`); the merge puts
/// together what partitions got. A chunk short of a power of two, so that the chunk that fills the table doesn't
/// double its entries first.
const SINK_GROUPS: usize = (1 << 16) - STANDARD_VECTOR_SIZE;

/// Up to how many threads a thread's table never grows past [`SINK_GROUPS`] (`GROW_STRATEGY_THREAD_THRESHOLD`).
const GROW_STRATEGY_THREAD_THRESHOLD: usize = 2;

/// A thread's table grows when the bytes of groups it gave its partitions more than once are this many times what its
/// entries would take grown (`RadixHTAdaptivity::GROWTH_DUPLICATE_BYTES_FACTOR`).
const GROWTH_DUPLICATE_BYTES_FACTOR: usize = 4;

/// How many rows a thread's table takes before its lookups may be skipped, and then before they are tried again
/// (`RadixHTAdaptivity::LOOKUP_SAMPLE_SIZE`).
const LOOKUP_SAMPLE_ROWS: usize = 1 << 20;

/// A thread's table that put together fewer than this part of the rows of a fill takes the rows of the next ones
/// as groups without looking them up (`RadixHTAdaptivity::MINIMUM_SMALL_TABLE_REDUCTION`).
const MINIMUM_SMALL_TABLE_REDUCTION: f64 = 0.05;

/// A thread whose one group column has a known range keeps its states by slot of the range, rather than look its groups
/// up, once it has seen at least this part of the range ([`PhysicalAggregate::starts_dense`]): a table of those groups
/// takes as much memory as the slots.
const DENSE_GROUPS_PART: usize = 8;

/// The group of a combination of dictionary entries that is about to be looked up
/// ([`PhysicalAggregate::add_dictionary_groups`]).
const NEW_DICTIONARY_GROUP: u32 = u32::MAX - 1;

/// How many groups, as a thread's first full table lets expect, are too many for a table on each thread, so that they
/// go to tables the threads share ([`PhysicalAggregate::start_shared`]): more than the caches have room for.
const SHARED_GROUPS_FROM: f64 = 160_000.0;

/// [`SHARED_GROUPS_FROM`] for groups of texts: not many more than fill a thread's table, as each row's text is compared
/// with that of its group, which is anywhere in memory.
const SHARED_TEXTS_FROM: f64 = 85_000.0;

/// Each group that is in a thread's own table when the threads start to share tables is added to the shared ones, by every
/// thread that has it, which costs several times what a row does: they start before that table is full where it is clear
/// by then that they are to, as [`SHARED_SURE`] tells, or as one group has nearly all rows, so that a thread has few of
/// others.
///
/// When a thread asks before its table is full whether it is clear that the threads are to share tables: from which part
/// of a full table on, as one over the first number, and how many of its rows were of groups it had then, at least, for
/// their number to tell how many groups there are. That of 32 is off by a sixth or so, where there are up to about a
/// million groups; that of 7 by up to a half, up to some 20 million, which is enough to tell them from more than tables
/// are for. Rows of which none was of a group the thread had don't tell anything: the groups may come in turn.
const SHARED_SURE: [(usize, usize); 2] = [(8, 32), (4, 7)];

/// At which parts of a full table, as one over these, a thread notes how many rows its groups took, to see later whether
/// they let expect as many groups as before ([`groups_are_steady`]).
const SAMPLED_AT: [usize; 4] = [16, 8, 4, 2];

/// How many times as many groups as before a thread may expect, besides what chance makes of it, for them to be spread
/// evenly ([`groups_are_steady`]): with a table twice as full it was 0.9 to 1.1 times as many where they are, and 1.5 to
/// 2 times where a few come often and new ones all the time, as in logs.
const STEADY_GROWTH: f64 = 1.25;

/// With up to how many aggregates threads keep their own tables where groups aren't spread evenly ([`groups_are_steady`]).
/// The shared tables have all values of a group in one row, and a thread's own a list for each aggregate, which takes the
/// longer the more there are: with four, 20 million rows of such texts took 1.3 times as long on 8 ARM cores as with
/// shared tables, and 0.9 times on 16 x86 threads; with one, no longer on either.
const UNSTEADY_AGGREGATES: usize = 2;

/// How many bytes of states by slot, those of all threads together, for each row are too many
/// ([`PhysicalAggregate::slots_are_many`]). With a million groups of a sum of DOUBLEs, 40 bytes each, threads that share
/// tables took 0.5 to 0.8 times as long from 8 bytes a row on, and up to 1.2 times below 2.
const MANY_SLOT_BYTES: usize = 8;

/// How many times the groups a thread's first full table has are expected at most where one group has many of the rows.
const GROUPS_BESIDE_DOMINANT: usize = 16;

/// How many full tables of groups that may be, at most, however few the thread's table has when it asks
/// ([`SHARED_SURE`]): enough for the threads to share tables ([`SHARED_GROUPS_FROM`]).
const TABLES_BESIDE_DOMINANT: usize = 4;

/// The part of the rows that one group has from which on the groups stay in a table of each thread, unless the shared
/// tables tell its rows at one look ([`super::shared_groups::tells_dominant`]).
const MOST_OF_ONE_GROUP: f64 = 0.7;

/// From how many groups on the rows of a partition wait for the end in shared tables ([`SharedGroups::new`]): hardly any
/// of a thread's rows are of the same group, and tables of them all would take more memory than the rows do.
const SHARED_GROUPS_TO: f64 = 64_000_000.0;

/// They wait too where the rows there are to come have at least this part as many groups. With 20M rows of 1M to 30M groups,
/// waiting took 0.5 to 0.8 times as long from 4M groups on, and with fewer up to 1.4 times the memory for less gain.
const LATER_GROUPS_PART: f64 = 0.18;

/// [`LATER_GROUPS_PART`] for groups of texts, which rows take more memory with while they wait: four rows a group took half
/// as much again as their tables.
const LATER_TEXTS_PART: f64 = 0.3;

/// With fewer rows for each thread, and more than [`OWN_GROUPS_PART`] as many groups as rows, the threads keep to their own
/// tables: 1M rows of 50M possible groups took 15 ms so on 16 threads, and 33 ms with tables they share.
const SHARED_ROWS_EACH: f64 = 200_000.0;

/// With more than this part as many groups as rows, so that hardly a row is of a group that came before, tables of each thread
/// do as well as shared ones or better: for few rows, and for texts, which take long to hand over. 1M to 3M texts of 50M took up
/// to 1.5 times as long with shared tables on 2 and 4 threads; of 12M, 2.5M to 5M took up to 1.4 times as long without.
const OWN_GROUPS_PART: f64 = 0.94;

/// How many slots of a range the threads of the merge put together at once ([`PhysicalAggregate::merge_dense`]).
const DENSE_MERGE_SLOTS: usize = 1 << 15;

/// How far the count of a [`HyperLogLog`] of [`crate::function::hyperloglog::PRECISION`] may be under the truth.
const SEEN_GROUPS_ERROR_RATE: f64 = 1.04 / 32.0;

/// Past how many groups a thread's table that may flush gives its state lists room for all it holds before it goes
/// out (`AggregateSinkState::sink_groups`) at once, rather than growing them by doubling: the first where that room is
/// a small part of the memory the thread may have ([`SIZED_LIST_PART`]), else the second. A table with more than a
/// chunk of groups mostly fills up, and few states are copied then: from 8192 groups on, TPC-DS Q78 took 4% more cycles.
const SIZED_LIST_FROM: [usize; 2] = [STANDARD_VECTOR_SIZE, 8192];

/// The part of a thread's share of the memory limit that the room of its state lists may take for them to have it
/// early ([`SIZED_LIST_FROM`]). The room counts against the limit whether it is used or not: without this, 6321 groups
/// spilled on 8 threads at 60 MB and took 1.5 times as long.
const SIZED_LIST_PART: usize = 8;

/// About how many groups of the shared tables a thread splits into merge partitions at once
/// ([`PhysicalAggregate::split_shared`]): a thousand for each of 64, so that few small pieces are made.
const SPLIT_SHARED_GROUPS: usize = 1 << 16;

/// How many partitions the groups of a thread's table go into when they leave it, a power of two: many, so that
/// a partition's table in the merge stays small enough for the caches and threads that are slower (efficiency cores)
/// take fewer of them, as C++ grows its radix bits up to `MAXIMUM_FINAL_SINK_RADIX_BITS` as partitions fill.
/// Partitions with few groups are put together in one table ([`MIN_MERGE_TASK_GROUPS`]).
///
/// A table that `fills again` ([`SINK_GROUPS`]) has more of them: up to 256, which made ClickBench Q18 (24 million
/// groups, 16 threads, about 100 fills a table) about 10% faster than 64; tables that fill once, of an aggregate of
/// some 100,000 groups, in that many pieces took a tenth longer (TPC-H Q13). Partition `p` of the many is of
/// partition `p % few` of the few, as both take the low bits of the same half of the hash ([`partition_of_hash`]),
/// so threads may differ ([`PhysicalAggregate::merge_parts`]).
fn merge_partitions(fills_again: bool) -> usize {
    let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
    let few = (threads * 2).next_power_of_two().max(64);
    match fills_again {
        true => (threads * 16).next_power_of_two().clamp(few, few.max(256)),
        false => few,
    }
}

/// The fewest groups a thread of the merge puts together at once: adjacent partitions with fewer go to one table,
/// so that a small aggregate doesn't make a table per partition.
const MIN_MERGE_TASK_GROUPS: usize = 8192;

/// How many partitions the rows of an aggregate past the memory limit go into.
const AGGREGATE_PARTITIONS: usize = 64;

/// States of fewer bytes, or of a thread's share of half the memory limit, are kept rather than written to the files of so
/// many partitions ([`PhysicalAggregate::spill_states`]) while the limit has room for them.
const MIN_SPILLED_STATES: usize = 4 << 20;

/// The most bytes the state of a thread takes of the memory limit before it needs them.
const RESERVE_AHEAD: usize = 1 << 20;

/// How many times a partition that is still too large is partitioned again.
const MAX_AGGREGATE_SPILL_LEVEL: u32 = 3;

/// What an aggregate past the memory limit spills: the input rows of the groups that it does not
/// hold, by the hash of their group, into a file per partition. Each partition is aggregated on its
/// own once the groups in memory are out (`RadixPartitionedHashTable` with external partitions).
/// A group is either in memory or in a partition when one thread aggregates, so its rows stay in
/// order; threads can each have a group, and then those in memory join their partition.
#[derive(Debug)]
struct AggregateSpill {
    /// how many groups of the shared tables threads split into pieces, and how many threads stopped as they got no room
    #[cfg(test)]
    split: (AtomicUsize, AtomicUsize),
    target: SpillTarget,
    /// whether threads sank, so that groups in memory may also be in a partition
    threads: AtomicBool,
    /// whether any rows spilled
    spilled: AtomicBool,
    /// what states took of the memory limit
    reserved: AtomicUsize,
    /// what the groups may hold of the limit, among the operators that run at once
    memory: temporary::OperatorMemory,
    /// the partitions to aggregate, with the groups in memory that belong to them
    pending: Mutex<Vec<PendingPartition>>,
}

/// The partition files of one level of spilling.
#[derive(Debug)]
struct SpillTarget {
    level: u32,
    files: PartitionedSpill,
    /// in place of rows, by partition the states of its groups each time there was no room for more
    /// ([`PhysicalAggregate::spill_states`]), a lock each as threads write theirs at once; none until the first
    states: Vec<Mutex<Option<SpillFile>>>,
    /// whether any states were written
    wrote_states: AtomicBool,
}

impl SpillTarget {
    fn new(level: u32) -> Self {
        Self {
            level,
            files: PartitionedSpill::new(AGGREGATE_PARTITIONS, MemoryTag::HashTable),
            states: (0..AGGREGATE_PARTITIONS).map(|_| Mutex::default()).collect(),
            wrote_states: AtomicBool::new(false),
        }
    }

    fn partition(&self, key: &RowKey) -> usize {
        use std::hash::{Hash, Hasher};
        let mut hasher = pintaildb_common::sort_key::KeyHasher::default();
        self.level.hash(&mut hasher);
        key.hash(&mut hasher);
        (hasher.finish() >> 32) as usize % AGGREGATE_PARTITIONS
    }

    /// [`Self::partition`] of a group by its hash in a [`GroupTable`], for an aggregate whose groups are in tables. At
    /// the first level, the bits that pick its merge partition ([`PhysicalAggregate::partition_table`]), of which
    /// there are a multiple of these: every piece a thread's table went into is then of one partition here
    /// ([`PhysicalAggregate::finish_spilled_threads`]). Below, the hash mixed with the level, for other bits.
    fn partition_of_hash(&self, hash: u64) -> usize {
        if self.level == 0 {
            return (hash >> 32) as usize % AGGREGATE_PARTITIONS;
        }
        let mixed = pintaildb_common::hash::murmur64(hash ^ u64::from(self.level).wrapping_mul(0x9E37_79B9_7F4A_7C15));
        (mixed >> 32) as usize % AGGREGATE_PARTITIONS
    }

    fn write(&self, partition: usize, chunk: &DataChunk) -> Result<()> {
        self.files.write(partition, chunk)
    }

    /// The files that rows, or states, went to, by partition.
    fn take(&self) -> Result<Vec<Option<SpillFile>>> {
        if self.wrote_states.swap(false, Ordering::AcqRel) {
            return Ok(self.states.iter().map(|file| file.lock().take()).collect());
        }
        self.files.take()
    }

    fn has_states(&self) -> bool {
        self.wrote_states.load(Ordering::Acquire)
    }

    /// Writes `chunk`, of states, to `partition`.
    fn write_states(&self, partition: usize, chunk: &DataChunk) -> Result<()> {
        let mut file = self.states[partition].lock();
        self.wrote_states.store(true, Ordering::Release);
        match &mut *file {
            Some(file) => file.write(chunk),
            file => file
                .insert(temporary::current().spill_file(MemoryTag::HashTable)?)
                .write(chunk),
        }
    }

    /// The file of `partition` waits for more, or to be read: it holds no file descriptor meanwhile.
    fn park_states(&self, partition: usize) -> Result<()> {
        match &mut *self.states[partition].lock() {
            Some(file) => file.park(),
            None => Ok(()),
        }
    }
}

/// What threads read of an aggregate that spilled ([`PhysicalOperator::parallel_source`]): the chunks of the groups it
/// put out, then the partitions to aggregate, each taken by the thread whose morsel it is.
struct SpilledOutput {
    output: Vec<Mutex<Option<DataChunk>>>,
    pending: Vec<Mutex<Option<PendingPartition>>>,
}

/// A partition of spilled rows still to aggregate.
#[derive(Debug)]
struct PendingPartition {
    /// none only of [`OrderedGroups`], where no group of the partition had come when the states spilled
    file: Option<SpillFile>,
    /// of [`OrderedGroups`] that spilled, the rows after those of the states in `file`
    rows: Option<SpillFile>,
    level: u32,
    /// the groups in memory of this partition
    groups: Option<AggregateSinkState>,
    /// groups of threads' tables of this partition, in the pieces they went into, and what they hold of the limit:
    /// they join the partition's groups when it is aggregated, not all partitions' at once
    pieces: Vec<PartData>,
    pieces_bytes: usize,
}

/// A grouping set of a [`PhysicalAggregate`] (`HashAggregateGroupingData`).
#[derive(Debug)]
struct GroupingSet {
    /// the groups of the set; the others are NULL in its rows
    groups: Vec<usize>,
    /// the result of each GROUPING call in the rows of this set
    grouping_values: Vec<i64>,
}

impl GroupingSet {
    fn new(groups: Vec<usize>, grouping_functions: &[Vec<usize>]) -> Self {
        // `RadixPartitionedHashTable::SetGroupingValues`: a call has a bit per argument, the
        // first argument highest, set when the set does not group on it
        let grouping_values = grouping_functions
            .iter()
            .map(|function| {
                function
                    .iter()
                    .fold(0, |value, group| value << 1 | i64::from(!groups.contains(group)))
            })
            .collect();
        Self {
            groups,
            grouping_values,
        }
    }
}

/// What the results of states get that take many values: the query's threads, and room within its memory limit.
struct FinishHelp;

impl crate::function::ranks::Help for FinishHelp {
    fn run(&self, parts: usize, task: &crate::function::ranks::Task) -> Result<()> {
        let threads = super::temporary::current().threads();
        super::workers::parts(threads, parts, task).map(|_| ())
    }

    fn room(&self, bytes: usize) -> Result<crate::function::ranks::Room> {
        let mut held = super::temporary::current().held(MemoryTag::HashTable);
        held.set(bytes, || super::temporary::block_error(bytes))?;
        Ok(Box::new(held))
    }

    fn threads(&self) -> usize {
        super::temporary::current().threads()
    }
}

/// The groups of a grouping set so far and their aggregate states.
#[derive(Debug)]
struct AggregateSinkState {
    group_ids: RowKeyMap<usize>,
    /// for a state split off another to be merged: the keys of its groups in their order, in
    /// place of `group_ids`, which nothing looks anything up in
    ordered_keys: Vec<RowKey>,
    group_values: ColumnDataCollection,
    group_count: usize,
    /// per aggregate, the states of the groups
    states: Vec<StateList>,
    /// per aggregate, per group, the values a DISTINCT aggregate has seen
    distinct_seen: Vec<HashSet<(usize, Vec<u8>)>>,
    /// per aggregate with ORDER BY, its rows, which it sees once they can be put in order
    ordered: Vec<HeldRows>,
    /// what of `bytes` is for rows that wait to be folded
    folding: FoldingRows,
    /// what of `bytes` is for states that keep a row per value ([`PhysicalAggregate::recount_condensed`])
    condensed: CondensedRows,
    /// whether an aggregate is user-defined, whose states may say what they take: looked up once, not for each chunk
    user_defined: bool,
    /// what a new state of the user-defined aggregates that say what theirs take was seen to take at most
    /// ([`PhysicalAggregate::rows_at_once`]); `None` before their first rows
    user_state_bytes: Option<usize>,
    /// roughly what the groups and states hold, and what of that the memory limit gave them
    bytes: usize,
    reserved: usize,
    /// whether the memory limit gave no more, so that the rows of new groups spill
    full: bool,
    /// the groups and their values, in place of `group_ids` and `group_values`, for an aggregate that has its
    /// groups in tables (`PhysicalAggregate::spills_by_hash`): every state of it has one or no group
    table: Option<GroupTable>,
    /// what the table took when `bytes` last counted it
    table_bytes: usize,
    /// for a thread's state, whether its table goes into `parts` when it has `sink_groups` groups
    may_flush: bool,
    /// how many groups a thread's table holds before they go to `parts`: [`SINK_GROUPS`], more once groups come back
    /// after they left it ([`PhysicalAggregate::grown_sink_groups`])
    sink_groups: usize,
    /// for a thread's state, the hashes of the groups its table gave `parts`, counted roughly
    /// (`AggregateHTAdaptivityState::hll`): how many of those were the same group
    seen_groups: Option<Box<crate::function::hyperloglog::HyperLogLog>>,
    /// for a thread's state, the rows its table took (`AggregateHTAdaptivityState::sink_count`), and how many of
    /// those since it last went into `parts`
    sink_rows: usize,
    cycle_rows: usize,
    /// for a thread's state whose table put together few of its rows: `sink_rows` when it began to take rows as
    /// groups without looking them up, which the merge puts together ([`GroupTable::append_unlooked`])
    lookups_skipped_at: Option<usize>,
    /// whether `parts` may have a group more than once, which the merge then has to find
    unlooked: bool,
    /// by partition of their hash, the groups of tables that went out, with their states
    /// (`PartitionedTupleData` of `RadixPartitionedHashTable`): empty, or one per merge partition
    parts: Vec<Vec<PartData>>,
    /// the groups of tables that went out in the order of their value, with their states: not in partitions,
    /// as runs of several threads that share no group need no lookup to be put together
    runs: Vec<OrderedRun>,
    /// how many groups `parts` and `runs` have, some of them the same group
    part_groups: usize,
    /// how many times the table went into `parts`: after once, each group is in them once
    flushes: usize,
    /// the ids of the dictionaries the groups of a chunk were last found by, and the group of each combination of
    /// their entries, `u32::MAX` for one not seen yet ([`PhysicalAggregate::find_dictionary_groups`]): the chunks of a
    /// row group share its dictionaries, whose groups are then found once, not for every chunk
    dictionary_groups: Option<(Vec<u64>, Vec<u32>)>,
    /// for a perfect hash aggregate of few slots ([`PhysicalAggregate::slot_ranges`]): its states are by slot, one
    /// for every value the ranges allow; `group_values` and the other ways of finding groups stay empty until the
    /// aggregate finishes
    slots: Option<SlotState>,
    /// for a thread's state, the tables its rows go to with those of the other threads, and the rows on their way
    /// there ([`PhysicalAggregate::sink_shared`]): the state itself has the groups of the others, if any
    shared: Option<(Arc<SharedGroups>, Box<SharedRows>)>,
    /// for a thread's state, the rows of the stored dictionary it reads now, by entry ([`PhysicalAggregate::sink_entries`])
    entries: Option<Box<EntryStates>>,
    /// whether those turned out not to be worth it
    entries_off: bool,
    /// how many times it was asked if its groups go to the shared tables before its own is full ([`SHARED_SURE`])
    asked_early: usize,
    /// how many groups its table had at each of [`SAMPLED_AT`], and after how many rows
    sampled: Vec<(usize, usize)>,
    /// what the thread knows of how much input is left
    morsels: Option<Morsels>,
    /// of a thread, what the values of the morsel take that it collects for each digest ([`PhysicalAggregate::digests`])
    collected: Vec<super::ordered_digests::Collected>,
}

/// From how many bytes per group on the states of [`OrderedGroups`] are written each time there is no more room, rather
/// than once with the rows after them.
const REWRITTEN_STATE_BYTES: usize = 1024;

/// About what the rows of a thread take that it has split for [`OrderedGroups`], or that wait for the partitions.
const SPLIT_ROWS_BYTES: usize = 8 << 20;

/// What the states of [`OrderedGroups`] leave of the memory limit at least, unless that is more than half of it: also
/// for what the scan and few threads take.
const LEFT_BY_STATES: usize = 64 << 20;

/// The groups of a partition whose states take their rows in order ([`PhysicalAggregate::takes_rows_in_order`]).
#[derive(Debug, Default)]
struct OrderedGroups {
    /// none before the first row
    state: Option<Box<AggregateSinkState>>,
    /// whether the states went to a file, for good: the rows from then on go to files as they are, to be added to them
    /// when they are read. States that began anew would have to be combined, which is not the same for a digest.
    spilled: bool,
    /// whether states of its groups are in a file that those of `state` are to be combined with, behind them
    /// ([`PhysicalAggregate::combines_exactly`])
    written: bool,
}

/// The states of the rows a thread read so far with one stored dictionary, which go to the groups once it reads another.
#[derive(Debug)]
struct EntryStates {
    /// the dictionary, and the cache that tells it from others
    values: Vector,
    cache: Arc<pintaildb_common::vector::DictionaryHashes>,
    /// the states by entry
    states: SlotRows,
    rows: usize,
}

/// How many entries a dictionary has whose rows add up by entry first ([`PhysicalAggregate::sink_entries`]): of fewer,
/// the groups of a chunk's rows are bytes, which have faster ways, and of more, the states are too large for the caches,
/// and most entries have few rows.
const ENTRY_STATES: std::ops::RangeInclusive<usize> = 257..=4 * STANDARD_VECTOR_SIZE;

/// The rows by slot of a perfect hash aggregate whose states are by slot.
#[derive(Debug)]
struct SlotState {
    /// by slot, the rows that had it (`group_is_set` of `PerfectAggregateHashTable`, as a count)
    rows: Vec<u64>,
    /// per aggregate whose values went in without being counted ([`AggregateFunction::add_uncounted`]): `rows` when
    /// that began, so that its counts lack `rows` less these
    behind: Vec<Option<Vec<u64>>>,
    /// the slot of each row of the chunk being added ([`PhysicalAggregate::sink_slots_at_once`]): kept from chunk to
    /// chunk, so that it is written over and never cleared
    ids: Vec<u32>,
    /// the states of all aggregates side by side, where they can be kept so, in place of their lists and of `rows`
    /// ([`PhysicalAggregate::start_dense`])
    side: Option<SlotRows>,
}

/// An aggregate as [`SlotRows`] takes it. Those of the same column are given the same values, but where one has a
/// `FILTER`.
fn slot_aggregate(aggregate: &BoundAggregate) -> SlotAggregate<'_> {
    let argument = aggregate.children.first();
    let column = argument.and_then(|argument| match argument.kind {
        BoundExprKind::Reference(column) if aggregate.filter.is_none() => Some(column),
        _ => None,
    });
    (
        &aggregate.function,
        argument.map(|argument| &argument.return_type),
        column,
    )
}

/// How many groups there are, if those of `rows` rows, of which there are `groups`, are any of them with the same
/// chance: the number for which as many rows have that many groups, `n * (1 - e^(-rows / n))`.
fn expected_groups(groups: usize, rows: usize) -> f64 {
    let (groups, rows) = (groups as f64, rows as f64);
    if groups >= rows {
        return f64::INFINITY;
    }
    // it is at least `groups`, and what it gives grows with it
    let (mut low, mut high) = (groups, groups * 2.0);
    let of = |n: f64| -n * (-rows / n).exp_m1();
    while of(high) < groups && high < 1e15 {
        (low, high) = (high, high * 2.0);
    }
    for _ in 0..20 {
        let middle = (low + high) / 2.0;
        match of(middle) < groups {
            true => low = middle,
            false => high = middle,
        }
    }
    high
}

/// Whether a thread's groups are spread evenly, as [`expected_groups`] takes them to be: it then expects about as many
/// with what it has `now`, groups and rows, as it did `before`. Where a few come often and new ones all the time, it expects
/// more each time, and never enough. Of a chunk of `count` rows, groups with many rows had the part `heavy`, which says
/// nothing of the others.
fn groups_are_steady(before: (usize, usize), now: (usize, usize), heavy: f64, count: usize) -> bool {
    let others = |(groups, rows): (usize, usize)| ((rows as f64 * (1.0 - heavy)) as usize).max(groups + 1);
    let expected = |sample: (usize, usize)| expected_groups(sample.0, others(sample));
    // the rows of groups there were, few of which tell little, and how far their number may be off by chance
    let again = (others(before) - before.0) as f64;
    let of_heavy = before.1 as f64 * (heavy * (1.0 - heavy) / count.max(1) as f64).sqrt();
    let unsure = 3.0 * (again.sqrt() + 1.0 + of_heavy) / again;
    expected(now) <= expected(before) * (STEADY_GROWTH + unsure)
}

/// How many of `groups` groups, any of them with the same chance, `rows` rows have ([`expected_groups`] the other way round).
pub(super) fn groups_of_rows(groups: f64, rows: f64) -> f64 {
    match groups.is_finite() {
        true => -groups * (-rows / groups).exp_m1(),
        false => rows,
    }
}

/// The groups in `slots` of `table`, whose key columns are of `types` and whose long texts are `texts`.
fn keys_chunk(table: &KeyTable, texts: &SharedStrs, types: &[LogicalType], slots: &[u32]) -> DataChunk {
    let columns = types.iter().enumerate();
    let columns = columns
        .map(|(column, ty)| table.key_column(column, ty, slots, texts))
        .collect();
    DataChunk::from_columns(columns, slots.len())
}

/// The slots of the first `count` values of `column`, by `range`, into `ids`; false for a column that isn't flat, has
/// NULLs, isn't of integers of up to 64 bits or has a value outside the range, which are for the general way.
fn slot_ids(range: &PerfectHashGroup, column: &Vector, count: usize, ids: &mut [u32]) -> bool {
    let Some(before) = i64::try_from(range.min).ok().and_then(|min| min.checked_sub(1)) else {
        return false;
    };
    if column.vector_type() != pintaildb_common::vector::VectorType::Flat
        || column.validity().count_valid(count) != count
    {
        return false;
    }
    // values `min` to `min + slots - 2` have slots 1 to `slots - 1`
    let last = (1u64 << range.bits) - 1;
    let mut outside = false;
    macro_rules! ids {
        ($t:ty) => {{
            for (id, &value) in ids.iter_mut().zip(&column.data::<$t>()[..count]) {
                let slot = (value as i64).wrapping_sub(before) as u64;
                outside |= slot.wrapping_sub(1) >= last;
                *id = slot as u32;
            }
        }};
    }
    use pintaildb_common::types::PhysicalType;
    match column.logical_type().physical_type() {
        PhysicalType::Int8 => ids!(i8),
        PhysicalType::Int16 => ids!(i16),
        PhysicalType::Int32 => ids!(i32),
        PhysicalType::Int64 => ids!(i64),
        PhysicalType::UInt8 => ids!(u8),
        PhysicalType::UInt16 => ids!(u16),
        PhysicalType::UInt32 => ids!(u32),
        _ => return false,
    }
    !outside
}

impl SlotState {
    /// Puts states side by side into the lists of `states`, for what isn't done with them where they are.
    fn leave_side(&mut self, states: &mut [StateList]) {
        let Some(side) = self.side.take() else {
            return;
        };
        let slots: Vec<u32> = (0..side.slots() as u32).collect();
        for (states, list) in states.iter_mut().zip(side.lists(&slots)) {
            *states = list;
        }
        // (no aggregate lags behind the rows, which only tell the slots that had one from now on)
        self.rows = slots
            .iter()
            .map(|&slot| u64::from(side.has_rows(slot as usize)))
            .collect();
    }

    /// What aggregate `i` didn't count into `states`, but for the rows `current`, which it is about to count.
    fn settle(&mut self, i: usize, current: &[usize], states: &mut StateList) -> Result<()> {
        let Some(mut lag) = self.behind[i].take() else {
            return Ok(());
        };
        for (lag, &rows) in lag.iter_mut().zip(&self.rows) {
            *lag = rows - *lag;
        }
        for &id in current {
            lag[id] -= 1;
        }
        states.add_counts(&lag)
    }

    /// [`Self::settle`] of every aggregate, whose counts are then as they should be.
    fn settle_all(&mut self, states: &mut [StateList]) -> Result<()> {
        for (i, states) in states.iter_mut().enumerate() {
            self.settle(i, &[], states)?;
        }
        Ok(())
    }
}

/// An empty list for the states of `aggregate` ([`StateList::for_function`]).
fn state_list(aggregate: &BoundAggregate) -> StateList {
    let argument = aggregate.children.first().map(|child| &child.return_type);
    StateList::for_function(&aggregate.function, argument, &aggregate.return_type, 0)
}

impl AggregateSinkState {
    fn new(group_types: Vec<LogicalType>, aggregates: &[BoundAggregate]) -> Self {
        // a set without groups has its one group from the start, so it has a row for no input
        let group_count = usize::from(group_types.is_empty());
        let grouped = !group_types.is_empty();
        Self {
            group_ids: RowKeyMap::default(),
            ordered_keys: Vec::new(),
            group_values: ColumnDataCollection::new(group_types),
            group_count,
            // a set without groups keeps its one state as it is, which takes all of a vector at once
            states: aggregates
                .iter()
                .map(|a| match group_count {
                    0 => state_list(a),
                    _ => StateList::States(vec![a.function.kind.initial_state(); group_count]),
                })
                .collect(),
            distinct_seen: vec![HashSet::new(); aggregates.len()],
            ordered: aggregates.iter().map(|_| HeldRows::new(grouped)).collect(),
            folding: FoldingRows::default(),
            condensed: CondensedRows::default(),
            user_defined: aggregates.iter().any(|a| a.function.user.is_some()),
            user_state_bytes: None,
            bytes: 0,
            reserved: 0,
            full: false,
            table: None,
            table_bytes: 0,
            may_flush: false,
            sink_groups: SINK_GROUPS,
            seen_groups: None,
            sink_rows: 0,
            cycle_rows: 0,
            lookups_skipped_at: None,
            unlooked: false,
            parts: Vec::new(),
            runs: Vec::new(),
            part_groups: 0,
            flushes: 0,
            dictionary_groups: None,
            slots: None,
            shared: None,
            entries: None,
            entries_off: false,
            asked_early: 0,
            sampled: Vec::new(),
            morsels: None,
            collected: Vec::new(),
        }
    }

    /// Whether it has no group yet, in any of the ways it finds them.
    fn is_fresh(&self) -> bool {
        self.group_count == 0
            && self.table.is_none()
            && self.group_ids.is_empty()
            && self.ordered_keys.is_empty()
            && self.parts.is_empty()
            && self.runs.is_empty()
    }

    /// How many groups it has, in its table or by key and in its parts.
    fn groups(&self) -> usize {
        self.group_count + self.part_groups
    }
}

/// The groups of one merge partition that a table of a thread had: their values, hashes and states.
#[derive(Debug)]
struct PartData {
    values: Vec<DataChunk>,
    /// for a table whose rows went to their partitions as they were made, where the values are, in place of `values`
    rows: Option<PieceRows>,
    hashes: Vec<u64>,
    /// per aggregate, the states of the groups
    states: Vec<PieceStates>,
    /// the ids the groups had in the table, in the order of the values, when some of `states` are the table's
    ids: Vec<u32>,
}

/// The states of one aggregate of a piece of a table.
#[derive(Debug)]
enum PieceStates {
    /// in the order of the values of the piece
    Own(StateList),
    /// those of the whole table, in the order of its ids, which its pieces share: the merge reads the piece's from
    /// there ([`PartData::ids`]), where a list per piece would copy each state once more on its way
    Table(Arc<StateList>),
    /// in the order of the values of the piece, which waits for its partition ([`PartData::wait`])
    Packed(PackedStates),
}

/// The states of a table per aggregate as its pieces take them: a list each, or the table's.
fn piece_states(
    states: Vec<StateList>,
    to: impl Fn(usize) -> usize,
    counts: &[usize],
    pieces: &mut [PartData],
) -> usize {
    let mut bytes = 0;
    for states in states {
        if states.reads_in_place() {
            bytes += states.len() * states.state_size();
            let shared = Arc::new(states);
            for piece in pieces.iter_mut() {
                piece.states.push(PieceStates::Table(shared.clone()));
            }
        } else {
            for (piece, list) in pieces.iter_mut().zip(states.partition(&to, counts)) {
                bytes += list.listed_bytes().unwrap_or(0) + list.kept_value_bytes();
                piece.states.push(PieceStates::Own(list));
            }
        }
    }
    bytes
}

/// Values of groups of a merge, in the order of their ids, for its output ([`PhysicalAggregate::set_output_of`]).
enum GroupValues {
    Chunk(DataChunk),
    /// rows of a thread's partition (by their place in it), which the output gathers its values from, rather than
    /// from a chunk they were gathered into first
    Rows(Arc<TupleDataCollection>, Vec<u32>),
}

impl GroupValues {
    fn len(&self) -> usize {
        match self {
            Self::Chunk(chunk) => chunk.len(),
            Self::Rows(_, rows) => rows.len(),
        }
    }

    fn types(&self) -> Vec<LogicalType> {
        match self {
            Self::Chunk(chunk) => chunk.types(),
            Self::Rows(data, _) => data.layout().types().to_vec(),
        }
    }

    /// Values `from..from + count` into `target` from its row `at` on ([`TupleDataCollection::gather_rows_into`]).
    fn copy_into(&self, from: usize, count: usize, target: &mut DataChunk, at: usize) {
        match self {
            Self::Chunk(chunk) => {
                for (column, source) in target.columns_mut().iter_mut().zip(chunk.columns()) {
                    column.copy_range_from(source, from, count, at, StringCopy::Reference);
                }
            }
            Self::Rows(data, rows) => data.gather_rows_into(&rows[from..from + count], target, at),
        }
    }

    /// The values as a chunk of their own.
    fn into_chunk(self) -> DataChunk {
        match self {
            Self::Chunk(chunk) => chunk,
            Self::Rows(data, rows) => {
                let mut chunk = DataChunk::with_capacity(data.layout().types(), rows.len().max(1));
                data.gather_rows_into(&rows, &mut chunk, 0);
                chunk.set_len(rows.len());
                chunk
            }
        }
    }
}

/// Where the values of a piece of a table whose rows went to partitions as they were made are
/// ([`GroupTable::partition_rows`]): from a row of the partition, as many rows as the piece has groups.
#[derive(Debug)]
enum PieceRows {
    /// from this row of the partition the table of the thread still has, until the thread is done with it
    /// ([`PhysicalAggregate::hand_over_rows`])
    Pending(usize),
    /// from this row of the partition the thread had
    Rows(Arc<TupleDataCollection>, usize),
}

impl PartData {
    /// The values of the groups, as chunks: read from their rows, when the piece has them there.
    fn take_values(&mut self) -> Result<Vec<DataChunk>> {
        match self.rows.take() {
            None => Ok(std::mem::take(&mut self.values)),
            Some(PieceRows::Rows(data, start)) => {
                let end = start + self.hashes.len();
                Ok((start..end)
                    .step_by(STANDARD_VECTOR_SIZE)
                    .map(|from| data.gather_range(from..(from + STANDARD_VECTOR_SIZE).min(end)))
                    .collect())
            }
            Some(PieceRows::Pending(_)) => Err(Error::new(
                ErrorKind::Internal,
                "a piece of groups whose rows its thread still has",
            )),
        }
    }

    /// The values of its groups, as [`Self::take_values`] gives them, but rows of a partition as they are, a vector
    /// of them at a time, for the output to gather.
    fn group_values(&mut self) -> Result<Vec<GroupValues>> {
        match self.rows.take() {
            Some(PieceRows::Rows(data, start)) => {
                let end = start + self.hashes.len();
                Ok((start..end)
                    .step_by(STANDARD_VECTOR_SIZE)
                    .map(|from| {
                        let rows = (from as u32..(from + STANDARD_VECTOR_SIZE).min(end) as u32).collect();
                        GroupValues::Rows(data.clone(), rows)
                    })
                    .collect())
            }
            rows => {
                self.rows = rows;
                Ok(self.take_values()?.into_iter().map(GroupValues::Chunk).collect())
            }
        }
    }

    /// What the hashes and ids of its groups take.
    fn id_bytes(&self) -> usize {
        self.hashes.capacity() * std::mem::size_of::<u64>() + self.ids.capacity() * std::mem::size_of::<u32>()
    }

    /// The states of its groups per aggregate, in lists of their own.
    fn take_states(&mut self) -> Vec<StateList> {
        let ids = std::mem::take(&mut self.ids);
        std::mem::take(&mut self.states)
            .into_iter()
            .map(|states| match states {
                PieceStates::Own(list) => list,
                PieceStates::Table(list) => list.select(&ids),
                PieceStates::Packed(packed) => packed.range(0..packed.len()),
            })
            .collect()
    }

    /// How many groups it has, also when it waits.
    fn groups(&self) -> usize {
        match self.hashes.is_empty() {
            true => self.values.iter().map(DataChunk::len).sum(),
            false => self.hashes.len(),
        }
    }

    /// Makes it as small as it gets without going to a file, to wait for the spilled rows of its partition: its states
    /// packed where they fit, and not in the list of the table, which would keep those of its other pieces too; and no
    /// hashes where its values are in chunks ([`Self::take_hashes`]). A group of a BIGINT key with a count and a sum
    /// takes 16 bytes so, rather than 60. What it holds then, `unlisted` bytes a group for the states of an aggregate
    /// that don't say. One that waits already stays as it is.
    fn wait(&mut self, unlisted: impl Fn(usize, &StateList) -> usize) -> usize {
        let groups = self.groups();
        let ids = std::mem::take(&mut self.ids);
        let mut bytes = 0;
        let states = std::mem::take(&mut self.states).into_iter().enumerate();
        self.states = states
            .map(|(aggregate, states)| {
                let states = match states {
                    PieceStates::Own(list) => list,
                    PieceStates::Table(list) => list.select(&ids),
                    PieceStates::Packed(packed) => {
                        bytes += packed.bytes();
                        return PieceStates::Packed(packed);
                    }
                };
                match PackedStates::of(&states, 0..states.len()) {
                    Some(packed) => {
                        bytes += packed.bytes();
                        PieceStates::Packed(packed)
                    }
                    None => {
                        bytes += states.listed_bytes().unwrap_or(0)
                            + groups * unlisted(aggregate, &states)
                            + crate::function::aggregates::AggregateFunction::user_bytes(&states)
                            + states.kept_value_bytes();
                        PieceStates::Own(states)
                    }
                }
            })
            .collect();
        bytes += self.value_bytes();
        if self.rows.is_none() {
            self.hashes = Vec::new();
        }
        bytes + self.id_bytes()
    }

    /// The hashes of its groups, whose `values` it gave: made again if it waited without them.
    fn take_hashes(&mut self, values: &[DataChunk]) -> Result<Vec<u64>> {
        if !self.hashes.is_empty() {
            return Ok(std::mem::take(&mut self.hashes));
        }
        let mut hashes = Vec::with_capacity(values.iter().map(DataChunk::len).sum());
        for chunk in values {
            hashes.extend(GroupTable::hash(chunk)?);
        }
        Ok(hashes)
    }

    /// Roughly what the values of its groups take, in chunks or in rows.
    fn value_bytes(&self) -> usize {
        let rows = match &self.rows {
            Some(PieceRows::Rows(data, _)) => self.hashes.len() * data.layout().row_width(),
            _ => 0,
        };
        self.values.iter().map(temporary::estimated_bytes).sum::<usize>() + rows
    }
}

/// The groups of a table of a thread whose one group column went up row by row (a table read in the order of its
/// key): their values, each once and above the one before it, from the first to the last of `range`.
#[derive(Debug)]
struct OrderedRun {
    range: (i128, i128),
    values: Vec<DataChunk>,
    /// per aggregate, the states of the groups, in the order of the values
    states: Vec<RunStates>,
}

impl OrderedRun {
    /// The values of the groups and their states, as those of other groups.
    fn into_lists(self) -> (Vec<DataChunk>, Vec<StateList>) {
        (self.values, self.states.into_iter().map(RunStates::into_list).collect())
    }
}

/// What the first `count` sort keys take in a vector, besides what one that is inlined does.
fn key_bytes<'a>(count: usize, key: impl Fn(usize) -> &'a [u8]) -> usize {
    (0..count)
        .map(|row| key(row).len())
        .filter(|&len| len > pintaildb_common::types::StringT::INLINE_LENGTH)
        .sum()
}

/// The rows that states which fold them ([`crate::function::aggregates::AggregateFunction::folding_bytes`]) may still
/// have as they came: all of them in groups of few rows, and up to so many a group.
#[derive(Debug, Default)]
struct FoldingRows {
    groups: usize,
    rows: usize,
    bytes: usize,
}

impl FoldingRows {
    /// What they take more once `rows` came, of `row_bytes` each, into a state that has `groups` now, of no more than
    /// `group_bytes` each, and `state_bytes` besides from its first row on.
    fn add(&mut self, rows: usize, row_bytes: usize, groups: usize, group_bytes: usize, state_bytes: usize) -> usize {
        if groups < self.groups {
            // the state gave its groups away
            *self = Self::default();
        }
        self.groups = groups;
        self.rows += rows;
        let bytes = (self.rows * row_bytes).min(groups * group_bytes) + groups.min(self.rows) * state_bytes;
        let bytes = bytes.max(self.bytes);
        bytes - std::mem::replace(&mut self.bytes, bytes)
    }
}

/// How much the states that keep less than their rows are counted to take before it is looked up what they do take.
const RECOUNT_BYTES: usize = 1 << 20;

/// The same for each group, about as much as its state takes besides.
const RECOUNT_GROUP_BYTES: usize = 64;

/// After how many rows for each group it is looked up in any case, as what is counted is an estimate.
const RECOUNT_GROUP_ROWS: usize = 4;

/// How many rows there are at least between two looks that the bytes don't ask for: while the groups grow in number,
/// and while they don't.
const RECOUNT_ROWS: usize = 4 * STANDARD_VECTOR_SIZE;
const RECOUNT_ROWS_OF_SAME: usize = 16 * STANDARD_VECTOR_SIZE;

/// How far the input of an aggregate is, as one thread knows it when it takes a morsel of it.
#[derive(Debug, Clone, Copy)]
struct Morsels {
    /// those no thread has taken yet
    left: usize,
    /// those this thread is done with, and the rows it got of them
    done: usize,
    done_rows: usize,
}

impl Morsels {
    /// How many rows are about to come to a thread that got `rows`, one of `threads`: of the morsel it is at, and its part
    /// of those left, if they have as many as those it is done with. Not known before it is done with one.
    fn rows_to_come(&self, rows: usize, threads: usize) -> Option<usize> {
        let each = self.done_rows.checked_div(self.done)?;
        let here = each.saturating_sub(rows - self.done_rows);
        Some(here + each * self.left / threads.max(1))
    }

    /// About how many rows all `threads` threads get, where one of them got `rows` so far. Before it is done with a morsel, one
    /// counts as a row group.
    fn rows_in_all(&self, rows: usize, threads: usize) -> usize {
        let each = (self.done_rows.checked_div(self.done)).unwrap_or(rows.max(super::zone_map::ROW_GROUP_SIZE));
        let here = each.saturating_sub(rows - self.done_rows);
        (rows + here) * threads.max(1) + each * self.left
    }
}

/// What the states that keep less than their rows ([`crate::function::aggregates::AggregateFunction::is_recounted`])
/// were counted to take, by the rows they saw, since what they do take was last looked up.
#[derive(Debug, Default)]
struct CondensedRows {
    groups: usize,
    bytes: usize,
    /// at how many `bytes` to look again
    look_at: usize,
    /// the rows since the last look
    rows: usize,
    /// the groups at the last look
    groups_then: usize,
}

/// The condition and the column of an aggregate of `CASE WHEN condition THEN column END`, where it is the aggregate of
/// the column with that FILTER: nothing else says which rows it takes, and a NULL changes nothing in its state.
fn case_of_column(aggregate: &BoundAggregate) -> Option<(&BoundExpr, &BoundExpr)> {
    use crate::function::aggregates::AggregateKind::*;
    let skips_nulls = matches!(
        aggregate.function.kind,
        Count | SumInteger | SumNoOverflow | SumDouble | SumDecimal | AvgInteger | AvgDouble | AvgDecimal | Min | Max
    );
    let [child] = aggregate.children.as_slice() else {
        return None;
    };
    if !skips_nulls || aggregate.filter.is_some() || aggregate.distinct || !aggregate.order_by.is_empty() {
        return None;
    }
    let BoundExprKind::Case { checks, else_expr } = &child.kind else {
        return None;
    };
    let ([(when, then)], BoundExprKind::Constant(otherwise)) = (checks.as_slice(), &else_expr.kind) else {
        return None;
    };
    (otherwise.is_null() && matches!(then.kind, BoundExprKind::Reference(_)) && then.return_type == child.return_type)
        .then_some((when, then))
}

/// What an aggregate reads from a chunk; computed once, whatever the number of grouping sets.
struct AggregateInput {
    /// the rows its FILTER lets through
    filtered: Option<Vec<usize>>,
    input: Option<Vector>,
    /// with DISTINCT, what tells the values of rows apart
    distinct: Option<DistinctInput>,
    /// with ORDER BY, the sort key of each row
    order_keys: Option<SortKeys>,
    /// [`Self::kept_bytes`], once asked for
    kept: std::sync::OnceLock<usize>,
}

impl AggregateInput {
    /// [`crate::function::aggregates::AggregateFunction::kept_bytes`] of `aggregate` for the input's `rows` rows, which
    /// two counts ask for.
    fn kept_bytes(&self, aggregate: &BoundAggregate, rows: usize) -> usize {
        *self.kept.get_or_init(|| {
            self.input.as_ref().map_or(0, |input| {
                aggregate.function.kept_bytes(input, self.filtered.as_deref(), rows)
            })
        })
    }
}

/// How many rows of strings or nested values [`DistinctInput::keep_new`] makes the keys of at once: a key is a copy of
/// the value, so those of a whole chunk of long strings take many times what the strings do, which rows can share.
const DISTINCT_KEY_ROWS: usize = 128;

/// The values of a DISTINCT aggregate in a chunk.
struct DistinctInput {
    /// the value, and the ORDER BY keys that are not arguments, which tell rows apart too
    columns: Vec<Vector>,
}

impl DistinctInput {
    /// Leaves in `rows`, of (row of the chunk, group), those whose value is the first of its kind in its group, and
    /// adds them to `seen`. NULL is one of the values: the aggregate decides whether it counts.
    fn keep_new(&self, rows: &mut Vec<(usize, usize)>, seen: &mut HashSet<(usize, Vec<u8>)>) -> Result<()> {
        let fixed = self.columns.iter().all(|c| {
            !matches!(
                c.physical_type(),
                PhysicalType::Varchar | PhysicalType::List | PhysicalType::Struct | PhysicalType::Array
            )
        });
        let at_once = if fixed { STANDARD_VECTOR_SIZE } else { DISTINCT_KEY_ROWS };
        let mut kept = Vec::new();
        for part in rows.chunks(at_once) {
            let sel = SelectionVector::from_vec(part.iter().map(|&(row, _)| row as u32).collect());
            let keys_of = |column: &Vector| {
                let mut values = column.clone();
                values.slice(&sel, part.len());
                value_keys(&values, part.len())
            };
            let mut keys = keys_of(&self.columns[0])?;
            for column in &self.columns[1..] {
                for (key, extra) in keys.iter_mut().zip(keys_of(column)?) {
                    key.extend_from_slice(&(extra.len() as u64).to_le_bytes());
                    key.extend(extra);
                }
            }
            for (&(row, group), key) in part.iter().zip(keys) {
                if seen.insert((group, key)) {
                    kept.push((row, group));
                }
            }
        }
        *rows = kept;
        Ok(())
    }
}

impl PhysicalAggregate {
    pub fn new(
        types: Vec<LogicalType>,
        groups: Vec<BoundExpr>,
        aggregates: Vec<BoundAggregate>,
        grouping_sets: &[BTreeSet<usize>],
        grouping_functions: &[Vec<usize>],
        children: Vec<Box<dyn PhysicalOperator>>,
    ) -> Self {
        // the arguments of an aggregate of the plan, packed as its execution reads them
        let mut aggregates = aggregates;
        for aggregate in &mut aggregates {
            crate::function::binder::pack_aggregate_arguments(aggregate)
                .expect("packing arguments of a bound aggregate");
        }
        let mut sets: Vec<GroupingSet> = grouping_sets
            .iter()
            .map(|set| GroupingSet::new(set.iter().copied().collect(), grouping_functions))
            .collect();
        if sets.is_empty() {
            sets.push(GroupingSet::new((0..groups.len()).collect(), grouping_functions));
        }
        let state = sets
            .iter()
            .map(|set| {
                let group_types = set.groups.iter().map(|&g| groups[g].return_type.clone()).collect();
                AggregateSinkState::new(group_types, &aggregates)
            })
            .collect();
        Self {
            types,
            groups,
            aggregates,
            children,
            spill: None,
            perfect_hash: None,
            dense: None,
            most_rows: None,
            slot_choice: std::sync::atomic::AtomicU8::new(SLOTS_UNDECIDED),
            shared: Mutex::new(None),
            own_tables: std::sync::atomic::AtomicBool::new(false),
            partitioned: false,
            grouping_sets: sets,
            state: Mutex::new(state),
            locals: Mutex::default(),
            merged_locals: AtomicBool::new(false),
            slots_left: AtomicBool::new(false),
            morsels: Mutex::default(),
            digests: Vec::new(),
            ordered: None,
            ordered_columns: Vec::new(),
            output: Mutex::default(),
        }
        .with_spill()
        .with_digests()
        .with_ordered()
    }

    fn with_ordered(mut self) -> Self {
        self.ordered = self
            .takes_rows_in_order()
            .then(|| OrderedPartitions::new(AGGREGATE_PARTITIONS));
        if self.ordered.is_some() {
            let read = |a: &BoundAggregate| {
                let by = a.order_by.iter().map(|(by, _)| by);
                let all = a.children.iter().chain(&a.filter).chain(by);
                all.flat_map(referenced_positions).collect::<Vec<_>>()
            };
            let groups = self.groups.iter().flat_map(referenced_positions);
            let columns: BTreeSet<usize> = groups.chain(self.aggregates.iter().flat_map(read)).collect();
            self.ordered_columns = columns.into_iter().collect();
        }
        self
    }

    /// The columns of `chunk`, of the input, that the aggregate reads.
    fn narrow(&self, chunk: &DataChunk) -> DataChunk {
        let columns = self.ordered_columns.iter().map(|&at| chunk.column(at).clone());
        DataChunk::from_columns(columns.collect(), chunk.len())
    }

    /// A chunk of [`Self::narrow`] with each column at its place, and NULLs for the others.
    fn widen(&self, chunk: &DataChunk) -> DataChunk {
        let mut columns = self.ordered_columns.iter().zip(chunk.columns()).peekable();
        let types = self.children[0].types().iter().enumerate();
        let wide = types.map(|(at, ty)| match columns.next_if(|(column, _)| **column == at) {
            Some((_, column)) => column.clone(),
            None => Vector::constant_null(ty.clone()),
        });
        DataChunk::from_columns(wide.collect(), chunk.len())
    }

    fn with_digests(mut self) -> Self {
        // (values wait within one limit for all of them)
        let waiting = Arc::default();
        let digest = |a| {
            self.makes_digest(a)
                .then(|| super::ordered_digests::OrderedDigest::new(Arc::clone(&waiting)))
        };
        self.digests = self.aggregates.iter().map(digest).collect();
        self
    }

    /// Spilling needs one grouping set with groups, groups that are the same when computed again,
    /// and input that can go to a file.
    fn with_spill(mut self) -> Self {
        let can_spill = self.grouping_sets.len() == 1
            && !self.grouping_sets[0].groups.is_empty()
            && self.groups.iter().all(parallel_expression)
            && can_serialize(self.children[0].types());
        if can_spill {
            self.spill = Some(AggregateSpill {
                #[cfg(test)]
                split: Default::default(),
                target: SpillTarget::new(0),
                threads: AtomicBool::new(false),
                spilled: AtomicBool::new(false),
                reserved: AtomicUsize::new(0),
                memory: temporary::OperatorMemory::new(MemoryTag::HashTable),
                pending: Mutex::default(),
            });
        }
        self
    }

    /// Roughly what a group takes besides its values: its key and entry in the map, which has
    /// room to grow, and its states, whose vectors do too, with what a state may keep apart.
    fn bytes_per_group(&self) -> usize {
        let key = std::mem::size_of::<RowKey>() + std::mem::size_of::<usize>();
        2 * key + self.state_bytes_per_group()
    }

    /// What the states of `state`'s groups take: the lists that say, and an estimate per group for the others.
    fn listed_and_unlisted_bytes(&self, state: &AggregateSinkState) -> usize {
        let groups = state.table.as_ref().map_or(state.group_count, GroupTable::len);
        self.aggregates
            .iter()
            .zip(&state.states)
            .map(|(aggregate, states)| {
                states.listed_bytes().unwrap_or_else(|| {
                    groups * self.state_bytes_of(aggregate)
                        + crate::function::aggregates::AggregateFunction::user_bytes(states)
                })
            })
            .sum()
    }

    /// Of [`Self::bytes_per_group`], what the states of a group take, which a group in a table has as well.
    fn state_bytes_per_group(&self) -> usize {
        self.aggregates.iter().map(|a| self.state_bytes_of(a)).sum()
    }

    /// Of [`Self::state_bytes_per_group`], what the state of `aggregate` takes: its list has room to grow, and a state
    /// that holds a value has it behind a pointer, with its sort key for a minimum.
    fn state_bytes_of(&self, aggregate: &BoundAggregate) -> usize {
        use crate::function::aggregates::AggregateKind::Holistic;
        use crate::function::holistic::Holistic::CombineAggr;
        let list = state_list(aggregate);
        let apart = match aggregate.function.kind.initial_state() {
            _ if list.listed_bytes().is_some() => 0,
            // the sum, behind a pointer, and what the allocator adds; states to combine may be those of such sums
            AggregateState::Double { .. } => 48,
            _ if aggregate.function.kind == Holistic(CombineAggr) => aggregate.children.first().map_or(48, |states| {
                crate::function::aggregates::combined_state_bytes(&states.return_type)
            }),
            AggregateState::Extreme(_) | AggregateState::Value(_) => {
                2 * (std::mem::size_of::<Value>() + std::mem::size_of::<Vec<u8>>())
            }
            // a row and a key, behind a pointer ([`AggregateState::Best`])
            _ if aggregate.function.kind.keeps_best_row() => {
                2 * (std::mem::size_of::<Value>() + std::mem::size_of::<Vec<u8>>())
            }
            // the numbers, behind a pointer, and what the allocator adds
            _ if aggregate
                .children
                .first()
                .is_some_and(|input| aggregate.function.folds_numbers(&input.return_type)) =>
            {
                std::mem::size_of::<crate::function::holistic_states::Folding>() + 32
            }
            _ => aggregate
                .children
                .first()
                .map_or(0, |input| aggregate.function.list_state_bytes(&input.return_type)),
        };
        2 * list.state_size() + 32 + apart
    }

    /// Whether an aggregate keeps values of its rows or holds them back, other than those DISTINCT has seen.
    fn keeps_values(&self) -> bool {
        self.aggregates.iter().any(Self::keeps_values_of)
    }

    fn keeps_values_of(aggregate: &BoundAggregate) -> bool {
        let input = aggregate.children.first();
        !aggregate.order_by.is_empty() || input.is_some_and(|child| aggregate.function.keeps_values(&child.return_type))
    }

    /// Roughly what the states hold for each input row, besides the groups: rows that an
    /// aggregate keeps, the values DISTINCT has seen, and the rows ORDER BY holds back.
    fn bytes_per_row(&self) -> usize {
        self.aggregates
            .iter()
            .filter(|a| a.distinct || !a.order_by.is_empty() || keeps_rows(a.function.kind))
            .count()
            * (std::mem::size_of::<Value>() + 16)
    }

    /// What the states grow by for `rows` rows of `inputs`: the values an aggregate keeps, those DISTINCT has seen, and
    /// the rows ORDER BY holds back.
    fn bytes_of(&self, inputs: &[AggregateInput], rows: usize) -> usize {
        let mut bytes = 0;
        for (aggregate, input) in self.aggregates.iter().zip(inputs) {
            let vector = input.input.as_ref();
            let filtered = input.filtered.as_deref();
            let taken = filtered.map_or(rows, <[usize]>::len);
            // (what DISTINCT has seen can't spill without groups, and is not counted then)
            if aggregate.distinct && self.spill.is_some() {
                bytes += taken * (std::mem::size_of::<Value>() + 16)
                    + vector.map_or(0, |vector| {
                        crate::function::aggregates::text_bytes(vector, filtered, rows)
                    });
            }
            if let Some(keys) = &input.order_keys {
                bytes += Self::ordered_bytes(vector, filtered, rows, !self.groups.is_empty())
                    + key_bytes(taken, |row| &keys[filtered.map_or(row, |rows| rows[row])]);
            } else if !aggregate.distinct {
                bytes += input.kept_bytes(aggregate, rows);
            }
        }
        bytes
    }

    /// Corrects what `state` was counted to take for states that keep less than their rows, once that has grown by a
    /// quarter and some more. The bytes of the last chunk, whose inputs are `inputs`, are not part of `state.bytes` yet.
    fn recount_condensed(&self, state: &mut AggregateSinkState, inputs: &[AggregateInput], rows: usize) {
        if !self.aggregates.iter().any(Self::is_recounted) {
            return;
        }
        let groups = state.states.first().map_or(1, StateList::len);
        if groups < state.condensed.groups || state.bytes < state.condensed.bytes {
            // the state gave its groups away
            state.condensed = CondensedRows::default();
        }
        state.condensed.groups = groups;
        for (input, aggregate) in inputs
            .iter()
            .zip(&self.aggregates)
            .filter(|(_, a)| Self::is_recounted(a))
        {
            state.condensed.bytes += input.kept_bytes(aggregate, rows);
        }
        state.condensed.rows += rows;
        // (looking at the states of many groups takes longer than counting the rows of a chunk)
        let group_bytes = groups * RECOUNT_GROUP_BYTES;
        let CondensedRows {
            bytes,
            look_at,
            rows: seen,
            groups_then,
            ..
        } = state.condensed;
        let enough_rows = match groups < groups_then + groups_then / 2 {
            true => RECOUNT_ROWS_OF_SAME.max(groups * RECOUNT_GROUP_ROWS),
            false => RECOUNT_ROWS,
        };
        if bytes < look_at.max(RECOUNT_BYTES).max(group_bytes) && seen < enough_rows {
            return;
        }
        self.correct_condensed(state);
    }

    /// Whether what its states take is counted by the rows they see, and corrected from time to time.
    fn is_recounted(aggregate: &BoundAggregate) -> bool {
        let input = aggregate.children.first();
        !aggregate.distinct
            && aggregate.order_by.is_empty()
            && input.is_some_and(|input| aggregate.function.is_recounted(&input.return_type))
    }

    /// Counts for the states of `state` that are counted by their rows what they do take.
    fn correct_condensed(&self, state: &mut AggregateSinkState) {
        let groups = state.states.first().map_or(1, StateList::len);
        (state.condensed.rows, state.condensed.groups_then) = (0, groups);
        let recounted = state.states.iter().zip(&self.aggregates);
        let taken: usize = recounted
            .filter(|(_, aggregate)| Self::is_recounted(aggregate))
            .map(|(states, _)| crate::function::aggregates::AggregateFunction::condensed_bytes(states))
            .sum();
        let counted = std::mem::replace(&mut state.condensed.bytes, taken);
        // (soon enough that a query isn't refused memory for much that its states don't have)
        state.condensed.look_at = taken + (taken / 4).max(groups * RECOUNT_GROUP_BYTES) + RECOUNT_BYTES;
        state.bytes = (state.bytes + taken).saturating_sub(counted);
    }

    /// Of two states of no groups that became one, which keeps one value of theirs each, counts what it takes, and gives
    /// back what was taken from the limit for more: states of many morsels would add up otherwise.
    fn correct_merged(&self, state: &mut AggregateSinkState, counted: usize) {
        if !self.groups.is_empty() || !self.aggregates.iter().any(Self::is_recounted) {
            return;
        }
        state.condensed.bytes += counted;
        self.correct_condensed(state);
        let more = state.reserved.saturating_sub(state.bytes);
        state.reserved -= more;
        match &self.spill {
            Some(spill) => {
                spill.reserved.fetch_sub(more, Ordering::Relaxed);
                spill.memory.release(more);
            }
            None => temporary::current().release(MemoryTag::HashTable, more),
        }
    }

    /// What `rows` rows add to those that states of `state` have yet to fold.
    fn folding_bytes(&self, state: &mut AggregateSinkState, inputs: &[AggregateInput], rows: usize) -> usize {
        self.recount_condensed(state, inputs, rows);
        let groups = state.states.first().map_or(1, StateList::len);
        let (mut row_bytes, mut group_bytes, mut state_bytes) = (0, 0, 0);
        for (aggregate, input) in self.aggregates.iter().zip(inputs) {
            let vector = input
                .input
                .as_ref()
                .filter(|_| !aggregate.distinct && aggregate.order_by.is_empty());
            let Some(vector) = vector else {
                continue;
            };
            let filtered = input.filtered.as_deref();
            let taken = filtered.map_or(rows, <[usize]>::len).max(1);
            let text = || crate::function::aggregates::text_bytes(vector, filtered, rows) / taken;
            let folding = aggregate.function.folding_bytes(vector.logical_type(), groups, text);
            if let Some((row, group, state)) = folding {
                row_bytes += row;
                group_bytes += group;
                state_bytes += state;
            }
        }
        match row_bytes {
            0 => 0,
            _ => state.folding.add(rows, row_bytes, groups, group_bytes, state_bytes),
        }
    }

    /// How many rows of a chunk go into `state` before what its states take is counted against the memory limit. All of
    /// them, but where each may be the first of a group whose user-defined aggregate has large states: a chunk of those
    /// can take more than the limit. A state that is full gets no new groups.
    fn rows_at_once(&self, state: &AggregateSinkState) -> usize {
        const FIRST_ROWS: usize = 64;
        const BYTES_AT_ONCE: usize = 4 << 20;
        if !state.user_defined || state.full || self.groups.is_empty() {
            return usize::MAX;
        }
        match state.user_state_bytes {
            None => FIRST_ROWS,
            Some(0) => usize::MAX,
            Some(bytes) => (BYTES_AT_ONCE / bytes).max(1),
        }
    }

    /// Sinks `chunk` into `states`, in parts where its states may be large ([`Self::rows_at_once`]).
    fn sink_chunk(
        &self,
        chunk: &DataChunk,
        states: &mut [AggregateSinkState],
        target: Option<&SpillTarget>,
    ) -> Result<()> {
        let mut from = 0;
        while from < chunk.len() {
            let rows = self.rows_at_once(&states[0]).min(chunk.len() - from);
            if rows == chunk.len() {
                break;
            }
            let mut part = chunk.clone();
            let selected = (from..from + rows).map(|row| row as u32).collect();
            part.slice(&SelectionVector::from_vec(selected), rows);
            self.sink_part(&part, states, target)?;
            from += rows;
        }
        match from {
            0 => self.sink_part(chunk, states, target),
            _ => Ok(()),
        }
    }

    /// Sinks `chunk` into `states`. Past the memory limit, the rows of groups the state does not
    /// have go to `target` instead.
    fn sink_part(
        &self,
        chunk: &DataChunk,
        states: &mut [AggregateSinkState],
        target: Option<&SpillTarget>,
    ) -> Result<()> {
        // the totals of a row group by group, a few rows that are not rows of the input: they go into the states as
        // they are, never spilled with the rows
        let totals = crate::function::aggregates::GroupTotals::of(chunk);
        let Some(target) = target.filter(|_| totals.is_none()) else {
            let inputs = self.sink_inputs(chunk)?;
            self.sink_into(chunk, &inputs, states)?;
            // each grouping set keeps the rows, counted with the first
            let sets = states.len();
            let state = &mut states[0];
            state.bytes +=
                sets * (self.bytes_of(&inputs.1, chunk.len()) + self.folding_bytes(state, &inputs.1, chunk.len()));
            // a scan's totals can't spill, but where it can give rows instead, the state is full once the limit
            // gives no more, and the scan gives the rows of the row groups it starts from then on, whose new groups
            // spill: only those of the row groups already started go past what the state was given
            let rows_only = totals
                .and_then(|totals| totals.rows_only.clone())
                .filter(|_| target.is_some());
            self.charge_states(state, rows_only.is_some())?;
            if let Some(rows_only) = rows_only.filter(|_| state.full) {
                rows_only.store(true, Ordering::Relaxed);
            }
            return Ok(());
        };
        if self.spills_states() {
            let inputs = self.sink_inputs(chunk)?;
            self.sink_into(chunk, &inputs, states)?;
            states[0].bytes +=
                self.bytes_of(&inputs.1, chunk.len()) + self.folding_bytes(&mut states[0], &inputs.1, chunk.len());
            self.charge_or_spill_states(&mut states[0], Some(target))?;
            return Ok(());
        }
        // the chunk, or the rows of it whose groups are known while the others spill: copied only for those
        let mut known = std::borrow::Cow::Borrowed(chunk);
        if states[0].full {
            let vectors = self.grouping_sets[0]
                .groups
                .iter()
                .map(|&g| execute(&self.groups[g], chunk))
                .collect::<Result<Vec<_>>>()?;
            let mut known_rows = Vec::new();
            let mut spilled: Vec<Vec<u32>> = vec![Vec::new(); AGGREGATE_PARTITIONS];
            if self.spills_by_hash() {
                // the groups are in a table, by whose hash the rows of the others go to their partition
                let groups = DataChunk::from_columns(vectors, chunk.len());
                let hashes = GroupTable::hash(&groups)?;
                let found = match &mut states[0].table {
                    Some(table) => table.find(&groups, &hashes)?,
                    None => vec![None; chunk.len()],
                };
                for (row, found) in found.iter().enumerate() {
                    match found {
                        Some(_) => known_rows.push(row as u32),
                        None => spilled[target.partition_of_hash(hashes[row])].push(row as u32),
                    }
                }
            } else {
                let columns: Vec<&Vector> = vectors.iter().collect();
                let keys = create_row_keys(&columns, chunk.len())?;
                for (row, key) in keys.iter().enumerate() {
                    if states[0].group_ids.contains_key(key) {
                        known_rows.push(row as u32);
                    } else {
                        spilled[target.partition(key)].push(row as u32);
                    }
                }
            }
            for (partition, rows) in spilled.into_iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
                let mut rows_of = chunk.clone();
                let count = rows.len();
                rows_of.slice(&SelectionVector::from_vec(rows), count);
                target.write(partition, &rows_of)?;
            }
            if known_rows.is_empty() {
                return Ok(());
            }
            if known_rows.len() < chunk.len() {
                let count = known_rows.len();
                known.to_mut().slice(&SelectionVector::from_vec(known_rows), count);
            }
        }
        let inputs = self.sink_inputs(&known)?;
        let before = states[0].bytes;
        self.sink_into(&known, &inputs, states)?;
        let state = &mut states[0];
        // (those of a user-defined aggregate that says what they take)
        let states_grew = state.user_defined && state.bytes > before;
        state.bytes += self.bytes_of(&inputs.1, known.len()) + self.folding_bytes(state, &inputs.1, known.len());
        if !state.full {
            self.charge_states(state, true)?;
        } else if self.keeps_values() || states_grew {
            // the rows of the groups it has take memory still, which the limit gives or not
            self.charge_states(state, false)?;
        }
        Ok(())
    }

    /// [`Self::charge_states`] of an aggregate that [`Self::spills_states`], which it does to `target` when the limit
    /// gives no more: whether it did.
    fn charge_or_spill_states(&self, state: &mut AggregateSinkState, target: Option<&SpillTarget>) -> Result<bool> {
        let Some(target) = target else {
            return self.charge_states(state, false).map(|()| false);
        };
        let spills = self.charge_or_fill(state)?;
        if spills {
            self.spill_states(state, target)?;
        }
        Ok(spills)
    }

    /// [`Self::charge_states`] of an aggregate that can write its states to files: whether it should, as the limit gives
    /// no more.
    fn charge_or_fill(&self, state: &mut AggregateSinkState) -> Result<bool> {
        self.charge_states(state, true)?;
        // a few rows a file, over and over, take far longer than the memory is worth
        if state.full
            && let Some(spill) = &self.spill
        {
            let memory = temporary::current();
            let kept = (memory.limit() / 2 / memory.threads().max(1)).min(MIN_SPILLED_STATES);
            let more = state.bytes.saturating_sub(state.reserved);
            if state.bytes < kept && spill.memory.try_hold(more) {
                state.reserved += more;
                spill.reserved.fetch_add(more, Ordering::Relaxed);
                state.full = false;
            }
        }
        Ok(state.full)
    }

    /// What the groups of `state` grew by is taken from the limit. When the aggregate may spill and gets a no, the
    /// state is full, and the rows of new groups go to files from now on; otherwise it holds them past its part of
    /// the limit, or fails with the out-of-memory error when the pool has no room for them.
    fn charge_states(&self, state: &mut AggregateSinkState, may_spill: bool) -> Result<()> {
        let more = state.bytes.saturating_sub(state.reserved);
        if more == 0 {
            return Ok(());
        }
        // as much again as it has, up to a step, so that a state that grows with every chunk asks now and then
        let ahead = state.reserved.min(RESERVE_AHEAD);
        let taken = match &self.spill {
            Some(spill) => match spill.memory.try_grow_ahead(more, ahead) {
                Some(taken) => taken,
                None if may_spill => {
                    self.leave_slots(state)?;
                    state.full = true;
                    return Ok(());
                }
                None => {
                    spill.memory.grow(more)?;
                    more
                }
            },
            None => {
                temporary::current().reserve(MemoryTag::HashTable, more)?;
                more
            }
        };
        state.reserved += taken;
        if let Some(spill) = &self.spill {
            spill.reserved.fetch_add(taken, Ordering::Relaxed);
        }
        Ok(())
    }

    /// Takes the groups of the partitions in `wanted` out of `state`, into a state per partition.
    fn take_partitions(
        &self,
        state: &mut AggregateSinkState,
        target: &SpillTarget,
        wanted: &[bool],
    ) -> Result<Vec<Option<AggregateSinkState>>> {
        let types = state.group_values.types().to_vec();
        let new_state = || AggregateSinkState::new(types.clone(), &self.aggregates);
        let mut taken: Vec<Option<AggregateSinkState>> = (0..AGGREGATE_PARTITIONS).map(|_| None).collect();
        if !wanted.iter().any(|&w| w) {
            return Ok(taken);
        }
        if state.table.is_some() {
            // by the hash of each group in the table, which spilled rows went to their partition by
            let old = std::mem::replace(state, new_state());
            state.full = old.full;
            let mut table = old.table.expect("checked above");
            table.store_ordered()?;
            let destinations = AGGREGATE_PARTITIONS + 1;
            let mut ids: Vec<Vec<usize>> = vec![Vec::new(); destinations];
            let destination_of: Vec<usize> = table
                .hashes()
                .iter()
                .map(|&hash| {
                    let partition = target.partition_of_hash(hash);
                    if wanted[partition] {
                        partition
                    } else {
                        AGGREGATE_PARTITIONS
                    }
                })
                .collect();
            let mut places = Vec::with_capacity(destination_of.len());
            for (id, &destination) in destination_of.iter().enumerate() {
                places.push((destination, ids[destination].len()));
                ids[destination].push(id);
            }
            let mut states: Vec<Vec<StateList>> = (0..destinations)
                .map(|_| Vec::with_capacity(self.aggregates.len()))
                .collect();
            let counts: Vec<usize> = ids.iter().map(Vec::len).collect();
            for mut sourced in old.states {
                let _ = sourced.split_off(table.len().min(sourced.len()));
                for (destination, list) in sourced
                    .partition(|id| destination_of[id], &counts)
                    .into_iter()
                    .enumerate()
                {
                    states[destination].push(list);
                }
            }
            for (destination, (ids, states)) in ids.into_iter().zip(states).enumerate() {
                if ids.is_empty() {
                    continue;
                }
                let into = if destination == AGGREGATE_PARTITIONS {
                    &mut *state
                } else {
                    taken[destination].get_or_insert_with(new_state)
                };
                self.absorb(into, &table, &ids, states)?;
            }
            Self::move_held(old.ordered, &places, state, &mut taken);
            return Ok(taken);
        }
        let old = std::mem::replace(state, new_state());
        state.full = old.full;
        let mut keys: Vec<Option<RowKey>> = vec![None; old.group_count];
        for (key, id) in old.group_ids {
            keys[id] = Some(key);
        }
        let mut old_states: Vec<Vec<AggregateState>> = old.states.into_iter().map(StateList::into_states).collect();
        let mut places = Vec::with_capacity(old.group_count);
        let mut first = 0;
        for chunk in old.group_values.chunks() {
            // per destination (a partition, or what stays at the end), the rows of this chunk
            let mut rows: Vec<Vec<u32>> = vec![Vec::new(); AGGREGATE_PARTITIONS + 1];
            for row in 0..chunk.len() {
                let id = first + row;
                let key = keys[id].take().expect("a key per group");
                let partition = target.partition(&key);
                let destination = if wanted[partition] {
                    partition
                } else {
                    AGGREGATE_PARTITIONS
                };
                let into = if destination == AGGREGATE_PARTITIONS {
                    &mut *state
                } else {
                    taken[destination].get_or_insert_with(new_state)
                };
                places.push((destination, into.group_count));
                into.group_ids.insert(key, into.group_count);
                into.group_count += 1;
                for ((states, old), aggregate) in
                    into.states.iter_mut().zip(old_states.iter_mut()).zip(&self.aggregates)
                {
                    states.push(std::mem::replace(&mut old[id], aggregate.function.kind.initial_state()));
                }
                rows[destination].push(row as u32);
            }
            for (destination, rows) in rows.into_iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
                let into = if destination == AGGREGATE_PARTITIONS {
                    &mut *state
                } else {
                    taken[destination].as_mut().expect("made above")
                };
                let mut values = chunk.clone();
                let count = rows.len();
                values.slice(&SelectionVector::from_vec(rows), count);
                into.group_values.append(&values);
            }
            first += chunk.len();
        }
        Self::move_held(old.ordered, &places, state, &mut taken);
        Ok(taken)
    }

    /// The rows ORDER BY holds back go where [`Self::take_partitions`] put their groups: `places` has for each its
    /// partition, or [`AGGREGATE_PARTITIONS`] for `state`, and its number there.
    fn move_held(
        ordered: Vec<HeldRows>,
        places: &[(usize, usize)],
        state: &mut AggregateSinkState,
        taken: &mut [Option<AggregateSinkState>],
    ) {
        for (i, held) in ordered.into_iter().enumerate().filter(|(_, held)| held.len() > 0) {
            for (destination, held) in held.split(places, AGGREGATE_PARTITIONS + 1).into_iter().enumerate() {
                match taken.get_mut(destination) {
                    Some(Some(part)) => part.ordered[i] = held,
                    Some(None) => debug_assert_eq!(held.len(), 0, "rows of no group"),
                    None => state.ordered[i] = held,
                }
            }
        }
    }

    /// What ORDER BY held back goes in now, in order (stably, like the C++ baseline), on up to `threads` threads.
    fn finish_ordered(&self, state: &mut AggregateSinkState, threads: usize) -> Result<()> {
        for (i, aggregate) in self.aggregates.iter().enumerate() {
            let grouped = state.ordered[i].is_grouped();
            let rows = std::mem::replace(&mut state.ordered[i], HeldRows::new(grouped));
            if rows.len() == 0 {
                continue;
            }
            // (the keys are gone by the time the first of them go in)
            state.bytes = state.bytes.saturating_sub(rows.key_bytes());
            let mut states = std::mem::replace(&mut state.states[i], StateList::new(aggregate.function.kind));
            let charged = Mutex::new(&mut *state);
            rows.update(&aggregate.function, &mut states, threads, |input, count, grown| {
                if input.is_none() && grown == 0 {
                    return Ok(());
                }
                let bytes = input.map_or(0, |input| aggregate.function.kept_bytes(input, None, count));
                let mut state = charged.lock();
                state.bytes = (state.bytes + bytes).saturating_add_signed(grown);
                self.charge_states(&mut state, false)
            })?;
            state.states[i] = states;
        }
        Ok(())
    }

    /// Whether the aggregate, out of room, writes the states of its groups to files and starts anew
    /// ([`Self::spill_states`]), rather than keep its groups and write the rows of new ones: where it keeps the values
    /// of rows, those of the groups it has would go on taking memory. DISTINCT needs the values it has seen, which are
    /// not written.
    fn spills_states(&self) -> bool {
        self.spill.is_some()
            && self.keeps_values()
            && self
                .aggregates
                .iter()
                .all(|a| !a.distinct && a.function.can_spill_states())
            && can_serialize(&self.state_types())
    }

    /// The columns of [`Self::spill_states`]: the groups; for each aggregate a part of the state; for each with ORDER
    /// BY the sort key and the input of a row it holds back; and which of those aggregates the row is of, or -1 for a
    /// row of states.
    fn state_types(&self) -> Vec<LogicalType> {
        let set = &self.grouping_sets[0];
        let groups = set.groups.iter().map(|&g| self.groups[g].return_type.clone());
        let states = self.aggregates.iter().map(|_| LogicalType::BLOB);
        let ordered = self.aggregates.iter().filter(|a| !a.order_by.is_empty()).flat_map(|a| {
            std::iter::once(LogicalType::BLOB).chain(a.children.first().map(|child| child.return_type.clone()))
        });
        groups
            .chain(states)
            .chain(ordered)
            .chain(std::iter::once(LogicalType::BIGINT))
            .collect()
    }

    /// Writes the groups of `state` with their states, and the rows ORDER BY holds back, to the partitions of `target`,
    /// and leaves it empty, with nothing taken from the limit. The states of a group written each time are combined in
    /// that order when its partition is read ([`Self::read_states`]), which gives what it would have been in memory.
    fn spill_states(&self, state: &mut AggregateSinkState, target: &SpillTarget) -> Result<()> {
        /// About as much goes into a chunk of a file.
        const CHUNK_BYTES: usize = 1 << 20;
        let types = state.group_values.types().to_vec();
        let old = std::mem::replace(state, AggregateSinkState::new(types.clone(), &self.aggregates));
        if let Some(spill) = &self.spill {
            let given = old.reserved.min(spill.reserved.load(Ordering::Relaxed));
            spill.reserved.fetch_sub(given, Ordering::Relaxed);
        }
        let reserved = old.reserved;
        let (partitions, values): (Vec<usize>, Vec<DataChunk>) = match &old.table {
            Some(table) => {
                // (groups that came in order have no hash in the table)
                let values: Vec<DataChunk> = table.scan().collect();
                let mut partitions = Vec::with_capacity(table.len());
                for chunk in &values {
                    let hashes = GroupTable::hash(chunk)?;
                    partitions.extend(hashes.into_iter().map(|hash| target.partition_of_hash(hash)));
                }
                (partitions, values)
            }
            None => {
                let mut partitions = vec![0; old.group_count];
                for (key, &group) in &old.group_ids {
                    partitions[group] = target.partition(key);
                }
                (partitions, old.group_values.chunks().cloned().collect())
            }
        };
        let values = ChunkRows::new(values, &types, false);
        let ids: Vec<u32> = values
            .chunks()
            .iter()
            .enumerate()
            .flat_map(|(chunk, rows)| (0..rows.len()).map(move |row| ChunkRows::id(chunk, row)))
            .collect();
        let all_types = self.state_types();
        // a chunk of the groups `groups`, with `columns` at their places and the others NULL
        let write = |partition: usize, groups: &[u32], mut columns: Vec<(usize, Vector)>| -> Result<()> {
            let gathered = values.gather(groups);
            let mut all: Vec<Vector> = all_types.iter().cloned().map(Vector::constant_null).collect();
            for chunk in gathered {
                for (at, column) in chunk.into_columns().into_iter().enumerate() {
                    all[at] = column;
                }
            }
            for (at, column) in columns.drain(..) {
                all[at] = column;
            }
            target.write_states(partition, &DataChunk::from_columns(all, groups.len()))
        };
        let mut by_partition: Vec<Vec<usize>> = vec![Vec::new(); AGGREGATE_PARTITIONS];
        for (group, &partition) in partitions.iter().enumerate() {
            by_partition[partition].push(group);
        }
        let mut states: Vec<Vec<AggregateState>> = old.states.into_iter().map(StateList::into_states).collect();
        let mut spilled = SpilledStates::default();
        let marker = all_types.len() - 1;
        for (partition, groups) in by_partition.iter().enumerate() {
            super::interrupt::check()?;
            let mut rows: Vec<u32> = Vec::new();
            let mut parts: Vec<Vec<Option<Vec<u8>>>> = vec![Vec::new(); states.len()];
            let mut bytes = 0;
            let end = |rows: &mut Vec<u32>, parts: &mut Vec<Vec<Option<Vec<u8>>>>| -> Result<()> {
                if rows.is_empty() {
                    return Ok(());
                }
                let mut columns = vec![(marker, Vector::constant(&Value::bigint(-1)))];
                for (i, parts) in parts.iter_mut().enumerate() {
                    let mut column = Vector::new(LogicalType::BLOB, parts.len());
                    column.set_strs(parts.iter().map(|part| part.as_deref().unwrap_or_default()));
                    for (row, _) in parts.iter().enumerate().filter(|(_, part)| part.is_none()) {
                        column.set_null(row, true);
                    }
                    columns.push((types.len() + i, column));
                    parts.clear();
                }
                write(partition, rows, columns)?;
                rows.clear();
                Ok(())
            };
            for &group in groups {
                let taken: Vec<AggregateState> = states
                    .iter_mut()
                    .zip(&self.aggregates)
                    .map(|(states, a)| std::mem::replace(&mut states[group], a.function.kind.initial_state()))
                    .collect();
                let mut from: Vec<Option<usize>> = vec![Some(0); taken.len()];
                while rows.last() != Some(&ids[group]) || from.iter().any(Option::is_some) {
                    rows.push(ids[group]);
                    for ((state, from), parts) in taken.iter().zip(&mut from).zip(&mut parts) {
                        let part = match *from {
                            Some(at) => {
                                let (part, next) = spilled.write(state, at)?;
                                *from = next;
                                bytes += part.len();
                                Some(part)
                            }
                            None => None,
                        };
                        parts.push(part);
                    }
                    if rows.len() == STANDARD_VECTOR_SIZE || bytes >= CHUNK_BYTES {
                        end(&mut rows, &mut parts)?;
                        bytes = 0;
                        if from.iter().all(Option::is_none) {
                            break;
                        }
                    }
                }
            }
            end(&mut rows, &mut parts)?;
            target.park_states(partition)?;
        }
        drop(states);
        let mut at = types.len() + self.aggregates.len();
        for (i, (aggregate, ordered)) in self.aggregates.iter().zip(old.ordered).enumerate() {
            if aggregate.order_by.is_empty() {
                continue;
            }
            if let Some(held) = ordered.into_rows() {
                let last = held.chunks()[0].column_count() - 1;
                let group_of = |id: u32| {
                    let (chunk, row) = ChunkRows::position(id);
                    held.chunks()[chunk].column(last).data::<i64>()[row] as usize
                };
                let mut rows: Vec<Vec<u32>> = vec![Vec::new(); AGGREGATE_PARTITIONS];
                for id in HeldRows::ids(&held) {
                    rows[partitions[group_of(id)]].push(id);
                }
                for (partition, rows) in rows.iter().enumerate() {
                    for rows in rows.chunks(STANDARD_VECTOR_SIZE) {
                        let groups: Vec<u32> = rows.iter().map(|&id| ids[group_of(id)]).collect();
                        for chunk in held.gather(rows) {
                            let mut columns = vec![(marker, Vector::constant(&Value::bigint(i as i64)))];
                            columns.extend(
                                chunk
                                    .into_columns()
                                    .into_iter()
                                    .take(last)
                                    .enumerate()
                                    .map(|(column, vector)| (at + column, vector)),
                            );
                            write(partition, &groups, columns)?;
                        }
                    }
                    target.park_states(partition)?;
                }
            }
            at += 1 + aggregate.children.len().min(1);
        }
        if let Some(spill) = &self.spill {
            spill.memory.release(reserved);
        }
        Ok(())
    }

    /// Combines a chunk [`Self::spill_states`] wrote into `state`.
    fn read_states(&self, chunk: &DataChunk, state: &mut AggregateSinkState) -> Result<()> {
        let set = &self.grouping_sets[0];
        let mut vectors: Vec<Vector> = self
            .groups
            .iter()
            .map(|group| Vector::constant_null(group.return_type.clone()))
            .collect();
        for (at, &group) in set.groups.iter().enumerate() {
            vectors[group] = chunk.column(at).clone();
        }
        let found = self.find_groups(set, &vectors, chunk.len(), state)?;
        let ids = found.ids();
        let marker = chunk.column(chunk.column_count() - 1).to_unified(chunk.len());
        // the rows of a chunk are all of states, or all held back by one aggregate
        let of = marker.data::<i64>()[marker.sel.get(0)];
        let mut spilled = SpilledStates::default();
        let mut at = set.groups.len() + self.aggregates.len();
        for (i, aggregate) in self.aggregates.iter().enumerate() {
            let input = aggregate.children.first().map(|child| &child.return_type);
            if of < 0 {
                let parts = chunk.column(set.groups.len() + i).to_unified(chunk.len());
                for (row, &group) in ids.iter().enumerate() {
                    if !parts.is_valid(row) {
                        continue;
                    }
                    let part = parts.str_at(row);
                    let kind = aggregate.function.kind;
                    let read = spilled.read(kind, input, part)?;
                    state.states[i].combine_at(group, read, kind)?;
                    state.bytes += input.map_or(0, |input| aggregate.function.read_bytes(input, part.len()));
                }
            }
            if aggregate.order_by.is_empty() {
                continue;
            }
            if of == i as i64 {
                let keys = chunk.column(at).to_unified(chunk.len());
                let rows: Vec<(usize, usize)> = ids.iter().copied().enumerate().collect();
                let input = input.map(|_| chunk.column(at + 1));
                state.ordered[i].append(&rows, |row| keys.str_at(row), input);
                state.bytes +=
                    Self::ordered_bytes(input, None, chunk.len(), true) + key_bytes(rows.len(), |row| keys.str_at(row));
            }
            at += 1 + usize::from(input.is_some());
        }
        Ok(())
    }

    /// What rows that ORDER BY holds back take, besides their sort keys, and while they are put in order.
    fn ordered_bytes(input: Option<&Vector>, rows: Option<&[usize]>, count: usize, grouped: bool) -> usize {
        // the key of a row; its place in the order, with what it is compared by first; and its group
        let row = 16 + 16 + if grouped { 8 } else { 0 };
        let taken = rows.map_or(count, <[usize]>::len);
        let value = input.map_or(0, |input| match input.physical_type() {
            _ if input.logical_type().is_nested() => 64,
            physical => physical.size(),
        });
        taken * (row + value) + input.map_or(0, |input| crate::function::aggregates::text_bytes(input, rows, count))
    }

    /// The partitions that rows spilled to at `target`, each with its groups in memory when
    /// threads may have put them there too.
    fn pending_partitions(
        &self,
        state: &mut AggregateSinkState,
        target: &SpillTarget,
        threads: bool,
    ) -> Result<Vec<PendingPartition>> {
        // what states are in memory still come after those in the files
        if target.has_states() {
            self.spill_states(state, target)?;
        }
        let files = target.take()?;
        let wanted: Vec<bool> = files.iter().map(|file| threads && file.is_some()).collect();
        let mut groups = self.take_partitions(state, target, &wanted)?;
        Ok(files
            .into_iter()
            .enumerate()
            .filter_map(|(partition, file)| {
                file.map(|file| PendingPartition {
                    file: Some(file),
                    rows: None,
                    level: target.level + 1,
                    groups: groups[partition].take(),
                    pieces: Vec::new(),
                    pieces_bytes: 0,
                })
            })
            .collect())
    }

    /// Aggregates a spilled partition, whose own spills join `pending`: its output, and what it took of the limit,
    /// which [`Self::release_partition`] gives back.
    fn aggregate_partition(
        &self,
        partition: PendingPartition,
        pending: &mut Vec<PendingPartition>,
    ) -> Result<(Vec<DataChunk>, usize)> {
        if self.ordered.is_some() {
            return self.aggregate_ordered_partition(partition, pending);
        }
        let set = &self.grouping_sets[0];
        let types = set.groups.iter().map(|&g| self.groups[g].return_type.clone()).collect();
        let mut state = partition
            .groups
            .unwrap_or_else(|| AggregateSinkState::new(types, &self.aggregates));
        if !partition.pieces.is_empty() {
            for mut piece in partition.pieces {
                let values = piece.take_values()?;
                let states = piece.take_states();
                let hashes = piece.take_hashes(&values)?;
                self.absorb_values(&mut state, &values, &hashes, states, None)?;
            }
            // the pieces are gone, and the table that has their groups now counts instead, from which it grows
            if let Some(spill) = &self.spill {
                let given = partition.pieces_bytes.min(spill.reserved.load(Ordering::Relaxed));
                spill.reserved.fetch_sub(given, Ordering::Relaxed);
                spill.memory.release(given);
            }
            let table_bytes = state.table.as_ref().map_or(0, GroupTable::size_in_bytes);
            state.bytes += table_bytes.saturating_sub(state.table_bytes) + self.listed_and_unlisted_bytes(&state);
            state.table_bytes = table_bytes;
            self.charge_states(&mut state, true)?;
        }
        let mut states = vec![state];
        let target = (partition.level <= MAX_AGGREGATE_SPILL_LEVEL).then(|| SpillTarget::new(partition.level));
        let file = partition
            .file
            .expect("only partitions of ordered groups come without one");
        let mut reader = file.into_reader()?;
        let of_states = self.spills_states();
        while let Some(chunk) = reader.next_chunk()? {
            if of_states {
                self.read_states(&chunk, &mut states[0])?;
                self.charge_or_spill_states(&mut states[0], target.as_ref())?;
            } else {
                self.sink_chunk(&chunk, &mut states, target.as_ref())?;
            }
        }
        drop(reader);
        let mut state = states.pop().expect("one state");
        if let Some(target) = &target {
            pending.extend(self.pending_partitions(&mut state, target, false)?);
        }
        self.finish_ordered(&mut state, 1)?;
        let mut output = Vec::new();
        self.set_output(set, &mut state, &mut output)?;
        Ok((output, state.reserved))
    }

    /// Gives back what a partition [`Self::aggregate_partition`] aggregated took of the limit, once its output is out:
    /// until then the output holds about as much, and partitions aggregated on other threads meanwhile see it.
    fn release_partition(&self, reserved: usize) {
        match &self.spill {
            Some(spill) => spill.memory.release(reserved),
            None => temporary::current().release(MemoryTag::HashTable, reserved),
        }
    }

    /// A chunk of a perfect hash aggregate of one group column whose states are by slot, where every aggregate adds
    /// its values without counting them ([`AggregateFunction::uncounted_values`]): the slot of each row worked out in
    /// one pass that checks them all, then in one more each row counted and its values added to every aggregate's
    /// sums, rather than a list of slots and a pass over it for each aggregate. False, with nothing done, otherwise.
    fn sink_slots_at_once(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        inputs: &[AggregateInput],
        count: usize,
        state: &mut AggregateSinkState,
    ) -> Result<bool> {
        use crate::function::aggregates::UncountedValues;
        if state.slots.is_none() && self.starts_dense(state)? {
            self.start_dense(state)?;
        }
        let Some(ranges) = self.slot_ranges().or_else(|| self.dense_ranges(state)) else {
            return Ok(false);
        };
        let ([range], [group]) = (ranges, set.groups.as_slice()) else {
            return Ok(false);
        };
        let plain = inputs
            .iter()
            .all(|input| input.filtered.is_none() && input.distinct.is_none() && input.order_keys.is_none());
        let column = &vectors[*group];
        if let Some(SlotState {
            ids, side: Some(side), ..
        }) = &mut state.slots
        {
            ids.resize(count.max(ids.len()), 0);
            if !slot_ids(range, column, count, &mut ids[..count]) {
                let chunk = DataChunk::from_columns(vec![column.clone()], count);
                *ids = crate::execution::group_table::perfect_hash_slots(ranges, &chunk)?;
            }
            return Ok(plain && side.add(&ids[..count], inputs.iter().map(|input| input.input.as_ref())));
        }
        if !plain
            || count > STANDARD_VECTOR_SIZE
            || column.vector_type() != pintaildb_common::vector::VectorType::Flat
            || column.validity().count_valid(count) != count
        {
            return Ok(false);
        }
        if state.slots.is_none() && state.is_fresh() {
            if self.slots_left.load(Ordering::Acquire) || !self.slots_chosen(ranges, set, vectors, count) {
                return Ok(false);
            }
            self.start_slots(ranges, state)?;
        }
        let AggregateSinkState { slots, states, .. } = state;
        let Some(slots) = slots else {
            return Ok(false);
        };
        slots.ids.resize(STANDARD_VECTOR_SIZE, 0);
        if !slot_ids(range, column, count, &mut slots.ids[..count]) {
            return Ok(false);
        }
        let slot_count = slots.rows.len();
        let mut integers = Vec::new();
        let mut narrow = Vec::new();
        let mut doubles = Vec::new();
        for ((aggregate, input), states) in self.aggregates.iter().zip(inputs).zip(states.iter_mut()) {
            match aggregate.function.uncounted_values(input.input.as_ref(), count, states) {
                Some(UncountedValues::Nothing) => {}
                Some(UncountedValues::Integers(values, sums)) if sums.len() >= slot_count => {
                    integers.push((values, sums))
                }
                Some(UncountedValues::Narrow(values, sums)) if sums.len() >= slot_count => narrow.push((values, sums)),
                Some(UncountedValues::Doubles(values, sums)) if sums.len() >= slot_count => {
                    doubles.push((values, sums))
                }
                _ => return Ok(false),
            }
        }
        // the aggregates start to lag behind the rows they count here, if they didn't yet
        for behind in &mut slots.behind {
            if behind.is_none() {
                *behind = Some(slots.rows.clone());
            }
        }
        // the slices are taken out of the lists, all as long as `rows`, so that the loops keep them in registers and
        // one check of a slot is a check for all
        let ids = &slots.ids[..count];
        let rows = slots.rows.as_mut_slice();
        let slot_count = rows.len();
        match (integers.as_mut_slice(), narrow.as_mut_slice(), doubles.as_mut_slice()) {
            ([], [(values, sums)], []) => {
                let (values, sums): (&[i64], &mut [_]) = (values, &mut sums[..slot_count]);
                for (&id, &value) in ids.iter().zip(values) {
                    let id = id as usize;
                    rows[id] += 1;
                    sums[id].sum = sums[id].sum.wrapping_add(value);
                }
            }
            ([(integers, integer_sums)], [], [(doubles, double_sums)]) => {
                let (integers, doubles): (&[i64], &[f64]) = (integers, doubles);
                let integer_sums = &mut integer_sums[..slot_count];
                let double_sums = &mut double_sums[..slot_count];
                for ((&id, &integer), &double) in ids.iter().zip(integers).zip(doubles) {
                    let id = id as usize;
                    rows[id] += 1;
                    integer_sums[id].sum += i128::from(integer);
                    double_sums[id].sum.add(double);
                }
            }
            (integers, narrow, doubles) => {
                for &id in ids {
                    rows[id as usize] += 1;
                }
                for (values, sums) in integers {
                    let (values, sums): (&[i64], &mut [_]) = (values, &mut sums[..slot_count]);
                    for (&id, &value) in ids.iter().zip(values) {
                        sums[id as usize].sum += i128::from(value);
                    }
                }
                for (values, sums) in narrow {
                    let (values, sums): (&[i64], &mut [_]) = (values, &mut sums[..slot_count]);
                    for (&id, &value) in ids.iter().zip(values) {
                        sums[id as usize].sum = sums[id as usize].sum.wrapping_add(value);
                    }
                }
                for (values, sums) in doubles {
                    let (values, sums): (&[f64], &mut [_]) = (values, &mut sums[..slot_count]);
                    for (&id, &value) in ids.iter().zip(values) {
                        sums[id as usize].sum.add(value);
                    }
                }
            }
        }
        Ok(true)
    }

    /// The group of each row of the chunk the `vectors` of the groups come from, creating
    /// groups as needed.
    fn find_groups(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        count: usize,
        state: &mut AggregateSinkState,
    ) -> Result<RowGroups> {
        if set.groups.is_empty() {
            return Ok(RowGroups::ungrouped(count));
        }
        if let Some(ranges) = self.slot_ranges().or_else(|| self.dense_ranges(state)) {
            if state.slots.is_none()
                && state.is_fresh()
                && !self.slots_left.load(Ordering::Acquire)
                && self.slots_chosen(ranges, set, vectors, count)
            {
                self.start_slots(ranges, state)?;
            }
            if let Some(slots) = &mut state.slots {
                let ids = match slots_of_one(ranges, &vectors[set.groups[0]], count, &mut slots.rows) {
                    Some(ids) => ids,
                    None => {
                        let columns = set.groups.iter().map(|&g| vectors[g].clone()).collect();
                        let chunk = DataChunk::from_columns(columns, count);
                        let found = crate::execution::group_table::perfect_hash_slots(ranges, &chunk)?;
                        if found.iter().any(|&slot| slot as usize >= slots.rows.len()) {
                            return Err(Error::new(ErrorKind::Internal, "perfect hash group outside its slots"));
                        }
                        let ids: Vec<usize> = found.into_iter().map(|slot| slot as usize).collect();
                        let rows = slots.rows.as_mut_slice();
                        for &id in &ids {
                            rows[id] += 1;
                        }
                        ids
                    }
                };
                return Ok(RowGroups::wide(ids));
            }
        }
        // keys that are constant in the chunk (the `filename` of a file scan, a function of it, a hive partition):
        // one group for all its rows, found from one row, which the aggregates take whole
        if count > 1
            && set
                .groups
                .iter()
                .all(|&g| vectors[g].vector_type() == pintaildb_common::vector::VectorType::Constant)
        {
            let one = self.find_groups_hashed(set, vectors, 1, state)?;
            return Ok(RowGroups::same(one.ids()[0], count));
        }
        self.find_groups_hashed(set, vectors, count, state)
    }

    /// [`Self::find_groups`] once the perfect hash slots are ruled out: the groups in a table, of dictionaries, or of
    /// row keys.
    fn find_groups_hashed(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        count: usize,
        state: &mut AggregateSinkState,
    ) -> Result<RowGroups> {
        // a state that has no group yet finds them in a table, when nothing needs their keys while rows come in
        if state.table.is_none()
            && state.group_count == 0
            && state.group_ids.is_empty()
            && state.ordered_keys.is_empty()
            && self.groups_in_table()
        {
            let types = state.group_values.types().to_vec();
            if GroupTable::supports(&types) {
                state.table = Some(GroupTable::new(types)?);
            }
        }
        if state.may_flush && !state.full {
            // the table grows by doubling up to there, as C++'s does (`RadixHTAdaptivity::TryGrow`): room for all of
            // them at once would sit unused on each thread of an aggregate of a few thousand groups more
            if state
                .table
                .as_ref()
                .is_some_and(|table| table.len() >= state.sink_groups)
            {
                let grown = self.grown_sink_groups(state);
                if grown.is_none() {
                    Self::maybe_skip_lookups(state);
                }
                self.flush_table(state, true)?;
                state.cycle_rows = 0;
                match grown {
                    Some(groups) => {
                        state.sink_groups = groups;
                        state.lookups_skipped_at = None;
                        if let Some(table) = state.table.as_mut() {
                            table.reserve(groups + STANDARD_VECTOR_SIZE)?;
                        }
                    }
                    // `MaybeResumeLookups`: after as many rows as before they were skipped, they are tried again
                    None => {
                        if state
                            .lookups_skipped_at
                            .is_some_and(|at| state.sink_rows - at >= LOOKUP_SAMPLE_ROWS)
                        {
                            state.lookups_skipped_at = None;
                        }
                    }
                }
            }
            state.sink_rows += count;
            state.cycle_rows += count;
        }
        let columns: Vec<&Vector> = set.groups.iter().map(|&g| &vectors[g]).collect();
        // groups of small dictionaries that are the same from chunk to chunk (a Parquet column chunk's): their
        // groups as bytes in one pass over the rows' indices, once the dictionaries' entries have theirs
        let small_dictionaries = columns
            .iter()
            .try_fold(1usize, |combinations, column| {
                let (_, child, _) = column.dictionary_hashes()?;
                combinations
                    .checked_mul(child.capacity().max(1))
                    .filter(|&c| c <= SMALL_DICTIONARY_COMBINATIONS)
            })
            .is_some();
        if small_dictionaries
            && !columns.is_empty()
            && let Some(ids) = self.find_dictionary_groups(set, vectors, &columns, count, state)?
        {
            return Ok(ids);
        }
        if let Some(table) = state.table.as_mut().filter(|_| self.perfect_hash.is_none()) {
            let groups = DataChunk::from_columns(columns.iter().map(|&column| column.clone()).collect(), count);
            if let Some((ids, new_rows)) = table.find_or_create_joined(&groups)? {
                state.group_count = table.len();
                self.add_groups(set, vectors, count, new_rows, state)?;
                if state.group_count <= usize::from(u8::MAX) {
                    return Ok(RowGroups::narrow(ids.into_iter().map(|id| id as u8).collect()));
                }
                return Ok(RowGroups::wide(ids));
            }
        }
        if let Some(ids) = self.find_dictionary_groups(set, vectors, &columns, count, state)? {
            return Ok(ids);
        }
        if let Some(table) = &mut state.table {
            let groups = DataChunk::from_columns(columns.iter().map(|&column| column.clone()).collect(), count);
            if let Some(ranges) = &self.perfect_hash {
                table.enable_direct(ranges);
            }
            let mut found = table.find_or_create_direct(&groups)?;
            if found.is_none() {
                found = table.find_or_create_learned(&groups)?;
            }
            let (ids, new_rows) = match found {
                Some(found) => found,
                // a table that put together few of the rows so far takes them as they are, for the merge to put
                // together
                None if state.lookups_skipped_at.is_some() => {
                    state.unlooked = true;
                    table.append_unlooked(&groups)?
                }
                // hashed there: of a run of rows with the same group, only the first is
                None => table.find_or_create_runs(&groups)?,
            };
            state.group_count = table.len();
            self.add_groups(set, vectors, count, new_rows, state)?;
            return Ok(RowGroups::wide(ids));
        }
        // the keys of the rows in one buffer: a row of a group there already makes no key of its own
        let keys = create_row_key_buffer(&columns, count)?;
        let mut new_rows = Vec::new();
        let mut ids = Vec::with_capacity(count);
        for row in 0..count {
            let key = keys.get(row);
            let id = match state.group_ids.get(&key) {
                Some(&id) => id,
                None => {
                    let id = state.group_count;
                    state.group_ids.insert(RowKey::from_bytes(key.0), id);
                    state.group_count += 1;
                    new_rows.push(row as u32);
                    id
                }
            };
            ids.push(id);
        }
        self.add_groups(set, vectors, count, new_rows, state)?;
        Ok(RowGroups::wide(ids))
    }

    /// Moves the groups of the table of `state` to their partitions in `parts` with their states, and starts
    /// the table again (`AbandonInternal`): their values are read out while the table is still in the caches. The
    /// groups of a table in the order of its value stay together, as a run.
    /// How many groups the table of a thread's state that just filled holds from now on, when it is to grow
    /// (`RadixHTAdaptivity::TryGrow`): the groups of its table are counted with those it gave before, and when many
    /// were the same group, each a row the merge looks up again, a table with room for all of them, or twice as
    /// many as now, takes fewer bytes than those rows, within the thread's part of the memory limit. A table that
    /// fills with new groups only stays as small as the caches.
    fn grown_sink_groups(&self, state: &mut AggregateSinkState) -> Option<usize> {
        let memory = super::temporary::current();
        let threads = memory.threads();
        if threads <= GROW_STRATEGY_THREAD_THRESHOLD || state.full {
            return None;
        }
        let table = state.table.as_ref()?;
        let groups = table.len();
        // groups in order ([`GroupTable::take_ordered`]) go to runs, which are not looked up again
        if groups == 0 || table.has_ordered() || table.hashes().len() != groups {
            return None;
        }
        let seen = state.seen_groups.get_or_insert_with(Default::default);
        for &hash in table.hashes() {
            seen.insert(hash);
        }
        let given = state.part_groups + groups;
        let distinct = ((seen.count().max(0) as f64 * (1.0 + SEEN_GROUPS_ERROR_RATE)) as usize).min(given);
        if distinct == 0 || distinct == given {
            return None;
        }
        // a group's row and states, without the entries, which grow with the table
        let entry_bytes = |groups: usize| 2 * groups * std::mem::size_of::<u64>();
        let table_bytes = table
            .size_in_bytes()
            .saturating_sub(table.capacity() * std::mem::size_of::<u64>());
        let state_bytes: usize = state.states.iter().filter_map(StateList::listed_bytes).sum();
        let row_width = (table_bytes + state_bytes) / groups;
        let current = state.sink_groups + STANDARD_VECTOR_SIZE;
        let minimum = current * 2;
        let mut next = distinct.next_power_of_two().max(minimum);
        if (given - distinct) * row_width < GROWTH_DUPLICATE_BYTES_FACTOR * entry_bytes(next) {
            return None;
        }
        // as large as the thread's part of the limit has room for, the groups it holds now counted
        let share = memory.limit() / threads;
        let held = table.size_in_bytes() + state_bytes;
        while next >= minimum && held + entry_bytes(next) + next * row_width > share {
            next /= 2;
        }
        (next >= minimum).then(|| next - STANDARD_VECTOR_SIZE)
    }

    /// Whether a thread's table that just filled, and is not to grow, takes the rows that follow as groups without
    /// looking them up (`RadixHTAdaptivity::MaybeSkipLookups`): after [`LOOKUP_SAMPLE_ROWS`] rows, when it put
    /// together fewer than [`MINIMUM_SMALL_TABLE_REDUCTION`] of those of this fill. Looking them up then costs more
    /// than what it saves the merge. Groups that came in order were not looked up either, and go to runs
    /// ([`GroupTable::take_ordered`]), which a single group without its place among them would send through the merge.
    fn maybe_skip_lookups(state: &mut AggregateSinkState) {
        let threads = super::temporary::current().threads();
        if threads <= GROW_STRATEGY_THREAD_THRESHOLD
            || state.full
            || state.lookups_skipped_at.is_some()
            || state.sink_groups != SINK_GROUPS
            || state.sink_rows < LOOKUP_SAMPLE_ROWS
            || state.cycle_rows == 0
        {
            return;
        }
        let Some(table) = state.table.as_ref().filter(|table| !table.has_ordered()) else {
            return;
        };
        let groups = table.len();
        let reduction = state.cycle_rows.saturating_sub(groups) as f64 / state.cycle_rows as f64;
        if reduction < MINIMUM_SMALL_TABLE_REDUCTION {
            state.lookups_skipped_at = Some(state.sink_rows);
        }
    }

    fn flush_table(&self, state: &mut AggregateSinkState, filled: bool) -> Result<()> {
        let Some(table) = state.table.as_mut().filter(|table| !table.is_empty()) else {
            return Ok(());
        };
        let groups = table.len();
        let listed = |lists: &[StateList]| lists.iter().filter_map(StateList::listed_bytes).sum::<usize>();
        if let Some(stretches) = table.take_ordered() {
            // a run per stretch, with its part of the states of each aggregate: packed, and the lists are then there for
            // the next groups, or as they are
            let mut by_run: Vec<Vec<RunStates>> = stretches.iter().map(|_| Vec::new()).collect();
            for states in &mut state.states {
                let ranges = stretches.iter().map(|((ids, _), _)| ids.clone());
                let packed: Option<Vec<PackedStates>> =
                    ranges.clone().map(|ids| PackedStates::of(states, ids)).collect();
                let of_runs: Vec<RunStates> = match packed {
                    Some(packed) => {
                        states.clear();
                        let packed: Vec<RunStates> = packed.into_iter().map(RunStates::Packed).collect();
                        state.bytes += packed.iter().map(RunStates::bytes).sum::<usize>();
                        packed
                    }
                    None => {
                        // (those that leave were counted as they grew, and the room of the fresh list is not yet)
                        let fresh = states.empty_like(groups);
                        state.bytes += fresh.listed_bytes().unwrap_or(0);
                        let mut left = std::mem::replace(states, fresh);
                        // from the last run, whose states are the end of the list; the first takes what is left
                        let mut lists: Vec<RunStates> = ranges
                            .rev()
                            .map(|ids| {
                                RunStates::List(match ids.start {
                                    0 => std::mem::replace(&mut left, states.empty_like(0)),
                                    start => left.split_off(start),
                                })
                            })
                            .collect();
                        lists.reverse();
                        lists
                    }
                };
                for (run, states) in by_run.iter_mut().zip(of_runs) {
                    run.push(states);
                }
            }
            let runs = stretches.into_iter().zip(by_run);
            state
                .runs
                .extend(runs.map(|(((_, range), values), states)| OrderedRun { range, values, states }));
        } else {
            // the table filled up, and fills up again as large: the lists of its next groups get room for as many from
            // the start, so that they don't grow by doubling, each time on fresh memory and with a copy
            let fresh: Vec<StateList> = state.states.iter().map(|states| states.empty_like(groups)).collect();
            // what the limit is to know of: the room of the fresh lists, which the groups that fill them don't grow,
            // and the pieces the groups are copied into, less the lists they leave (counted as they grew)
            let fresh_bytes = listed(&fresh);
            let states = std::mem::replace(&mut state.states, fresh);
            let left_bytes = listed(&states);
            // a table that fills again: the groups it gave before and its next ones go to more partitions, from
            // the next fill on as their rows are made (`RadixHTLocalSinkState::Repartition`)
            let more = merge_partitions(true);
            if filled && state.flushes > 0 && !table.has_partitions() && state.parts.len() < more {
                self.split_parts(&mut state.parts, more)?;
            }
            let partitions = match state.parts.is_empty() {
                true => merge_partitions(false),
                false => state.parts.len(),
            };
            let pieces_bytes = match table.has_partitions() {
                true => self.pieces_of_partitions(table, states, &mut state.parts),
                false => self.partition_table(table, states, &mut state.parts, partitions),
            };
            state.flushes += 1;
            state.bytes = (state.bytes + pieces_bytes + fresh_bytes).saturating_sub(left_bytes);
        }
        state.part_groups += groups;
        state.group_count = 0;
        state.dictionary_groups = None;
        // the table again without groups, as large as it got, whose growth counts from there; what the groups
        // take stays counted
        table.clear();
        // a thread's table that filled twice fills again: the rows of its groups go to their partitions from now
        // on, where they stay, rather than be copied out of it each time it fills (`PartitionedTupleData`)
        if state.may_flush && state.flushes > 1 {
            table.partition_rows(state.parts.len())?;
        }
        state.table_bytes = table.size_in_bytes();
        Ok(())
    }

    /// [`Self::partition_table`] of a table whose rows are in partitions already ([`GroupTable::partition_rows`]): a
    /// piece per partition, of the rows its groups took at the end of the partition, with their hashes and states.
    /// What the pieces hold of their own: their hashes and lists of states (the rows count with the table).
    fn pieces_of_partitions(&self, table: &GroupTable, states: Vec<StateList>, parts: &mut [Vec<PartData>]) -> usize {
        // the partitions of the table's rows, which it took when its first groups went to `parts`
        let partitions = parts.len();
        let partition_of: Vec<u32> = table
            .hashes()
            .iter()
            .map(|&hash| partition_of_hash(hash, partitions) as u32)
            .collect();
        let mut counts = vec![0usize; partitions];
        for &partition in &partition_of {
            counts[partition as usize] += 1;
        }
        let mut pieces: Vec<PartData> = counts
            .iter()
            .enumerate()
            .map(|(partition, &count)| PartData {
                values: Vec::new(),
                rows: Some(PieceRows::Pending(table.partition_len(partition) - count)),
                hashes: Vec::with_capacity(count),
                states: Vec::with_capacity(self.aggregates.len()),
                ids: Vec::with_capacity(count),
            })
            .collect();
        for (id, (&hash, &partition)) in table.hashes().iter().zip(&partition_of).enumerate() {
            let piece = &mut pieces[partition as usize];
            piece.hashes.push(hash);
            piece.ids.push(id as u32);
        }
        let bytes = piece_states(states, |id| partition_of[id] as usize, &counts, &mut pieces)
            + pieces.iter().map(PartData::id_bytes).sum::<usize>();
        for (parts, piece) in parts.iter_mut().zip(pieces) {
            if !piece.hashes.is_empty() {
                parts.push(piece);
            }
        }
        bytes
    }

    /// The rows that the groups of `state`'s table took in partitions, to the pieces of `state` that are of them: for
    /// a table without groups now, whose thread is done with it.
    fn hand_over_rows(state: &mut AggregateSinkState) {
        let Some(partitions) = state.table.as_mut().and_then(GroupTable::take_partitions) else {
            return;
        };
        for (parts, data) in state.parts.iter_mut().zip(partitions) {
            let data = Arc::new(data);
            for piece in parts.iter_mut() {
                if let Some(PieceRows::Pending(start)) = piece.rows {
                    piece.rows = Some(PieceRows::Rows(data.clone(), start));
                }
            }
        }
    }

    /// The pieces of `parts` into `partitions` partitions, a multiple of theirs: each piece's groups to the partition
    /// of their hashes, which is one of those of its own partition ([`merge_partitions`]). For pieces whose values
    /// they hold ([`Self::partition_table`]).
    fn split_parts(&self, parts: &mut Vec<Vec<PartData>>, partitions: usize) -> Result<()> {
        let few = parts.len();
        let old = std::mem::replace(parts, (0..partitions).map(|_| Vec::new()).collect());
        if few == 0 {
            return Ok(());
        }
        debug_assert_eq!(partitions % few, 0);
        let ratio = partitions / few;
        for (p, pieces) in old.into_iter().enumerate() {
            for mut piece in pieces {
                // the partition of each group among those of `p`: `p + k * few` is the `k`th
                let values = piece.take_values()?;
                let of: Vec<u32> = piece
                    .hashes
                    .iter()
                    .map(|&hash| (partition_of_hash(hash, partitions) / few) as u32)
                    .collect();
                let mut counts = vec![0usize; ratio];
                for &k in &of {
                    counts[k as usize] += 1;
                }
                let mut split: Vec<PartData> = counts
                    .iter()
                    .map(|&count| PartData {
                        values: Vec::new(),
                        rows: None,
                        hashes: Vec::with_capacity(count),
                        states: Vec::with_capacity(piece.states.len()),
                        ids: Vec::with_capacity(count),
                    })
                    .collect();
                debug_assert_eq!(piece.ids.len(), piece.hashes.len());
                for ((&hash, &id), &k) in piece.hashes.iter().zip(&piece.ids).zip(&of) {
                    split[k as usize].hashes.push(hash);
                    split[k as usize].ids.push(id);
                }
                for states in piece.states {
                    match states {
                        PieceStates::Own(states) => {
                            for (to, list) in split.iter_mut().zip(states.partition(|id| of[id] as usize, &counts)) {
                                to.states.push(PieceStates::Own(list));
                            }
                        }
                        PieceStates::Table(states) => {
                            for to in &mut split {
                                to.states.push(PieceStates::Table(states.clone()));
                            }
                        }
                        PieceStates::Packed(_) => unreachable!("pieces that wait for a file are not split"),
                    }
                }
                let mut first = 0;
                for chunk in values {
                    let of = &of[first..first + chunk.len()];
                    first += chunk.len();
                    for (k, to) in split.iter_mut().enumerate() {
                        let rows: Vec<u32> = (0..of.len() as u32)
                            .filter(|&row| of[row as usize] as usize == k)
                            .collect();
                        if rows.len() == of.len() {
                            to.values.push(chunk.clone());
                        } else if !rows.is_empty() {
                            let count = rows.len();
                            let mut slice = chunk.clone();
                            slice.slice(&SelectionVector::from_vec(rows), count);
                            to.values.push(slice);
                        }
                    }
                }
                for (k, to) in split.into_iter().enumerate() {
                    if !to.hashes.is_empty() {
                        parts[p + k * few].push(to);
                    }
                }
            }
        }
        Ok(())
    }

    /// The groups of `table`, whose states per aggregate are `states`, into `parts` by the partition of their hash:
    /// a piece per partition. What the pieces hold: their values, hashes and lists of states (the states a list
    /// doesn't size stay as they were counted).
    fn partition_table(
        &self,
        table: &GroupTable,
        states: Vec<StateList>,
        parts: &mut Vec<Vec<PartData>>,
        partitions: usize,
    ) -> usize {
        if parts.is_empty() {
            *parts = (0..partitions).map(|_| Vec::new()).collect();
        }
        debug_assert_eq!(parts.len(), partitions);
        let partition_of: Vec<u32> = table
            .hashes()
            .iter()
            .map(|&hash| partition_of_hash(hash, partitions) as u32)
            .collect();
        // each partition's lists as large as they get from the start, so that nothing is copied to grow
        let mut counts = vec![0usize; partitions];
        for &partition in &partition_of {
            counts[partition as usize] += 1;
        }
        let mut ids: Vec<Vec<usize>> = counts.iter().map(|&count| Vec::with_capacity(count)).collect();
        for (id, &partition) in partition_of.iter().enumerate() {
            ids[partition as usize].push(id);
        }
        // what this table has of each partition is a piece of its own, as large as it gets from the start: one
        // list per partition would copy the states of the tables before to grow
        let mut pieces: Vec<PartData> = ids
            .iter()
            .zip(&counts)
            .map(|(ids, &count)| {
                let mut piece = PartData {
                    values: Vec::with_capacity(count.div_ceil(STANDARD_VECTOR_SIZE)),
                    rows: None,
                    hashes: Vec::with_capacity(count),
                    states: Vec::with_capacity(self.aggregates.len()),
                    ids: ids.iter().map(|&id| id as u32).collect(),
                };
                for batch in ids.chunks(STANDARD_VECTOR_SIZE) {
                    piece.values.push(table.gather(batch));
                    piece.hashes.extend(batch.iter().map(|&id| table.hashes()[id]));
                }
                piece
            })
            .collect();
        // each piece's share of the table's rows, which its values were gathered from: measuring the values walked
        // every string of every group (2% of TPC-DS Q4's samples at 8 threads, grouped by eight string columns)
        let bytes_per_group = table.row_bytes() / table.len().max(1);
        let bytes = piece_states(states, |id| partition_of[id] as usize, &counts, &mut pieces)
            + pieces
                .iter()
                .map(|piece| piece.hashes.len() * bytes_per_group + piece.id_bytes())
                .sum::<usize>();
        for (parts, piece) in parts.iter_mut().zip(pieces) {
            if !piece.hashes.is_empty() {
                parts.push(piece);
            }
        }
        bytes
    }

    /// Whether the groups of a state can be found in a [`GroupTable`] while rows come in: one grouping set, and
    /// aggregates that keep nothing by key apart (DISTINCT). The rows ORDER BY holds back have the number of their group,
    /// which goes to files with them when they are states ([`Self::spill_states`]), not where rows of new groups do.
    fn groups_in_table(&self) -> bool {
        self.grouping_sets.len() == 1
            && !self.grouping_sets[0].groups.is_empty()
            && self.aggregates.iter().all(|a| !a.distinct)
            && (self.partitioned_merge() || self.spill.is_none() || self.spills_states())
    }

    /// The values of the groups that rows `new_rows` of `vectors` made, and room for their states.
    fn add_groups(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        count: usize,
        new_rows: Vec<u32>,
        state: &mut AggregateSinkState,
    ) -> Result<()> {
        if new_rows.is_empty() {
            return Ok(());
        }
        let new_count = new_rows.len();
        if let Some(table) = &state.table {
            // a table holds the values of its groups itself: what it grew by, and the states. Lists of counts and
            // sums say what they take; for the others, an estimate per group
            let size = table.size_in_bytes();
            let listed_before: usize = state.states.iter().filter_map(StateList::listed_bytes).sum();
            // a thread's table that got this far fills up, as most do once they pass a chunk of groups: its lists
            // take room for all the groups it holds before it goes out now, where doubling them up to there copied
            // each one five times more (TPC-DS Q78 at 8 threads: 118 MB of sums copied per run). After a flush the
            // fresh lists have that room already
            let [early, late] = SIZED_LIST_FROM;
            if state.may_flush
                && !state.full
                && state.group_count > early
                && (state.group_count > late || Self::lists_take_little(state))
            {
                for states in &mut state.states {
                    if states.capacity() < state.sink_groups {
                        states.reserve_exact(state.sink_groups + STANDARD_VECTOR_SIZE - states.len());
                    }
                }
            }
            for (states, aggregate) in state.states.iter_mut().zip(&self.aggregates) {
                states.resize(state.group_count, aggregate.function.kind);
            }
            let listed_after: usize = state.states.iter().filter_map(StateList::listed_bytes).sum();
            let unlisted: usize = self
                .aggregates
                .iter()
                .zip(&state.states)
                .filter(|(_, states)| states.listed_bytes().is_none())
                .map(|(aggregate, _)| self.state_bytes_of(aggregate))
                .sum();
            state.bytes += size.saturating_sub(state.table_bytes)
                + listed_after.saturating_sub(listed_before)
                + new_count * unlisted;
            state.table_bytes = size;
            if self.spill.is_none() {
                check_buffered_rows(state.group_values.types(), table.len())?;
            }
        } else {
            let columns = set.groups.iter().map(|&g| vectors[g].clone()).collect();
            let mut values = DataChunk::from_columns(columns, count);
            values.slice(&SelectionVector::from_vec(new_rows), new_count);
            state.bytes += temporary::estimated_bytes(&values) + new_count * self.bytes_per_group();
            state.group_values.append(&values);
            if self.spill.is_none() {
                check_buffered(&state.group_values)?;
            }
        }
        for (states, aggregate) in state.states.iter_mut().zip(&self.aggregates) {
            states.resize(state.group_count, aggregate.function.kind);
        }
        Ok(())
    }

    /// The groups of the rows whose combinations of the dictionaries `ids`, of which there are `combinations`, are
    /// `codes`: looked up in the table only for the combinations that no earlier chunk of these dictionaries had, which
    /// most rows of a later one are not of.
    fn add_dictionary_groups(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        columns: &[&Vector],
        (ids, combinations): (&[u64], usize),
        codes: &[u32],
        state: &mut AggregateSinkState,
    ) -> Result<RowGroups> {
        let mut map = match state.dictionary_groups.take() {
            Some((known, map)) if known == ids => map,
            _ => vec![u32::MAX; combinations.max(SMALL_DICTIONARY_COMBINATIONS)],
        };
        let known = state.group_count;
        let mut representatives: Vec<u32> = Vec::new();
        for (row, &code) in codes.iter().enumerate() {
            let group = &mut map[code as usize];
            if *group as usize >= known && *group != NEW_DICTIONARY_GROUP {
                *group = NEW_DICTIONARY_GROUP;
                representatives.push(row as u32);
            }
        }
        if let Some(table) = state.table.as_mut().filter(|_| !representatives.is_empty()) {
            let selection = SelectionVector::from_vec(representatives.clone());
            let sliced = columns
                .iter()
                .map(|&column| {
                    let mut column = column.clone();
                    column.slice(&selection, representatives.len());
                    column
                })
                .collect();
            let groups = DataChunk::from_columns(sliced, representatives.len());
            let hashes = GroupTable::hash(&groups)?;
            let (found, new) = table.find_or_create(&groups, &hashes)?;
            state.group_count = table.len();
            for (&row, group) in representatives.iter().zip(found) {
                map[codes[row as usize] as usize] = group as u32;
            }
            let new_rows = new.into_iter().map(|index| representatives[index as usize]).collect();
            self.add_groups(set, vectors, codes.len(), new_rows, state)?;
        }
        let groups = RowGroups::wide(codes.iter().map(|&code| map[code as usize] as usize).collect());
        state.dictionary_groups = Some((ids.to_vec(), map));
        Ok(groups)
    }

    /// [`Self::find_groups`] when every group column is a dictionary vector of a small dictionary
    /// (a string column read from its file): the entries of the dictionaries a row has name its group,
    /// so each combination in the chunk is looked up once, and the rows find theirs in a table.
    fn find_dictionary_groups(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        columns: &[&Vector],
        count: usize,
        state: &mut AggregateSinkState,
    ) -> Result<Option<RowGroups>> {
        const MAX_COMBINATIONS: usize = 1 << 16;
        let mut dictionaries = Vec::with_capacity(columns.len());
        let mut combinations = 1usize;
        for column in columns {
            let Some((sel, child)) = column.dictionary() else {
                return Ok(None);
            };
            if child.vector_type() != pintaildb_common::vector::VectorType::Flat {
                return Ok(None);
            }
            let entries = child.capacity().max(1);
            combinations = match combinations.checked_mul(entries) {
                Some(c) if c <= MAX_COMBINATIONS => c,
                _ => return Ok(None),
            };
            dictionaries.push((sel, entries));
        }
        // the dictionaries as the same as those of an earlier chunk, whose combinations' groups are known
        let ids: Option<Vec<u64>> = columns
            .iter()
            .map(|column| column.dictionary_hashes().map(|(_, _, hashes)| hashes.id()))
            .collect::<Option<_>>()
            .filter(|_| !state.full);
        if let Some(ids) = &ids
            && let Some((known, map)) = &state.dictionary_groups
            && known == ids
            && let Some(groups) = known_dictionary_groups(&dictionaries, map, count, state.group_count)
        {
            return Ok(Some(groups));
        }
        // the combination of each row, and the first row of each combination
        let few = (combinations <= FewCodes::MAX)
            .then(|| FewCodes::new(&dictionaries, count))
            .flatten();
        let mut codes = vec![0u32; if few.is_some() { 0 } else { count }];
        for (sel, entries) in dictionaries.iter().filter(|_| few.is_none()) {
            let entries = *entries as u32;
            match sel.indices() {
                // the indices read as a slice, not matched on the kind of selection row by row
                Some(indices) => {
                    for (code, &index) in codes.iter_mut().zip(&indices[..count]) {
                        *code = *code * entries + index;
                    }
                }
                None => {
                    for (row, code) in codes.iter_mut().enumerate() {
                        *code = *code * entries + sel.get(row) as u32;
                    }
                }
            }
        }
        if let Some(ids) = &ids
            && few.is_none()
            && state.table.is_some()
            && state.group_count < NEW_DICTIONARY_GROUP as usize - count
        {
            return self
                .add_dictionary_groups(set, vectors, columns, (ids, combinations), &codes, state)
                .map(Some);
        }
        let representatives = match &few {
            Some(few) => few.first_rows(),
            None => {
                let mut first_row = vec![u32::MAX; combinations];
                let mut representatives = Vec::new();
                for (row, &code) in codes.iter().enumerate() {
                    if first_row[code as usize] == u32::MAX {
                        first_row[code as usize] = row as u32;
                        representatives.push(row as u32);
                    }
                }
                representatives
            }
        };
        let code_of = |row: u32| match &few {
            Some(few) => usize::from(few.codes[row as usize]),
            None => codes[row as usize] as usize,
        };
        // the groups of the combinations, as the rows that have them find theirs
        let mut sliced: Vec<Vector> = columns.iter().map(|c| (*c).clone()).collect();
        let selection = SelectionVector::from_vec(representatives.clone());
        for vector in &mut sliced {
            vector.slice(&selection, representatives.len());
        }
        let mut group_of = vec![0usize; combinations];
        let mut new_rows = Vec::new();
        if let Some(table) = &mut state.table {
            // a state whose groups are in a table finds those of the combinations there too
            let groups = DataChunk::from_columns(sliced, representatives.len());
            let hashes = GroupTable::hash(&groups)?;
            let (ids, new) = table.find_or_create(&groups, &hashes)?;
            state.group_count = table.len();
            for (&row, id) in representatives.iter().zip(ids) {
                group_of[code_of(row)] = id;
            }
            new_rows.extend(new.into_iter().map(|index| representatives[index as usize]));
        } else {
            let references: Vec<&Vector> = sliced.iter().collect();
            let keys = create_row_keys(&references, representatives.len())?;
            for (&row, key) in representatives.iter().zip(keys) {
                let next = state.group_count;
                let id = *state.group_ids.entry(key).or_insert(next);
                if id == next {
                    state.group_count += 1;
                    new_rows.push(row);
                }
                group_of[code_of(row)] = id;
            }
        }
        self.add_groups(set, vectors, count, new_rows, state)?;
        if let Some(ids) = ids
            && state.group_count < u32::MAX as usize
        {
            // the combinations of small dictionaries in a table of them all, which [`known_dictionary_groups`] reads
            // without bounds checks
            let size = if combinations <= SMALL_DICTIONARY_COMBINATIONS {
                SMALL_DICTIONARY_COMBINATIONS
            } else {
                combinations
            };
            let map = match &mut state.dictionary_groups {
                Some((known, map)) if *known == ids => map,
                slot => &mut slot.insert((ids, vec![u32::MAX; size])).1,
            };
            for &row in &representatives {
                let code = code_of(row);
                map[code] = group_of[code] as u32;
            }
        }
        // of few groups, each row's as a byte, which is what adding a chunk's values by group reads
        if state.group_count <= usize::from(u8::MAX) {
            let group_of: Vec<u8> = group_of.iter().map(|&id| id as u8).collect();
            if let Some(few) = &few {
                return Ok(Some(RowGroups::narrow(few.ids(&representatives, &group_of))));
            }
            return Ok(Some(RowGroups::narrow(
                codes.into_iter().map(|code| group_of[code as usize]).collect(),
            )));
        }
        Ok(Some(RowGroups::wide(
            (0..count as u32).map(|row| group_of[code_of(row)]).collect(),
        )))
    }

    /// What `aggregate` reads from a chunk. `rows` are those its condition lets through, where they are known.
    fn aggregate_input(
        aggregate: &BoundAggregate,
        chunk: &DataChunk,
        rows: Option<Vec<usize>>,
    ) -> Result<AggregateInput> {
        let rows_of = |condition: &BoundExpr, known: Option<Vec<usize>>| -> Result<Vec<usize>> {
            if let Some(rows) = known {
                return Ok(rows);
            }
            let (sel, count) = select(condition, chunk)?;
            Ok((0..count).map(|r| sel.get(r)).collect())
        };
        if let Some((when, column)) = case_of_column(aggregate) {
            // `CASE WHEN c THEN x END` of a column, to an aggregate that skips NULLs: the column, of the rows where `c`
            // holds
            return Ok(AggregateInput {
                filtered: Some(rows_of(when, rows)?),
                input: Some(execute(column, chunk)?),
                distinct: None,
                order_keys: None,
                kept: Default::default(),
            });
        }
        let filtered = aggregate
            .filter
            .as_ref()
            .map(|filter| rows_of(filter, rows))
            .transpose()?;
        let input = aggregate.children.first().map(|c| execute(c, chunk)).transpose()?;
        let distinct_input = match (&aggregate.distinct_key, aggregate.children.first(), &input) {
            // the shared input of `MultiStageAggregateRewriter`: a volatile argument is evaluated once per row, and
            // the key is computed from its values
            (Some(key), Some(child), Some(values)) if child.is_volatile() => {
                let mut over_values = key.clone();
                if replace_subtree(&mut over_values, child) {
                    let values = DataChunk::from_columns(vec![values.clone()], chunk.len());
                    Some(execute(&over_values, &values)?)
                } else {
                    Some(execute(key, chunk)?)
                }
            }
            (Some(key), ..) => Some(execute(key, chunk)?),
            _ => None,
        };
        let order_vectors = aggregate
            .order_by
            .iter()
            .map(|(expr, _)| execute(expr, chunk))
            .collect::<Result<Vec<_>>>()?;
        let distinct = match distinct_input.as_ref().or(input.as_ref()) {
            Some(values) if aggregate.distinct => {
                let others = aggregate.distinct_order.iter().map(|&at| &order_vectors[at]);
                Some(DistinctInput {
                    columns: std::iter::once(values).chain(others).cloned().collect(),
                })
            }
            _ => None,
        };
        let order_keys = if aggregate.order_by.is_empty() {
            None
        } else {
            let columns: Vec<(&Vector, OrderModifiers)> = order_vectors
                .iter()
                .zip(&aggregate.order_by)
                .map(|(vector, (_, modifiers))| (vector, *modifiers))
                .collect();
            let mut keys = SortKeys::default();
            keys.append(&columns, chunk.len())?;
            Some(keys)
        };
        Ok(AggregateInput {
            filtered,
            input,
            distinct,
            order_keys,
            kept: Default::default(),
        })
    }

    /// The rows of a grouping set: its groups, NULL for the others, then the aggregates and the
    /// results of the GROUPING calls.
    fn set_output(&self, set: &GroupingSet, state: &mut AggregateSinkState, output: &mut Vec<DataChunk>) -> Result<()> {
        match &state.table {
            Some(table) => self.set_output_of(set, &mut state.states, table.scan().map(GroupValues::Chunk), output),
            None => self.set_output_of(
                set,
                &mut state.states,
                state.group_values.chunks().cloned().map(GroupValues::Chunk),
                output,
            ),
        }
    }

    /// [`Self::set_output`] of the states `states`, which are not needed afterwards, of groups that have the values
    /// `values`, in the order of their ids.
    fn set_output_of(
        &self,
        set: &GroupingSet,
        states: &mut [StateList],
        values: impl Iterator<Item = GroupValues>,
        output: &mut Vec<DataChunk>,
    ) -> Result<()> {
        let mut finalize = |group: usize, count: usize| -> Result<Vec<Vector>> {
            self.aggregates
                .iter()
                .zip(states.iter_mut())
                .map(|(aggregate, states)| {
                    let mut column = Vector::new(aggregate.return_type.clone(), count);
                    let input = aggregate.children.first().map(|c| &c.return_type);
                    aggregate.function.finish_list_into(
                        states,
                        group..group + count,
                        &aggregate.return_type,
                        input,
                        &mut column,
                        &FinishHelp,
                    )?;
                    Ok(column)
                })
                .collect()
        };
        let mut row_chunk = |group_columns: &[Vector], group: usize, count: usize| -> Result<DataChunk> {
            let mut columns: Vec<Vector> = self
                .groups
                .iter()
                .enumerate()
                .map(|(i, expr)| match set.groups.iter().position(|&g| g == i) {
                    Some(position) => group_columns[position].clone(),
                    None => Vector::constant_null(expr.return_type.clone()),
                })
                .collect();
            columns.extend(finalize(group, count)?);
            columns.extend(set.grouping_values.iter().map(|&v| Vector::constant(&Value::bigint(v))));
            Ok(DataChunk::from_columns(columns, count))
        };
        if set.groups.is_empty() {
            output.push(row_chunk(&[], 0, 1)?);
            return Ok(());
        }
        // the values come a chunk per part of a merge (one per thread and partition), most of them small: they go
        // together into chunks of a vector each, as C++ scans the rows of its table, so that what reads the output
        // works on whole vectors
        // rows of the threads' partitions are gathered straight into the chunks of the output
        let mut start = 0;
        let mut pending: Option<DataChunk> = None;
        for values in values {
            let count = values.len();
            if pending.is_none() && count >= STANDARD_VECTOR_SIZE {
                let chunk = values.into_chunk();
                output.push(row_chunk(chunk.columns(), start, count)?);
                start += count;
                continue;
            }
            let mut from = 0;
            while from < count {
                let buffer =
                    pending.get_or_insert_with(|| DataChunk::with_capacity(&values.types(), STANDARD_VECTOR_SIZE));
                let at = buffer.len();
                let take = (STANDARD_VECTOR_SIZE - at).min(count - from);
                values.copy_into(from, take, buffer, at);
                buffer.set_len(at + take);
                from += take;
                if at + take == STANDARD_VECTOR_SIZE {
                    let full = pending.take().expect("filled above");
                    output.push(row_chunk(full.columns(), start, STANDARD_VECTOR_SIZE)?);
                    start += STANDARD_VECTOR_SIZE;
                }
            }
        }
        if let Some(rest) = pending {
            output.push(row_chunk(rest.columns(), start, rest.len())?);
        }
        Ok(())
    }
}

impl PhysicalOperator for PhysicalAggregate {
    /// `PhysicalHashAggregate`, `PhysicalPerfectHashAggregate` and `PhysicalUngroupedAggregate`
    fn external_input(&self) -> ExternalInput {
        // (rows pushed from the threads of a CTE or of the branches of a UNION come in no order)
        if self.partitioned || self.merges_in_order() || self.makes_digests() || self.ordered.is_some() {
            ExternalInput::Unsupported
        } else {
            ExternalInput::Pipelined
        }
    }
    fn name(&self) -> &'static str {
        if self.groups.is_empty() && self.grouping_sets.len() == 1 {
            "UNGROUPED_AGGREGATE"
        } else if self.partitioned {
            "PARTITIONED_AGGREGATE"
        } else if self.perfect_hash.is_some() {
            "PERFECT_HASH_GROUP_BY"
        } else {
            "HASH_GROUP_BY"
        }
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        if let Some(ordered) = &self.ordered {
            return self.sink_ordered(ordered, chunk);
        }
        let mut states = self.state.lock();
        self.sink_chunk(chunk, &mut states, self.spill.as_ref().map(|s| &s.target))
    }
    fn parallel_sink(&self) -> bool {
        use crate::function::aggregates::AggregateKind::{AnyValue, First, Last};
        if self.ordered.is_some() {
            return true;
        }
        let in_order = self.merges_in_order();
        self.grouping_sets.len() == 1
            && self.groups.iter().all(parallel_expression)
            && self.aggregates.iter().all(|a| {
                !a.distinct
                    && a.order_by.is_empty()
                    // `combine_aggr` keeps its states and combines them at the end, which threads can each keep
                    // a part of: the states it is planned for combine in any order (`CanCombineAggregateState`)
                    && (a.function.kind.is_order_independent()
                        || a.function.is_order_independent_user()
                        || (self.has_few_groups()
                            && a.children.first().is_some_and(|input| a.function.splits_exactly(&input.return_type)))
                        // `arg_min` and `arg_max` of groups: a thread's best row of a group, the better of them kept,
                        // as C++'s threads combine `ArgMinMaxState`s
                        || (a.function.kind.keeps_best_row() && (in_order || !self.groups.is_empty()))
                        || (in_order && (matches!(a.function.kind, First | Last | AnyValue) || Self::lists_in_parts(a)))
                        || self.makes_digest(a)
                        || a.function.kind
                            == crate::function::aggregates::AggregateKind::Holistic(
                                crate::function::holistic::Holistic::CombineAggr,
                            ))
                    && a.children.iter().all(parallel_expression)
                    && a.filter.as_ref().is_none_or(parallel_expression)
            })
    }
    fn local_sink_state(&self) -> LocalSinkState {
        if let Some(ordered) = &self.ordered {
            let started = self
                .start_ordered(ordered)
                .and_then(|()| ordered.start_thread(&InOrder(self)));
            // (a failure is told with the first rows, as there is no other way from here)
            return Box::new(started.map(|()| ordered.collect()));
        }
        let mut states: Vec<AggregateSinkState> = self
            .grouping_sets
            .iter()
            .map(|set| {
                let types = set.groups.iter().map(|&g| self.groups[g].return_type.clone()).collect();
                let mut state = AggregateSinkState::new(types, &self.aggregates);
                // (states that keep values stay in the table, from which they go to files when there is no more room)
                state.may_flush = !self.keeps_values();
                state
            })
            .collect();
        if let Some(spill) = &self.spill {
            spill.threads.store(true, Ordering::Relaxed);
        }
        if self.merges_in_order() {
            self.morsels.lock().start_thread();
        }
        for (i, digest) in self.digests() {
            // it goes on from the rows of an earlier pipeline, if there was one
            digest.start_thread(|| {
                let mut states = self.state.lock();
                let state = states[0].states[i].states_mut().first_mut()?;
                match std::mem::replace(state, self.aggregates[i].function.kind.initial_state()) {
                    AggregateState::Folding(folding) => Some(*folding),
                    before => {
                        *state = before;
                        None
                    }
                }
            });
        }
        self.collect_for_digests(&mut states[0]);
        Box::new(states)
    }
    fn sink_local(&self, local: &mut LocalSinkState, _batch: usize, chunk: &DataChunk) -> Result<()> {
        if self.ordered.is_some() {
            return morsel_of(local)?.add(&self.narrow(chunk), &InOrder(self), AGGREGATE_PARTITIONS);
        }
        let states: &mut Vec<AggregateSinkState> = local.downcast_mut().expect("aggregate local state");
        self.sink_chunk(chunk, states, self.spill.as_ref().map(|s| &s.target))?;
        self.count_collected(&mut states[0])
    }
    fn pause_local(&self, _local: &mut LocalSinkState) -> bool {
        self.digests().any(|(_, digest)| digest.is_behind())
            || self.ordered.as_ref().is_some_and(OrderedPartitions::is_behind)
    }
    fn wait_resume(&self) -> Result<()> {
        self.digests().for_each(|(_, digest)| digest.resume());
        if let Some(ordered) = &self.ordered {
            ordered.resume();
        }
        Ok(())
    }
    fn morsel_taken_local(&self, local: &mut LocalSinkState, left: usize) {
        // (a sink that keeps rows by morsel has another state)
        let Some(states) = local.downcast_mut::<Vec<AggregateSinkState>>() else {
            return;
        };
        for state in states {
            state.morsels = Some(match state.morsels {
                None => Morsels {
                    left,
                    done: 0,
                    done_rows: 0,
                },
                Some(before) => Morsels {
                    left,
                    done: before.done + 1,
                    done_rows: state.sink_rows,
                },
            });
        }
    }
    fn batch_done_local(&self, local: &mut LocalSinkState, batch: usize) -> Result<()> {
        if let Some(ordered) = &self.ordered {
            let morsel = std::mem::replace(morsel_of(local)?, ordered.collect());
            return ordered.done(batch, morsel, &InOrder(self));
        }
        // the groups of the next morsel are not known to go on from those of this one
        let states: &mut Vec<AggregateSinkState> = local.downcast_mut().expect("aggregate local state");
        self.give_collected(&mut states[0], batch)?;
        if self.merges_in_order() {
            let mut morsel = std::mem::replace(&mut states[0], AggregateSinkState::new(Vec::new(), &self.aggregates));
            for (aggregate, states) in self.aggregates.iter().zip(&mut morsel.states) {
                if Self::lists_in_parts(aggregate) {
                    states.states_mut().iter_mut().for_each(AggregateState::start_parts);
                }
            }
            self.collect_for_digests(&mut states[0]);
            return self
                .morsels
                .lock()
                .done(batch, morsel, |state, next| self.merge_groups(state, next));
        }
        self.collect_for_digests(&mut states[0]);
        for table in states.iter_mut().filter_map(|state| state.table.as_mut()) {
            table.cut();
        }
        Ok(())
    }
    fn combine_local(&self, mut local: LocalSinkState) -> Result<()> {
        if let Some(ordered) = &self.ordered {
            // (the rows of each of its morsels went to the partitions)
            morsel_of(&mut local)?;
            return ordered.end_thread(&InOrder(self));
        }
        let mut local = *local
            .downcast::<Vec<AggregateSinkState>>()
            .expect("aggregate local state");
        for (i, digest) in self.digests() {
            // the values of each of its morsels went to the digest
            local[0].states[i] = StateList::States(vec![self.aggregates[i].function.kind.initial_state()]);
            if let Some(folding) = digest.end_thread()? {
                self.state.lock()[0].states[i] = StateList::States(vec![AggregateState::Folding(Box::new(folding))]);
            }
        }
        if self.merges_in_order() {
            // each of its morsels is done and went to the others
            let morsels = self.morsels.lock().end_thread();
            return self.merge_morsels(morsels);
        }
        for state in &mut local {
            self.flush_entries(state)?;
        }
        for (shared, mut rows) in local.iter_mut().filter_map(|state| state.shared.take()) {
            shared.flush(&mut rows);
        }
        // of an aggregate by slots, a thread that sank no rows has nothing to give
        if local.len() == 1 && local[0].slots.is_none() && local[0].is_fresh() && self.slot_ranges().is_some() {
            return Ok(());
        }
        if local.len() == 1 && self.dense_ranges(&local[0]).is_some() {
            let mut local = local.pop().expect("one state");
            if let Some(slots) = &mut local.slots {
                slots.settle_all(&mut local.states)?;
            }
            self.locals.lock().push(local);
            return Ok(());
        }
        if local.len() == 1 && local[0].slots.is_some() {
            let mut states = self.state.lock();
            if !self.slots_left.load(Ordering::Acquire) {
                let local = local.pop().expect("one state");
                return self.combine_slots(&mut states[0], local);
            }
            drop(states);
            self.leave_slots(&mut local[0])?;
        }
        // once a thread wrote states to files, those of the others follow, each written by its thread
        if let Some(spill) = &self.spill
            && local.len() == 1
            && self.spills_states()
            && spill.target.has_states()
        {
            if !local[0].is_fresh() {
                self.spill_states(&mut local[0], &spill.target)?;
            }
            return Ok(());
        }
        // a state that never spilled waits for the others, to be put together by partition; so does one that spilled,
        // when its groups are in a table: they then wait in their pieces for the partitions they are of
        // ([`Self::finish_spilled_threads`]), rather than all go into one table, as large as the memory they took again
        if self.partitioned_merge() && local.len() == 1 && (!local[0].full || self.spills_by_hash()) {
            // its groups go to their partitions here, on its thread; its table gets no more of them, so its rows,
            // entries and lists go now rather than wait, emptied, for the end of the query (the strings stay with the
            // values in the partitions)
            self.flush_table(&mut local[0], false)?;
            Self::hand_over_rows(&mut local[0]);
            local[0].table = None;
            self.locals.lock().push(local.remove(0));
            return Ok(());
        }
        self.merged_locals.store(true, Ordering::Relaxed);
        let mut states = self.state.lock();
        for (state, local) in states.iter_mut().zip(local) {
            self.merge_groups(state, local)?;
        }
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        if let Some(ordered) = &self.ordered {
            let written = self.spill.as_ref().is_some_and(|spill| spill.target.has_states());
            if written {
                if !ordered.is_started()
                    && let Some(spill) = &self.spill
                {
                    self.spill_states(&mut self.state.lock()[0], &spill.target)?;
                }
                self.start_ordered(ordered)?;
            }
            if written || ordered.is_started() {
                return self.finish_ordered_groups(ordered);
            }
        }
        // (not locked while threads work on them)
        let mut states = std::mem::take(&mut *self.state.lock());
        let done = self.finish_states(&mut states);
        *self.state.lock() = states;
        done
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    /// `RadixPartitionedHashTable::GetData` on threads: the chunks the aggregate put out, a morsel each, so that what
    /// reads them (a filter, a join's build, another aggregate) runs on threads too. Of an aggregate that spilled,
    /// each partition is a morsel as well, aggregated by the thread that takes it (C++'s tasks per partition): the
    /// partitions threads aggregate at once share the operator's part of the limit, and one that gets no room spills
    /// again. Few chunks are not worth the threads: those stay one source.
    fn parallel_source(&self) -> Option<(SharedSourceState, usize)> {
        const PARALLEL_OUTPUT_CHUNKS: usize = 8;
        if let Some(spill) = self
            .spill
            .as_ref()
            .filter(|spill| spill.spilled.load(Ordering::Relaxed))
        {
            let output = std::mem::take(&mut *self.output.lock());
            let pending = std::mem::take(&mut *spill.pending.lock());
            let count = output.len() + pending.len();
            let source = SpilledOutput {
                output: output.into_iter().map(|chunk| Mutex::new(Some(chunk))).collect(),
                pending: pending
                    .into_iter()
                    .map(|partition| Mutex::new(Some(partition)))
                    .collect(),
            };
            return Some((Box::new(source), count));
        }
        let mut output = self.output.lock();
        if output.len() < PARALLEL_OUTPUT_CHUNKS {
            return None;
        }
        let chunks = std::mem::take(&mut *output);
        let count = chunks.len();
        Some((Box::new(chunks), count))
    }
    fn parallel_chunk(&self, state: &SharedSourceState, index: usize) -> Result<Option<DataChunk>> {
        let chunks = state.downcast_ref::<Vec<DataChunk>>().expect("aggregate output chunks");
        Ok(chunks.get(index).cloned())
    }
    fn parallel_chunks(
        &self,
        state: &SharedSourceState,
        index: usize,
        emit: &mut dyn FnMut(DataChunk) -> Result<()>,
    ) -> Result<()> {
        let Some(spilled) = state.downcast_ref::<SpilledOutput>() else {
            return match self.parallel_chunk(state, index)? {
                Some(chunk) => emit(chunk),
                None => Ok(()),
            };
        };
        if let Some(chunk) = spilled.output.get(index) {
            return match chunk.lock().take() {
                Some(chunk) => emit(chunk),
                None => Ok(()),
            };
        }
        let Some(partition) = spilled.pending[index - spilled.output.len()].lock().take() else {
            return Ok(());
        };
        // the partition, and the partitions it spills into again, on this thread
        let mut partitions = vec![partition];
        while let Some(partition) = partitions.pop() {
            let (chunks, reserved) = self.aggregate_partition(partition, &mut partitions)?;
            let emitted = chunks.into_iter().try_for_each(&mut *emit);
            self.release_partition(reserved);
            emitted?;
        }
        Ok(())
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let next = state.downcast_mut::<usize>().expect("aggregate scan state");
        let mut output = self.output.lock();
        let Some(spill) = self
            .spill
            .as_ref()
            .filter(|spill| spill.spilled.load(Ordering::Relaxed))
        else {
            let chunk = output.get(*next).cloned();
            *next += 1;
            return Ok(chunk);
        };
        // spilled output is taken as it goes, so that it is not all in memory at once
        loop {
            if *next < output.len() {
                *next += 1;
                return Ok(Some(std::mem::replace(
                    &mut output[*next - 1],
                    DataChunk::from_columns(Vec::new(), 0),
                )));
            }
            let mut pending = spill.pending.lock();
            let Some(partition) = pending.pop() else {
                return Ok(None);
            };
            let (chunks, reserved) = self.aggregate_partition(partition, &mut pending)?;
            self.release_partition(reserved);
            output.extend(chunks);
        }
    }
}

/// The rows a thread of an aggregate that takes them in order has of its morsel.
fn morsel_of(local: &mut LocalSinkState) -> Result<&mut Morsel> {
    let morsel: &mut Result<Morsel> = local.downcast_mut().expect("aggregate local state");
    morsel.as_mut().map_err(|error| error.clone())
}

/// An aggregate whose partitions take the rows of the input in order.
struct InOrder<'a>(&'a PhysicalAggregate);

impl Partitions for InOrder<'_> {
    type State = OrderedGroups;

    fn partitions_of(&self, chunk: &DataChunk) -> Result<Vec<u8>> {
        let target = self.0.spill.as_ref().map(|spill| &spill.target);
        let target = target.ok_or_else(|| Error::new(ErrorKind::Internal, "ordered groups that can't spill"))?;
        self.0.partitions_at(chunk, target)
    }

    fn add(&self, partition: usize, groups: &mut OrderedGroups, chunk: &DataChunk) -> Result<()> {
        let target = self.0.spill.as_ref().map(|spill| &spill.target);
        match target.filter(|_| groups.spilled) {
            Some(target) => target.write(partition, chunk),
            None => self.0.add_ordered(groups, chunk, target),
        }
    }
}

/// The slots of a perfect hash aggregate of one group column, `column`, of `slots` slots, when its rows lie as they are
/// and none is NULL: the value's offset from the minimum plus one, in one loop that checks the range of all rows
/// together. `None` otherwise, and when a value is out of its range, for the general way to find, or fail.
fn slots_of_one(ranges: &[PerfectHashGroup], column: &Vector, count: usize, rows: &mut [u64]) -> Option<Vec<usize>> {
    let [range] = ranges else {
        return None;
    };
    let format = column.to_unified(count);
    if !matches!(format.sel, SelectionVector::Identity) || format.validity.count_valid(count) != count {
        return None;
    }
    // values `min` to `min + slots - 2` have slots 1 to `slots - 1`: the slot is the value less `min - 1`. In one pass
    // each row's slot is worked out and counted; a value out of range, with slot 0 or one past the last, is counted
    // nowhere, and its chunk's counts are taken back after
    let before = i64::try_from(range.min).ok()?.checked_sub(1)?;
    let last = (rows.len() - 1) as u64;
    let mut ids = Vec::with_capacity(count);
    let mut outside = false;
    macro_rules! ids {
        ($t:ty) => {
            ids.extend(format.data::<$t>()[..count].iter().map(|&value| {
                let id = (value as i64).wrapping_sub(before) as u64;
                match rows.get_mut(id as usize) {
                    Some(row) if id != 0 => *row += 1,
                    _ => outside = true,
                }
                id as usize
            }))
        };
    }
    use pintaildb_common::types::PhysicalType;
    match column.logical_type().physical_type() {
        PhysicalType::Int8 => ids!(i8),
        PhysicalType::Int16 => ids!(i16),
        PhysicalType::Int32 => ids!(i32),
        PhysicalType::Int64 => ids!(i64),
        PhysicalType::UInt8 => ids!(u8),
        PhysicalType::UInt16 => ids!(u16),
        PhysicalType::UInt32 => ids!(u32),
        _ => return None,
    }
    if outside {
        for &id in &ids {
            if (id as u64).wrapping_sub(1) < last {
                rows[id] -= 1;
            }
        }
        return None;
    }
    Some(ids)
}

impl PhysicalAggregate {
    /// Whether threads keep a state per morsel, and the states of the morsels are combined in the order of the input: an
    /// aggregate without groups whose result can depend on which row came first (`first`, `last`, `any_value`, `list`,
    /// and `arg_min` and `arg_max` where keys are equal), so that it gives what one thread would. C++ gives such an
    /// aggregate its rows on one thread (`SinkOrderDependent`).
    fn merges_in_order(&self) -> bool {
        use crate::function::aggregates::AggregateKind::{AnyValue, First, Last};
        self.groups.is_empty()
            && self.grouping_sets.len() == 1
            && self
                .aggregates
                .iter()
                .any(|a| {
                    a.function.kind.keeps_best_row()
                        || matches!(a.function.kind, First | Last | AnyValue)
                        || Self::lists_in_parts(a)
                })
            // other states of a value per row would be put together again for each morsel
            && !self
                .aggregates
                .iter()
                .any(|a| Self::keeps_values_of(a) && !self.makes_digest(a) && !Self::lists_in_parts(a))
    }

    /// Whether the states of `aggregate`, a `list`, are put together as they are, none of their values copied before the
    /// result is written.
    fn lists_in_parts(aggregate: &BoundAggregate) -> bool {
        let input = aggregate.children.first();
        !aggregate.distinct
            && aggregate.order_by.is_empty()
            && input.is_some_and(|child| aggregate.function.lists_in_parts(&child.return_type))
    }

    /// Whether threads make the digest of `aggregate`, an `approx_quantile` without groups, together: with the values in
    /// the order of the input, as one thread takes them ([`super::ordered_digests`]).
    fn makes_digest(&self, aggregate: &BoundAggregate) -> bool {
        self.groups.is_empty()
            && self.grouping_sets.len() == 1
            && !aggregate.distinct
            && aggregate.order_by.is_empty()
            && aggregate.function.collects_values()
    }

    /// Whether threads split the rows by group and add those of a group in the order of the input
    /// ([`super::ordered_partitions`]): an aggregate with groups that has an `approx_quantile`, a `list` or a
    /// `string_agg`, whose results depend on that order. The states of the others beside it are then those of one thread too. Not where states can't go to
    /// files, or need what is not written there.
    fn takes_rows_in_order(&self) -> bool {
        self.aggregates.iter().any(|a| {
            // (ORDER BY leaves the rows it finds equal in the order of the input)
            let ordered = a.order_by.is_empty() && a.function.collects_values();
            !a.distinct && (ordered || a.function.joins_rows())
        }) && self.spills_states()
            && self.spills_by_hash()
            && self.aggregates.iter().all(|a| {
                a.children.iter().all(parallel_expression)
                    && a.filter.as_ref().is_none_or(parallel_expression)
                    && a.order_by.iter().all(|(by, _)| parallel_expression(by))
            })
    }

    /// The partition of `target` of each row of `chunk`, one of [`Self::narrow`].
    fn partitions_at(&self, chunk: &DataChunk, target: &SpillTarget) -> Result<Vec<u8>> {
        let chunk = &self.widen(chunk);
        let groups = self.grouping_sets[0].groups.iter();
        let vectors = groups
            .map(|&group| execute(&self.groups[group], chunk))
            .collect::<Result<Vec<_>>>()?;
        let hashes = GroupTable::hash(&DataChunk::from_columns(vectors, chunk.len()))?;
        Ok(hashes
            .into_iter()
            .map(|hash| target.partition_of_hash(hash) as u8)
            .collect())
    }

    fn new_state(&self) -> AggregateSinkState {
        let set = &self.grouping_sets[0];
        let types = set.groups.iter().map(|&g| self.groups[g].return_type.clone()).collect();
        AggregateSinkState::new(types, &self.aggregates)
    }

    /// Adds `chunk`, one of [`Self::narrow`], to the states of `groups`, which have not spilled. They do to `target` when the memory limit gives no
    /// more; without one, they go past their part of it.
    fn add_ordered(&self, groups: &mut OrderedGroups, chunk: &DataChunk, target: Option<&SpillTarget>) -> Result<()> {
        let state = groups.state.get_or_insert_with(|| Box::new(self.new_state()));
        self.sink_uncharged(&self.widen(chunk), state)?;
        let again = self.writes_again(state);
        // (no rows wait for the partitions of a file)
        let crowds = |target: &&SpillTarget| target.level == 0 && self.crowds_rows(state);
        let spills = match target.filter(crowds) {
            Some(target) => self.spill_states(state, target).map(|()| true)?,
            None => self.charge_or_spill_states(state, target)?,
        };
        if spills {
            *groups = OrderedGroups {
                state: None,
                spilled: !again,
                written: again,
            };
        }
        Ok(())
    }

    /// Whether the states of all partitions leave too little of the memory limit for the rows that threads split, and
    /// `state` is one of the larger. Those rows would go to files, from which one thread alone gives them to the
    /// partitions.
    fn crowds_rows(&self, state: &AggregateSinkState) -> bool {
        let Some(spill) = &self.spill else {
            return false;
        };
        let memory = temporary::current();
        let rows = (memory.threads() * SPLIT_ROWS_BYTES)
            .max(LEFT_BY_STATES)
            .min(memory.limit() / 2);
        let most = memory.limit() - rows;
        memory.can_spill()
            && spill.reserved.load(Ordering::Relaxed) > most
            && state.bytes > most / (2 * AGGREGATE_PARTITIONS)
    }

    /// Whether `state`, when there is no more room, is written each time rather than once with the rows after it: states
    /// of many values, as those rows would take more to write and to add later.
    fn writes_again(&self, state: &AggregateSinkState) -> bool {
        state.bytes / state.groups().max(1) >= REWRITTEN_STATE_BYTES && self.combines_exactly()
    }

    /// Writes what is in memory of `groups` to `target`, if other states of them are there.
    fn write_rest(&self, groups: &mut OrderedGroups, target: &SpillTarget) -> Result<()> {
        if groups.written
            && let Some(mut state) = groups.state.take()
        {
            self.spill_states(&mut state, target)?;
        }
        Ok(())
    }

    /// Whether the states of a group from parts of its rows, combined in the order of the parts, give the very same
    /// result as one state of all rows.
    fn combines_exactly(&self) -> bool {
        use crate::function::aggregates::AggregateKind::{AnyValue, First, Last};
        self.aggregates.iter().all(|a| {
            let input = a.children.first().map(|child| &child.return_type);
            !a.order_by.is_empty()
                || a.function.joins_rows()
                || a.function.kind.is_order_independent()
                || a.function.kind.keeps_best_row()
                || matches!(a.function.kind, First | Last | AnyValue)
                || input.is_some_and(|input| a.function.splits_exactly(input))
        })
    }

    /// Sinks `chunk` into `state` and counts what it grows by, which is not taken from the memory limit yet.
    fn sink_uncharged(&self, chunk: &DataChunk, state: &mut AggregateSinkState) -> Result<()> {
        let inputs = self.sink_inputs(chunk)?;
        self.sink_into(chunk, &inputs, std::slice::from_mut(state))?;
        state.bytes += self.bytes_of(&inputs.1, chunk.len()) + self.folding_bytes(state, &inputs.1, chunk.len());
        Ok(())
    }

    /// [`PhysicalOperator::sink`] of an aggregate that takes rows in order: into one state, until the memory limit gives
    /// no more or threads have sunk, from when on the groups are in the partitions.
    fn sink_ordered(&self, ordered: &OrderedPartitions<OrderedGroups>, chunk: &DataChunk) -> Result<()> {
        if !ordered.is_started() {
            let mut states = self.state.lock();
            self.sink_uncharged(chunk, &mut states[0])?;
            if !self.charge_or_fill(&mut states[0])? {
                return Ok(());
            }
            if self.writes_again(&states[0])
                && let Some(spill) = &self.spill
            {
                return self.spill_states(&mut states[0], &spill.target);
            }
            drop(states);
            return self.start_ordered(ordered);
        }
        ordered.add_serial(&self.narrow(chunk), &InOrder(self))
    }

    /// Moves the groups that rows on one thread made, if any, to the partitions, unless they are there.
    fn start_ordered(&self, ordered: &OrderedPartitions<OrderedGroups>) -> Result<()> {
        let Some(spill) = &self.spill else {
            return Err(Error::new(ErrorKind::Internal, "ordered groups that can't spill"));
        };
        ordered.start(|| {
            let mut states = self.state.lock();
            let mut state = std::mem::replace(&mut states[0], self.new_state());
            drop(states);
            let (bytes, reserved, groups) = (state.bytes, state.reserved, state.groups().max(1));
            let folding = std::mem::take(&mut state.folding);
            let parts = self.take_partitions(&mut state, &spill.target, &[true; AGGREGATE_PARTITIONS])?;
            let (mut bytes_left, mut reserved_left) = (bytes, reserved);
            let mut parts: Vec<OrderedGroups> = parts
                .into_iter()
                .map(|part| {
                    let state = part.map(|mut part| {
                        // about its share of what they were counted to take
                        let own = part.groups();
                        let share = |of: usize| (of as u128 * own as u128 / groups as u128) as usize;
                        let (bytes, reserved) = (share(bytes).min(bytes_left), share(reserved).min(reserved_left));
                        bytes_left -= bytes;
                        reserved_left -= reserved;
                        (part.bytes, part.reserved, part.full) = (bytes, reserved, false);
                        part.folding = FoldingRows {
                            groups: own,
                            rows: share(folding.rows),
                            bytes: share(folding.bytes),
                        };
                        part.table_bytes = part.table.as_ref().map_or(0, GroupTable::size_in_bytes);
                        Box::new(part)
                    });
                    OrderedGroups {
                        state,
                        ..OrderedGroups::default()
                    }
                })
                .collect();
            // what rounding left
            if let Some(state) = parts.iter_mut().find_map(|part| part.state.as_mut()) {
                state.bytes += bytes_left;
                state.reserved += reserved_left;
            }
            if spill.target.has_states() {
                parts.iter_mut().for_each(|part| part.written = true);
            }
            Ok(parts)
        })
    }

    /// [`PhysicalOperator::finalize`] of groups in partitions: those in memory are the output, put out on threads, and
    /// the partitions that spilled wait to be aggregated.
    fn finish_ordered_groups(&self, ordered: &OrderedPartitions<OrderedGroups>) -> Result<()> {
        let Some(spill) = &self.spill else {
            return Err(Error::new(ErrorKind::Internal, "ordered groups that can't spill"));
        };
        let mut parts = ordered.finish(&InOrder(self))?;
        let write = |part| move || self.write_rest(part, &spill.target);
        super::workers::each(parts.iter_mut().filter(|part| part.written).map(write).collect())?;
        let pending = Self::spilled_partitions(&spill.target)?;
        let outputs = super::workers::each(
            parts
                .into_iter()
                .filter_map(|part| part.state)
                .map(|mut state| {
                    move || -> Result<Vec<DataChunk>> {
                        let mut output = Vec::new();
                        self.finish_ordered(&mut state, 1)?;
                        self.set_output(&self.grouping_sets[0], &mut state, &mut output)?;
                        Ok(output)
                    }
                })
                .collect(),
        )?;
        // the partitions of few groups together, unless that copies the values of their lists
        let nested = self.types.iter().any(LogicalType::is_nested);
        let mut output: Vec<DataChunk> = Vec::new();
        let mut small = ColumnDataCollection::new(self.types.clone());
        for chunk in outputs.into_iter().flatten() {
            match chunk.len() < STANDARD_VECTOR_SIZE / 2 && !nested {
                true => small.append_shared(&chunk),
                false => output.push(chunk),
            }
        }
        output.extend(small.chunks().cloned());
        spill.spilled.store(!pending.is_empty(), Ordering::Relaxed);
        *spill.pending.lock() = pending;
        spill.memory.release(spill.reserved.swap(0, Ordering::Relaxed));
        *self.output.lock() = output;
        Ok(())
    }

    /// The partitions of [`OrderedGroups`] that spilled to `target`: their states, and the rows after those.
    fn spilled_partitions(target: &SpillTarget) -> Result<Vec<PendingPartition>> {
        if !target.has_states() {
            return Ok(Vec::new());
        }
        let states = target.take()?;
        let rows = target.files.take()?;
        let partitions = states.into_iter().zip(rows).filter_map(|(file, rows)| {
            // (the first rows of a group may come after the states: below the first level, where the groups of one
            // partition are split again, there may be no other group with it)
            (file.is_some() || rows.is_some()).then_some(PendingPartition {
                file,
                rows,
                level: target.level + 1,
                groups: None,
                pieces: Vec::new(),
                pieces_bytes: 0,
            })
        });
        Ok(partitions.collect())
    }

    /// [`Self::aggregate_partition`] of [`OrderedGroups`] that spilled: each group's state goes on from where it was
    /// with the rows after, in order. When they take too much again, all states go to partitions of their own, once,
    /// and the rows left follow them.
    fn aggregate_ordered_partition(
        &self,
        partition: PendingPartition,
        pending: &mut Vec<PendingPartition>,
    ) -> Result<(Vec<DataChunk>, usize)> {
        let target = (partition.level <= MAX_AGGREGATE_SPILL_LEVEL).then(|| SpillTarget::new(partition.level));
        let mut state = Box::new(self.new_state());
        if let Some(states) = partition.file {
            let mut reader = states.into_reader()?;
            while let Some(chunk) = reader.next_chunk()? {
                self.read_states(&chunk, &mut state)?;
                // (the states of other groups come next, so that none is written twice)
                self.charge_or_spill_states(&mut state, target.as_ref())?;
            }
        }
        let mut groups = OrderedGroups {
            state: Some(state),
            ..OrderedGroups::default()
        };
        if let Some(target) = target.as_ref().filter(|target| target.has_states())
            && let Some(mut state) = groups.state.take()
        {
            self.spill_states(&mut state, target)?;
            groups.spilled = true;
        }
        if let Some(rows) = partition.rows {
            let mut reader = rows.into_reader()?;
            while let Some(chunk) = reader.next_chunk()? {
                match target.as_ref().filter(|_| groups.spilled) {
                    Some(target) => self.write_rows(&chunk, target)?,
                    None => self.add_ordered(&mut groups, &chunk, target.as_ref())?,
                }
            }
        }
        if let Some(target) = &target {
            self.write_rest(&mut groups, target)?;
            pending.extend(Self::spilled_partitions(target)?);
        }
        let Some(mut state) = groups.state else {
            return Ok((Vec::new(), 0));
        };
        self.finish_ordered(&mut state, 1)?;
        let mut output = Vec::new();
        self.set_output(&self.grouping_sets[0], &mut state, &mut output)?;
        Ok((output, state.reserved))
    }

    /// Writes the rows of `chunk` to their partitions of `target`.
    fn write_rows(&self, chunk: &DataChunk, target: &SpillTarget) -> Result<()> {
        let mut rows: Vec<Vec<u32>> = vec![Vec::new(); AGGREGATE_PARTITIONS];
        for (row, partition) in self.partitions_at(chunk, target)?.into_iter().enumerate() {
            rows[usize::from(partition)].push(row as u32);
        }
        for (partition, rows) in rows.into_iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
            let count = rows.len();
            let mut part = chunk.clone();
            part.slice(&SelectionVector::from_vec(rows), count);
            target.write(partition, &part)?;
        }
        Ok(())
    }

    fn makes_digests(&self) -> bool {
        self.digests.iter().any(Option::is_some)
    }

    /// The digests that threads make, each with the place of its aggregate.
    fn digests(&self) -> impl Iterator<Item = (usize, &super::ordered_digests::OrderedDigest)> {
        self.digests
            .iter()
            .enumerate()
            .filter_map(|(i, digest)| Some((i, digest.as_ref()?)))
    }

    /// Has a thread's state collect the values of the next morsel for the digests.
    fn collect_for_digests(&self, state: &mut AggregateSinkState) {
        state.collected.clear();
        for (i, digest) in self.digests() {
            state.states[i] = StateList::States(vec![AggregateState::Collecting(Box::default())]);
            state.collected.push(digest.collect());
        }
    }

    /// Counts what the values take that a thread's state has collected so far.
    fn count_collected(&self, state: &mut AggregateSinkState) -> Result<()> {
        for ((i, _), collected) in self.digests().zip(&mut state.collected) {
            if let Some(AggregateState::Collecting(input)) = state.states[i].states_mut().first_mut() {
                collected.count(input)?;
            }
        }
        Ok(())
    }

    /// Gives the digests what a thread's state collected of the morsel `batch`. The state is as before its first row then.
    fn give_collected(&self, state: &mut AggregateSinkState, batch: usize) -> Result<()> {
        for ((i, digest), collected) in self.digests().zip(std::mem::take(&mut state.collected)) {
            let initial = vec![self.aggregates[i].function.kind.initial_state()];
            let mut states = std::mem::replace(&mut state.states[i], StateList::States(initial));
            if let Some(AggregateState::Collecting(input)) = states.states_mut().pop() {
                digest.done(batch, *input, collected)?;
            }
        }
        Ok(())
    }

    /// Combines the states of morsels, which come in the order of the input, into the aggregate's.
    fn merge_morsels(&self, morsels: Vec<AggregateSinkState>) -> Result<()> {
        if morsels.is_empty() {
            return Ok(());
        }
        self.merged_locals.store(true, Ordering::Relaxed);
        let mut states = self.state.lock();
        for morsel in morsels {
            self.merge_groups(&mut states[0], morsel)?;
        }
        Ok(())
    }

    /// Whether there are surely few groups: none are asked for, or the bounds of their values allow no more than some
    /// thousands (`perfect_ht_threshold` by default). Only then do threads each keep states with the values of their
    /// rows: with many groups of few rows, most groups would have a state in every thread, which takes more memory and
    /// time than one thread's states.
    fn has_few_groups(&self) -> bool {
        const FEW_GROUP_BITS: u32 = 12;
        self.groups.is_empty()
            || self
                .perfect_hash
                .as_ref()
                .is_some_and(|ranges| ranges.iter().map(|range| range.bits).sum::<u32>() <= FEW_GROUP_BITS)
    }

    /// The ranges of a perfect hash aggregate whose states sit by slot, as C++'s `PerfectAggregateHashTable` keeps
    /// them: a row's slot is its group, found without a table. Only for ranges of few slots, as each thread has a
    /// state for every one, and aggregates that keep no rows of their own (DISTINCT, ORDER BY, `list`).
    fn slot_ranges(&self) -> Option<&[PerfectHashGroup]> {
        // 2^16 slots: about 2 MB a thread of the largest listed states for 32 aggregates
        const SLOT_BITS: u32 = 16;
        let ranges = self.perfect_hash.as_deref()?;
        let bits: u32 = ranges.iter().map(|range| range.bits).sum();
        let integers = self.groups.iter().all(|group| {
            use pintaildb_common::types::PhysicalType::*;
            matches!(
                group.return_type.physical_type(),
                Int8 | Int16 | Int32 | Int64 | UInt8 | UInt16 | UInt32 | UInt64
            )
        });
        let fits = self.grouping_sets.len() == 1
            && !ranges.is_empty()
            && self.grouping_sets[0].groups.len() == ranges.len()
            && bits <= SLOT_BITS
            && integers
            && self.bytes_per_row() == 0
            && self.aggregates.iter().all(|a| !a.distinct && a.order_by.is_empty());
        fits.then_some(ranges)
    }

    /// Whether the groups go to states by slot, for every thread the same: always for one group column; for several,
    /// decided by the first chunk a thread sinks, `count` rows whose groups are `vectors` of `set`, by how many slots
    /// its rows have ([`FEW_SLOT_GROUPS`]).
    fn slots_chosen(&self, ranges: &[PerfectHashGroup], set: &GroupingSet, vectors: &[Vector], count: usize) -> bool {
        if ranges.len() == 1 {
            return true;
        }
        let chosen = self.slot_choice.load(Ordering::Acquire);
        if chosen != SLOTS_UNDECIDED {
            return chosen == SLOTS_CHOSEN;
        }
        let columns = set.groups.iter().map(|&g| vectors[g].clone()).collect();
        let chunk = DataChunk::from_columns(columns, count);
        let bits: u32 = ranges.iter().map(|range| range.bits).sum();
        let few = crate::execution::group_table::perfect_hash_slots(ranges, &chunk).is_ok_and(|found| {
            let mut seen = vec![0u64; (1usize << bits).div_ceil(64)];
            let mut distinct = 0;
            for slot in found {
                let (word, bit) = ((slot / 64) as usize, 1u64 << (slot % 64));
                if let Some(word) = seen.get_mut(word)
                    && *word & bit == 0
                {
                    *word |= bit;
                    distinct += 1;
                }
            }
            count > 0 && distinct <= FEW_SLOT_GROUPS
        });
        let choice = if few { SLOTS_NOT_CHOSEN } else { SLOTS_CHOSEN };
        let _ = self
            .slot_choice
            .compare_exchange(SLOTS_UNDECIDED, choice, Ordering::AcqRel, Ordering::Acquire);
        self.slot_choice.load(Ordering::Acquire) == SLOTS_CHOSEN
    }

    /// Gives `state` its states by slot, each the initial state, and takes what they hold from the memory limit at
    /// once: they don't grow.
    fn start_slots(&self, ranges: &[PerfectHashGroup], state: &mut AggregateSinkState) -> Result<()> {
        let bits: u32 = ranges.iter().map(|range| range.bits).sum();
        let slots = 1usize << bits;
        for (states, aggregate) in state.states.iter_mut().zip(&self.aggregates) {
            states.resize(slots, aggregate.function.kind);
        }
        state.slots = Some(SlotState {
            rows: vec![0; slots],
            behind: vec![None; self.aggregates.len()],
            ids: Vec::new(),
            side: None,
        });
        state.bytes += slots * self.state_bytes_per_group();
        self.charge_states(state, false)
    }

    /// The groups of a state by slot of the perfect hash, where it has any, in a table instead. Slots are for states that
    /// stay small; once the limit gives no more, the rows of new groups go to files, and a table says which are new.
    fn leave_slots(&self, state: &mut AggregateSinkState) -> Result<()> {
        if state.slots.is_none() || self.slot_ranges().is_none() {
            return Ok(());
        }
        self.slots_left.store(true, Ordering::Release);
        self.finish_slots(state)?;
        let types = state.group_values.types().to_vec();
        let values = std::mem::replace(&mut state.group_values, ColumnDataCollection::new(types.clone()));
        let values: Vec<DataChunk> = values.chunks().cloned().collect();
        let mut hashes = Vec::with_capacity(state.group_count);
        for chunk in &values {
            hashes.extend(GroupTable::hash(chunk)?);
        }
        let mut hashed = AggregateSinkState::new(types, &self.aggregates);
        let states = std::mem::take(&mut state.states);
        self.absorb_values(&mut hashed, &values, &hashes, states, None)?;
        (state.table, state.states, state.group_count) = (hashed.table, hashed.states, hashed.group_count);
        state.condensed.groups = state.group_count;
        state.table_bytes = state.table.as_ref().map_or(0, GroupTable::size_in_bytes);
        state.bytes += state.table_bytes;
        Ok(())
    }

    /// The states by slot of a thread, `local`, put together with those of `state` (`PerfectHashAggregate::Combine`).
    fn combine_slots(&self, state: &mut AggregateSinkState, local: AggregateSinkState) -> Result<()> {
        let Some(slots) = &mut state.slots else {
            if !state.is_fresh() {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "slots of a perfect hash aggregate join groups",
                ));
            }
            let reserved = state.reserved;
            *state = local;
            state.reserved += reserved;
            return Ok(());
        };
        let mut local_slots = local.slots.expect("a state by slots");
        let mut local_states = local.states;
        local_slots.settle_all(&mut local_states)?;
        slots.settle_all(&mut state.states)?;
        let seen: Vec<bool> = local_slots.rows.iter().map(|&rows| rows > 0).collect();
        for ((states, aggregate), local) in state.states.iter_mut().zip(&self.aggregates).zip(local_states) {
            states.combine_each(local, aggregate.function.kind, &seen)?;
        }
        for (rows, local) in slots.rows.iter_mut().zip(local_slots.rows) {
            *rows += local;
        }
        state.bytes += local.bytes;
        state.reserved += local.reserved;
        Ok(())
    }

    /// The states by slot of `state` as groups like any other's, the groups of the slots a row had, in the order
    /// of the slots (`PerfectAggregateHashTable::Scan`).
    fn finish_slots(&self, state: &mut AggregateSinkState) -> Result<()> {
        let (Some(mut slots), Some(ranges)) = (state.slots.take(), self.perfect_hash.as_deref()) else {
            return Ok(());
        };
        slots.settle_all(&mut state.states)?;
        let seen: Vec<bool> = slots.rows.iter().map(|&rows| rows > 0).collect();
        let slots: Vec<u32> = (0..seen.len() as u32).filter(|&slot| seen[slot as usize]).collect();
        for states in &mut state.states {
            states.retain_mask(&seen);
        }
        let types = state.group_values.types().to_vec();
        for part in slots.chunks(STANDARD_VECTOR_SIZE) {
            let columns = crate::execution::group_table::perfect_hash_values(ranges, &types, part);
            state.group_values.append(&DataChunk::from_columns(columns, part.len()));
        }
        state.group_count = slots.len();
        Ok(())
    }

    /// Adds a chunk grouped by one column of a stored dictionary of some thousands of entries to the states of its
    /// entries, each of which is looked up once for all rows a thread reads with the dictionary: a row then has its state
    /// by its entry, with no group in between. False, with nothing done, for other chunks, before which the states so
    /// far go to their groups.
    fn sink_entries(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        inputs: &[AggregateInput],
        count: usize,
        state: &mut AggregateSinkState,
    ) -> Result<bool> {
        let plain =
            |input: &AggregateInput| input.filtered.is_none() && input.distinct.is_none() && input.order_keys.is_none();
        let usable = state.may_flush
            && !state.full
            && !state.entries_off
            && state.shared.is_none()
            && state.slots.is_none()
            && self.grouping_sets.len() == 1
            && inputs.iter().all(plain);
        let found = match (set.groups.as_slice(), vectors) {
            ([0], [column]) if usable => column.dictionary_hashes(),
            _ => None,
        };
        let Some((entries, values, cache)) = found.filter(|(_, values, _)| ENTRY_STATES.contains(&values.capacity()))
        else {
            self.flush_entries(state)?;
            return Ok(false);
        };
        let Some(entries) = entries.indices().and_then(|entries| entries.get(..count)) else {
            self.flush_entries(state)?;
            return Ok(false);
        };
        if state.entries.as_ref().is_some_and(|of| of.cache.id() != cache.id()) {
            self.flush_entries(state)?;
        }
        if state.entries.is_none() {
            // (groups that may fill the thread's table are found row by row, which tells how many they are)
            if state.entries_off
                || state.flushes > 0
                || !state.runs.is_empty()
                || state.group_count + values.capacity() > state.sink_groups
            {
                return Ok(false);
            }
            let functions = self.aggregates.iter().map(slot_aggregate);
            let lists: Vec<StateList> = self.aggregates.iter().map(state_list).collect();
            let Some(states) = SlotRows::new(functions, &lists, values.capacity()) else {
                state.entries_off = true;
                return Ok(false);
            };
            state.entries = Some(Box::new(EntryStates {
                values: values.clone(),
                cache: Arc::clone(cache),
                states,
                rows: 0,
            }));
        }
        let Some(of) = &mut state.entries else {
            return Ok(false);
        };
        if !of.states.add(entries, inputs.iter().map(|input| input.input.as_ref())) {
            self.flush_entries(state)?;
            state.entries_off = true;
            return Ok(false);
        }
        of.rows += count;
        Ok(true)
    }

    /// Puts the states of a dictionary's entries into those of their groups, if there are any.
    fn flush_entries(&self, state: &mut AggregateSinkState) -> Result<()> {
        let Some(of) = state.entries.take() else {
            return Ok(());
        };
        let used: Vec<u32> = (0..of.states.slots() as u32)
            .filter(|&entry| of.states.has_rows(entry as usize))
            .collect();
        // entries of a row or two each are looked up as often as the rows would be
        state.entries_off = of.rows < used.len() * 2;
        for entries in used.chunks(STANDARD_VECTOR_SIZE) {
            let mut values = of.values.clone();
            values.slice(&SelectionVector::from_vec(entries.to_vec()), entries.len());
            values.set_dictionary_hashes(Arc::clone(&of.cache));
            // what tells how often groups come again counts rows, which here are as many more than the entries
            let more = of.rows * entries.len() / used.len() - entries.len();
            let found = self.find_groups(&self.grouping_sets[0], &[values], entries.len(), state)?;
            state.sink_rows += more;
            state.cycle_rows += more;
            let lists = of.states.lists(entries);
            for ((states, list), aggregate) in state.states.iter_mut().zip(lists).zip(&self.aggregates) {
                let kind = aggregate.function.kind;
                states.absorb_in_order(list, &[(entries.len(), false)], found.ids(), kind)?;
            }
        }
        Ok(())
    }

    /// Adds a chunk to the tables the threads share, from when the thread's own table filled up and its groups let
    /// expect many more. False, with nothing done, for a thread or chunk that looks its groups up itself.
    fn sink_shared(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        inputs: &[AggregateInput],
        count: usize,
        state: &mut AggregateSinkState,
    ) -> Result<bool> {
        // (an argument that is a CASE of a column is the column, of the rows its condition holds for: `case_of_column`)
        let plain =
            |input: &AggregateInput| input.filtered.is_none() && input.distinct.is_none() && input.order_keys.is_none();
        if !inputs.iter().all(plain) {
            return Ok(false);
        }
        if state.shared.is_none() && !self.start_shared(set, vectors, count, state)? {
            return Ok(false);
        }
        let Some((shared, rows)) = &mut state.shared else {
            return Ok(false);
        };
        if shared.closed.load(Ordering::Relaxed) {
            shared.flush(rows);
            state.shared = None;
            return Ok(false);
        }
        let keys = set.groups.iter().map(|&group| &vectors[group]);
        if !shared.add(rows, keys, inputs.iter().map(|input| input.input.as_ref()), count) {
            return Ok(false);
        }
        self.reserve_shared(shared);
        Ok(true)
    }

    /// Takes what the shared tables grew from the memory limit; once it gives no more, the threads look up the groups
    /// of their next rows themselves, as those can spill.
    fn reserve_shared(&self, shared: &SharedGroups) {
        let bytes = shared.bytes.load(Ordering::Relaxed);
        let Some(spill) = &self.spill else {
            return;
        };
        let Some(mut reserved) = shared.reserved.try_lock().filter(|reserved| **reserved < bytes) else {
            return;
        };
        let more = bytes - *reserved;
        // (rows that wait for the end take more once they are in tables, or with the groups threads looked up. With half of
        // the limit for them too, a query whose groups then all stay in memory was up to 2.5 times as fast, but one that
        // has to write rows to files in any case up to 17% slower)
        let part = if shared.later() { 4 } else { 2 };
        let taken = match bytes <= super::temporary::current().limit() / part {
            true => spill.memory.try_grow_ahead(more, more),
            false => None,
        };
        match taken {
            Some(taken) => {
                spill.reserved.fetch_add(taken, Ordering::Relaxed);
                *reserved += taken;
            }
            None => shared.closed.store(true, Ordering::Relaxed),
        }
    }

    /// Whether the rows of a thread go to the tables the threads share from now on, which it then has in its state:
    /// its own table filled up for the first time, with few enough rows of the same group for the groups to be many
    /// more than it has, and not most of a range to keep them by ([`Self::starts_dense`]). Its groups so far go there first. Asked for every chunk, so first what costs nothing.
    fn start_shared(
        &self,
        set: &GroupingSet,
        vectors: &[Vector],
        count: usize,
        state: &mut AggregateSinkState,
    ) -> Result<bool> {
        if !state.may_flush || state.full || state.flushes > 0 || state.slots.is_some() || !state.runs.is_empty() {
            return Ok(false);
        }
        let Some(table) = state.table.as_ref() else {
            return Ok(false);
        };
        if self.own_tables.load(Ordering::Relaxed) {
            return Ok(false);
        }
        // asked a few times before the table is full
        let full = table.len() >= state.sink_groups;
        let now = (table.len(), state.sink_rows);
        let samples = (SAMPLED_AT.iter())
            .filter(|&part| now.0 >= state.sink_groups / part)
            .count();
        if samples > state.sampled.len() {
            state.sampled.resize(samples, now);
        }
        let asks = SHARED_SURE
            .iter()
            .filter(|(part, _)| table.len() >= state.sink_groups / part)
            .count();
        if !full && asks <= state.asked_early {
            return Ok(false);
        }
        state.asked_early = asks;
        // adding the groups a thread has to the shared tables takes several times as long as its rows took, which fewer
        // rows than those don't make up for
        let to_come = (state.morsels)
            .and_then(|morsels| morsels.rows_to_come(state.sink_rows, super::temporary::current().threads()));
        if !full && to_come.is_some_and(|rows| rows < state.sink_rows) {
            return Ok(false);
        }
        let Some(spill) = self.spill.as_ref().filter(|_| !table.has_ordered()) else {
            return Ok(false);
        };
        if self.grouping_sets.len() != 1
            || self.perfect_hash.is_some()
            || self.bytes_per_row() != 0
            || self
                .aggregates
                .iter()
                .any(|a| a.distinct || !a.order_by.is_empty() || a.filter.is_some())
            || !state.group_values.types().iter().all(is_key)
        {
            return Ok(false);
        }
        let Some(shape) = KeyShape::new(state.group_values.types()) else {
            return Ok(false);
        };
        let keys = set.groups.iter().map(|&group| &vectors[group]);
        let Some((busy, heavy)) = super::shared_groups::part_of_one_group(&shape, keys, count) else {
            return Ok(false);
        };
        // (where one has nearly all, each thread finds it at once in its own table, and few rows are of others)
        let keys: Vec<&Vector> = set.groups.iter().map(|&group| &vectors[group]).collect();
        if busy > MOST_OF_ONE_GROUP && !super::shared_groups::tells_dominant(&shape, &keys) {
            return Ok(false);
        }
        // (rows of a group with many are told from one chunk, too few to know how often the others come again)
        let again = state.sink_rows.saturating_sub(table.len());
        if !full && busy <= MOST_OF_ONE_GROUP && (busy > 0.0 || again < SHARED_SURE[asks - 1].1) {
            return Ok(false);
        }
        // the rows of a group that has many of them say nothing of how many others there are
        let rows = (state.sink_rows as f64 * (1.0 - busy)) as usize;
        let mut expected = expected_groups(table.len(), rows.max(table.len() + 1));
        if busy > 0.0 {
            // (how many rows those are is known from one chunk only, and a few too little lets expect any number)
            let most = (table.len() * GROUPS_BESIDE_DOMINANT).max(state.sink_groups * TABLES_BESIDE_DOMINANT);
            expected = expected.min(most as f64);
        }
        let dense =
            |ranges: &Vec<PerfectHashGroup>| expected * DENSE_GROUPS_PART as f64 >= (1u64 << ranges[0].bits) as f64;
        // (texts are compared where they are, far from the table, so that a table of each thread that fills costs more)
        let texts = state
            .group_values
            .types()
            .iter()
            .any(|ty| ty.physical_type() == pintaildb_common::types::PhysicalType::Varchar);
        let (from, later_part) = match texts {
            true => (SHARED_TEXTS_FROM, LATER_TEXTS_PART),
            false => (SHARED_GROUPS_FROM, LATER_GROUPS_PART),
        };
        // rows of many groups wait for the end, and what the tables then take is as if there were no more
        // (the range of the keys says little where few rows come: tables for all of 50M possible groups took 3.5 GB for 5M rows,
        // and several times as long as letting those wait)
        let memory = super::temporary::current();
        let rows = state
            .morsels
            .map(|morsels| morsels.rows_in_all(state.sink_rows, memory.threads()) as f64);
        let come = rows.map_or(expected, |rows| groups_of_rows(expected, rows));
        if self.dense.as_ref().is_some_and(dense) && !self.slots_are_many(state) {
            return Ok(false);
        }
        // (with more aggregates, each thread decides for itself, by how many groups it expects now)
        let for_all = self.aggregates.len() <= UNSTEADY_AGGREGATES;
        if !for_all && expected < from {
            return Ok(false);
        }
        // (against the last time the table had about half as many groups, or fewer)
        let before = state.sampled.iter().rev().find(|before| before.0 * 3 <= now.0 * 2);
        let steady = before.is_none_or(|&before| groups_are_steady(before, now, heavy, count));
        let many = expected >= from && (steady || !for_all);
        let shared = {
            let mut shared = self.shared.lock();
            if shared.is_none() {
                // once for all threads, by the first whose table is full or that is sure before: where some share and others
                // don't, those add all their groups to the shared tables in the end, which takes two or three times as long
                // as either
                if !many {
                    if full {
                        self.own_tables.store(true, Ordering::Relaxed);
                    }
                    return Ok(false);
                }
                let own = |rows| {
                    let few = rows < SHARED_ROWS_EACH * memory.threads() as f64;
                    (few || texts) && come > rows * OWN_GROUPS_PART
                };
                if self.own_tables.load(Ordering::Relaxed) || rows.is_some_and(own) {
                    self.own_tables.store(true, Ordering::Relaxed);
                    return Ok(false);
                }
                let functions = self.aggregates.iter().map(slot_aggregate);
                let lists: Vec<StateList> = self.aggregates.iter().map(state_list).collect();
                let Some(table) = KeyTable::new(functions, &lists, shape, 0) else {
                    return Ok(false);
                };
                // (rows that have no room to wait, and then for their tables, would go to files in the end, and those had better go
                // at once)
                let later = expected > SHARED_GROUPS_TO
                    || rows.is_some_and(|rows| {
                        let bytes = rows * SharedGroups::row_bytes(&table, table.row_values().width()) as f64;
                        come > rows * later_part && bytes < (memory.limit() / 8) as f64
                    });
                let groups = match later {
                    true => 0,
                    false => (come * 1.1) as usize / super::shared_groups::PARTITIONS,
                };
                let waiting = SharedGroups::waiting_bytes(&table, 2 * self.aggregates.len(), memory.threads(), later);
                let tables = table.bytes_with(groups) * super::shared_groups::PARTITIONS;
                let bytes = tables + waiting;
                if bytes > memory.limit() / 4 {
                    self.own_tables.fetch_or(for_all, Ordering::Relaxed);
                    return Ok(false);
                }
                let Some(taken) = spill.memory.try_grow_ahead(bytes, 0) else {
                    self.own_tables.fetch_or(for_all, Ordering::Relaxed);
                    return Ok(false);
                };
                spill.reserved.fetch_add(taken, Ordering::Relaxed);
                *shared = Some(Arc::new(SharedGroups::new(table, later, groups, tables)));
            }
            match &*shared {
                Some(shared) if !shared.closed.load(Ordering::Relaxed) => Arc::clone(shared),
                _ => return Ok(false),
            }
        };
        if !self.give_shared(&shared, state)? {
            return Ok(false);
        }
        // (what the groups it gave away took of the memory limit is there for those it may get later)
        state.table = None;
        state.table_bytes = 0;
        state.dictionary_groups = None;
        state.bytes = 0;
        let rows = Box::new(shared.start_rows());
        state.shared = Some((shared, rows));
        Ok(true)
    }

    /// Puts the groups `state` looked up into the shared tables. False if some can't be there, which it then still has.
    fn give_shared(&self, shared: &SharedGroups, state: &mut AggregateSinkState) -> Result<bool> {
        if state.table.is_some() {
            self.flush_table(state, false)?;
            Self::hand_over_rows(state);
        }
        let mut all = true;
        for part in state.parts.iter_mut().flatten().filter(|part| !part.hashes.is_empty()) {
            let values = part.take_values()?;
            let states = part.take_states();
            if shared.absorb(&values, &states) {
                part.hashes.clear();
            } else {
                part.values = values;
                part.states = states.into_iter().map(PieceStates::Own).collect();
                all = false;
            }
        }
        for run in std::mem::take(&mut state.runs) {
            let range = run.range;
            let (values, states) = run.into_lists();
            if !shared.absorb(&values, &states) {
                let states = states.into_iter().map(RunStates::List).collect();
                state.runs.push(OrderedRun { range, values, states });
            }
        }
        if all && state.runs.is_empty() {
            state.parts.clear();
            state.part_groups = 0;
            state.flushes = 0;
            state.unlooked = false;
            return Ok(true);
        }
        Ok(false)
    }

    /// [`PhysicalOperator::finalize`] with the states the aggregate has itself, one for each grouping set.
    fn finish_states(&self, states: &mut [AggregateSinkState]) -> Result<()> {
        let mut locals = std::mem::take(&mut *self.locals.lock());
        if self.slots_left.load(Ordering::Acquire) && states[0].slots.is_some() {
            // the slots of threads that were done before another left its own: like the groups of one more thread
            let types = states[0].group_values.types().to_vec();
            let mut state = std::mem::replace(&mut states[0], AggregateSinkState::new(types, &self.aggregates));
            self.leave_slots(&mut state)?;
            self.flush_table(&mut state, false)?;
            Self::hand_over_rows(&mut state);
            state.table = None;
            locals.push(state);
        }
        for state in states.iter_mut() {
            self.finish_slots(state)?;
        }
        let shared = self.shared.lock().take();
        if let Some(shared) = shared
            && let Some(output) = self.finish_shared(shared, states, &mut locals)?
        {
            if let Some(spill) = &self.spill {
                spill.spilled.store(false, Ordering::Relaxed);
                spill.pending.lock().clear();
                spill.memory.release(spill.reserved.swap(0, Ordering::Relaxed));
            }
            *self.output.lock() = output;
            return Ok(());
        }
        if locals.iter().any(|local| local.slots.is_some()) {
            // with what spilled, or what one thread sank apart, the groups of the slots are put together as others are
            let alone = !self.merged_locals.load(Ordering::Relaxed)
                && states.len() == 1
                && states[0].is_fresh()
                && locals.iter().all(|local| !local.full);
            if alone {
                let output = self.merge_dense(locals)?;
                if let Some(spill) = &self.spill {
                    spill.spilled.store(false, Ordering::Relaxed);
                    spill.pending.lock().clear();
                    spill.memory.release(spill.reserved.swap(0, Ordering::Relaxed));
                }
                *self.output.lock() = output;
                return Ok(());
            }
            for local in &mut locals {
                self.leave_dense(local)?;
            }
        }
        if let Some(spill) = &self.spill
            && !locals.is_empty()
            && spill.target.has_states()
        {
            // states of threads that were done before another wrote its states to files: they go there too, so that the
            // groups of a partition are all in its file
            super::workers::each(
                std::mem::take(&mut locals)
                    .into_iter()
                    .map(|local| {
                        move || -> Result<()> {
                            let types = local.group_values.types().to_vec();
                            let mut state = AggregateSinkState::new(types, &self.aggregates);
                            self.merge_groups(&mut state, local)?;
                            self.spill_states(&mut state, &spill.target)
                        }
                    })
                    .collect(),
            )?;
        }
        if let Some(spill) = &self.spill
            && locals.iter().any(|local| local.full)
            && !self.merged_locals.load(Ordering::Relaxed)
            && states.len() == 1
            && states[0].is_fresh()
        {
            let output = self.finish_spilled_threads(spill, locals)?;
            *self.output.lock() = output;
            return Ok(());
        }
        if !locals.is_empty() {
            // what a pipeline on one thread sank, such as the rows a RIGHT join found no match
            // for after its probe, is put together with the states of threads like one of them
            let serial = !states[0].full && !self.merged_locals.load(Ordering::Relaxed);
            if serial && states[0].group_count > 0 {
                let types = states[0].group_values.types().to_vec();
                let mut state = std::mem::replace(&mut states[0], AggregateSinkState::new(types, &self.aggregates));
                if state.table.is_some() {
                    self.flush_table(&mut state, false)?;
                    Self::hand_over_rows(&mut state);
                    state.table = None;
                }
                locals.push(state);
            }
            let held: usize = locals.iter().map(|local| local.reserved).sum();
            // one thread's table that went into its partitions once has each group once there: they are the
            // output as they are, without a table to find them in again
            let empty = states[0].group_count == 0
                && states[0].table.as_ref().is_none_or(GroupTable::is_empty)
                && states[0].parts.is_empty()
                && states[0].runs.is_empty();
            if serial
                && empty
                && locals.len() == 1
                && locals[0].flushes == 1
                && locals[0].runs.is_empty()
                && !locals[0].unlooked
            {
                let local = locals.pop().expect("one state");
                let output = self.output_parts(local)?;
                if let Some(spill) = &self.spill {
                    spill.spilled.store(false, Ordering::Relaxed);
                    spill.pending.lock().clear();
                    spill.memory.release(spill.reserved.swap(0, Ordering::Relaxed));
                } else {
                    temporary::current().release(MemoryTag::HashTable, held);
                }
                *self.output.lock() = output;
                return Ok(());
            }
            let groups: usize = locals.iter().map(AggregateSinkState::groups).sum();
            if serial && locals.len() > 1 && groups >= PARTITIONED_MERGE_GROUPS {
                let output = self.merge_partitioned(locals)?;
                if let Some(spill) = &self.spill {
                    spill.spilled.store(false, Ordering::Relaxed);
                    spill.pending.lock().clear();
                    spill.memory.release(spill.reserved.swap(0, Ordering::Relaxed));
                } else {
                    temporary::current().release(MemoryTag::HashTable, held);
                }
                *self.output.lock() = output;
                return Ok(());
            }
            for local in locals {
                self.merge_groups(&mut states[0], local)?;
            }
        }
        let mut output = Vec::new();
        if let Some(spill) = &self.spill {
            let threads = spill.threads.load(Ordering::Relaxed);
            let pending = self.pending_partitions(&mut states[0], &spill.target, threads)?;
            spill.spilled.store(!pending.is_empty(), Ordering::Relaxed);
            *spill.pending.lock() = pending;
            spill.memory.release(spill.reserved.swap(0, Ordering::Relaxed));
        }
        for (set, state) in self.grouping_sets.iter().zip(states.iter_mut()) {
            self.finish_ordered(state, temporary::current().threads())?;
            self.set_output(set, state, &mut output)?;
            // the output has what it held, and the partitions need the room
            let types = state.group_values.types().to_vec();
            let old = std::mem::replace(state, AggregateSinkState::new(types, &self.aggregates));
            if self.spill.is_none() {
                temporary::current().release(MemoryTag::HashTable, old.reserved);
            }
        }
        *self.output.lock() = output;
        Ok(())
    }

    /// The output of an aggregate whose threads share tables, or, where rows spilled or groups can't be in them, the
    /// groups of the tables as those of one more thread in `locals`, to be put together as others are.
    fn finish_shared(
        &self,
        shared: Arc<SharedGroups>,
        states: &mut [AggregateSinkState],
        locals: &mut Vec<AggregateSinkState>,
    ) -> Result<Option<Vec<DataChunk>>> {
        let shared = Arc::try_unwrap(shared)
            .map_err(|_| Error::new(ErrorKind::Internal, "a thread still adds to the shared groups"))?;
        for local in locals.iter_mut() {
            self.leave_dense(local)?;
        }
        let [state] = states else {
            return Err(Error::new(
                ErrorKind::Internal,
                "shared groups of several grouping sets",
            ));
        };
        let mut alone = !self.merged_locals.load(Ordering::Relaxed)
            && !state.full
            && locals.iter().all(|local| !local.full)
            && (state.is_fresh() || state.table.is_some());
        if alone {
            if !state.is_fresh() {
                // what a pipeline on one thread sank, such as the rows a RIGHT join found no match for
                let types = state.group_values.types().to_vec();
                locals.push(std::mem::replace(
                    state,
                    AggregateSinkState::new(types, &self.aggregates),
                ));
            }
            let tables = &shared;
            let given = super::workers::each(
                locals
                    .iter_mut()
                    .map(|local| move || self.give_shared(tables, local))
                    .collect(),
            )?;
            alone = given.into_iter().all(|given| given);
        }
        let types = state.group_values.types().to_vec();
        if alone {
            locals.clear();
            let types = &types;
            let outputs = super::workers::each(
                shared
                    .into_partitions()
                    .map(|partition| {
                        move || -> Result<Vec<DataChunk>> {
                            let (mut table, spare) = partition.into_table();
                            let texts = table.share_texts();
                            let found = table.found();
                            let mut state = AggregateSinkState::new(types.clone(), &self.aggregates);
                            let mut output = Vec::new();
                            // a chunk at a time, whose states are still in the cache when they are read
                            for slots in found.chunks(STANDARD_VECTOR_SIZE) {
                                state.group_count = slots.len();
                                state.states = table.lists(slots);
                                let keys = GroupValues::Chunk(keys_chunk(&table, &texts, types, slots));
                                let values = std::iter::once(keys);
                                self.set_output_of(&self.grouping_sets[0], &mut state.states, values, &mut output)?;
                            }
                            if let Some(spare) = spare {
                                spare.keep(table);
                            }
                            Ok(output)
                        }
                    })
                    .collect(),
            )?;
            return Ok(Some(outputs.into_iter().flatten().collect()));
        }
        // where threads spilled, the pieces of a partition that has a file wait for it ([`Self::finish_spilled_threads`])
        let files = self.spill.as_ref().filter(|spill| {
            locals.iter().any(|local| local.full)
                && !self.merged_locals.load(Ordering::Relaxed)
                && state.is_fresh()
                && !spill.target.has_states()
        });
        let waits: Vec<bool> = (0..AGGREGATE_PARTITIONS)
            .map(|partition| files.is_some_and(|spill| spill.target.files.has_rows(partition)))
            .collect();
        locals.push(self.split_shared(shared, &types, &waits)?);
        Ok(None)
    }

    /// The groups of the shared tables in pieces by merge partition, as a thread's that has each group once. The query's
    /// threads each read some partitions at a time out: no group is looked up, as it is in one partition only. The pieces
    /// whose spill partition `waits` for its file are made small ([`PartData::wait`]).
    ///
    /// A thread takes what that needs from the memory limit first. One that gets no room puts its partitions back and
    /// stops, unless it is the last, which goes on without: nothing waits for memory, and what has no room in the limit is
    /// done a few partitions after another.
    fn split_shared(&self, shared: SharedGroups, types: &[LogicalType], waits: &[bool]) -> Result<AggregateSinkState> {
        struct Queue {
            left: Vec<FinishedPartition>,
            threads: usize,
        }
        /// What a thread took of the limit for the partitions it is at, which goes back also when it fails.
        struct Room<'a>(Option<&'a AggregateSpill>, usize);
        impl Drop for Room<'_> {
            fn drop(&mut self) {
                if let Room(Some(spill), bytes) = self {
                    spill.memory.release(*bytes);
                }
            }
        }
        // room that was taken for groups that did not come goes back
        if let Some(spill) = &self.spill {
            let unused = shared
                .reserved
                .lock()
                .saturating_sub(shared.bytes.load(Ordering::Relaxed));
            let before = spill
                .reserved
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |reserved| {
                    Some(reserved.saturating_sub(unused))
                })
                .expect("always some");
            spill.memory.release(unused.min(before));
        }
        let left: Vec<FinishedPartition> = shared
            .into_partitions()
            .filter(|partition| partition.most_groups() > 0)
            .collect();
        let threads = temporary::current().threads().clamp(1, left.len().max(1));
        let queue = Mutex::new(Queue { left, threads });
        let failed = AtomicBool::new(false);
        let unlisted = |aggregate: usize, states: &StateList| self.unlisted_bytes_of(aggregate, states);
        let partitions = merge_partitions(false);
        let split = |batch: Vec<FinishedPartition>, parts: &mut Vec<Vec<PartData>>| -> Result<usize> {
            let mut values = Vec::new();
            let mut states: Vec<StateList> = Vec::new();
            for partition in batch {
                let (mut table, spare) = partition.into_table();
                let texts = table.share_texts();
                let found = table.found();
                let chunks = found.chunks(STANDARD_VECTOR_SIZE);
                values.extend(chunks.map(|slots| keys_chunk(&table, &texts, types, slots)));
                let lists = table.lists(&found);
                if let Some(spare) = spare {
                    spare.keep(table);
                }
                match states.is_empty() {
                    true => states = lists,
                    false => states.iter_mut().zip(lists).for_each(|(all, list)| all.append(list)),
                }
            }
            let table = GroupTable::from_values(types.to_vec(), &values)?;
            drop(values);
            let groups = table.len();
            let mut made = Vec::new();
            let bytes = self.partition_table(&table, states, &mut made, partitions);
            drop(table);
            let (mut waiting, mut waiting_bytes) = (0, 0);
            for (partition, pieces) in made.into_iter().enumerate() {
                for mut piece in pieces {
                    if waits[partition % AGGREGATE_PARTITIONS] {
                        waiting += piece.hashes.len();
                        waiting_bytes += piece.wait(unlisted);
                    }
                    parts[partition].push(piece);
                }
            }
            #[cfg(test)]
            if let Some(spill) = &self.spill {
                spill.split.0.fetch_add(groups, Ordering::Relaxed);
            }
            Ok(waiting_bytes + bytes / groups.max(1) * (groups - waiting))
        };
        let work = || -> Result<Vec<Vec<PartData>>> {
            let mut parts: Vec<Vec<PartData>> = (0..partitions).map(|_| Vec::new()).collect();
            while !failed.load(Ordering::Relaxed) {
                super::interrupt::check()?;
                let mut batch = Vec::new();
                {
                    let mut queue = queue.lock();
                    let mut groups = 0;
                    while groups < SPLIT_SHARED_GROUPS
                        && let Some(partition) = queue.left.pop()
                    {
                        groups += partition.most_groups();
                        batch.push(partition);
                    }
                    if batch.is_empty() {
                        queue.threads -= 1;
                        break;
                    }
                }
                let held: usize = batch.iter().map(FinishedPartition::held_bytes).sum();
                let more: usize = batch.iter().map(FinishedPartition::bytes_to_read).sum();
                let mut room = Room(self.spill.as_ref(), 0);
                if let Some(spill) = &self.spill {
                    // (past the aggregate's part of the limit too, as it is only for a short time)
                    if spill.memory.try_grow(more) || spill.memory.try_hold(more) {
                        room.1 = more;
                    } else {
                        let mut queue = queue.lock();
                        if queue.threads > 1 {
                            queue.threads -= 1;
                            queue.left.append(&mut batch);
                            #[cfg(test)]
                            spill.split.1.fetch_add(1, Ordering::Relaxed);
                            break;
                        }
                    }
                }
                let kept = split(batch, &mut parts)?;
                // the pieces are held in place of the partitions, and the rest goes back
                if let Some(spill) = &self.spill {
                    let grown = kept.saturating_sub(held).min(room.1);
                    room.1 -= grown;
                    spill.reserved.fetch_add(grown, Ordering::Relaxed);
                    let less = held.saturating_sub(kept);
                    let before = spill
                        .reserved
                        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |reserved| {
                            Some(reserved.saturating_sub(less))
                        })
                        .expect("always some");
                    spill.memory.release(less.min(before));
                }
            }
            Ok(parts)
        };
        let of_threads = super::workers::parts(threads, threads, |_| {
            work().inspect_err(|_| failed.store(true, Ordering::Relaxed))
        })?;
        debug_assert!(queue.lock().left.is_empty());
        let mut state = AggregateSinkState::new(types.to_vec(), &self.aggregates);
        state.parts = (0..partitions).map(|_| Vec::new()).collect();
        for parts in of_threads {
            for (all, pieces) in state.parts.iter_mut().zip(parts) {
                all.extend(pieces);
            }
        }
        state.part_groups = state.parts.iter().flatten().map(PartData::groups).sum();
        state.flushes = 1;
        Ok(state)
    }

    /// The range of the one group column of a hash aggregate, for a thread that has its states by slot of it.
    fn dense_ranges(&self, state: &AggregateSinkState) -> Option<&[PerfectHashGroup]> {
        state.slots.as_ref()?;
        self.dense.as_deref()
    }

    /// What a state by slot for every one of `slots` takes: the states, the rows that had it, and for each aggregate
    /// those it has not counted ([`SlotState::behind`]).
    fn dense_bytes(&self, state: &AggregateSinkState, slots: usize) -> usize {
        let rows = std::mem::size_of::<u64>();
        slots
            * (rows
                + state
                    .states
                    .iter()
                    .map(|states| states.state_size() + rows)
                    .sum::<usize>())
    }

    /// Whether the state lists of a thread, with room for all the groups its table holds before it goes out, take a
    /// small part of what the thread may have of the memory limit ([`SIZED_LIST_PART`]).
    fn lists_take_little(state: &AggregateSinkState) -> bool {
        let memory = super::temporary::current();
        let group: usize = state.states.iter().map(StateList::state_size).sum();
        let room = group * (state.sink_groups + STANDARD_VECTOR_SIZE);
        room <= memory.limit() / memory.threads().max(1) / SIZED_LIST_PART
    }

    /// Whether states by slot on each thread are much memory for the rows there are to add, so that filling them and
    /// adding them up takes longer than the rows do in tables the threads share ([`Self::start_shared`]): of sums of
    /// DOUBLEs, whose states are the largest. No longer once the thread's table was full and no tables are shared.
    fn slots_are_many(&self, state: &AggregateSinkState) -> bool {
        use crate::function::aggregates::AggregateKind::{AvgDouble, SumDouble};
        let (Some([range]), Some(rows)) = (self.dense.as_deref(), self.most_rows) else {
            return false;
        };
        let slots = 1usize << range.bits;
        if state.flushes > 0
            || (slots as f64) < SHARED_GROUPS_FROM
            || !(self.aggregates.iter()).any(|a| matches!(a.function.kind, SumDouble | AvgDouble))
            || self.aggregates.iter().any(|a| a.filter.is_some())
        {
            return false;
        }
        let Some(slot) = SlotRows::slot_bytes(self.aggregates.iter().map(slot_aggregate), &state.states) else {
            return false;
        };
        let threads = super::temporary::current().threads();
        threads > 1 && (threads * slots * slot) as u64 / MANY_SLOT_BYTES as u64 > rows
    }

    /// Whether a thread that looked its groups up so far is to have its states by slot of the range of its group
    /// column from now on: its rows are many for the range, its groups are a good part of it
    /// ([`DENSE_GROUPS_PART`]), so that others are likely to be in it too, and half of the thread's part of the memory
    /// limit has room for all slots, which are then taken from it. Asked for every chunk, so first what costs nothing.
    fn starts_dense(&self, state: &mut AggregateSinkState) -> Result<bool> {
        let Some([range]) = self.dense.as_deref() else {
            return Ok(false);
        };
        let slots = 1usize << range.bits;
        if !state.may_flush || state.full || state.sink_rows < slots / 4 || !state.runs.is_empty() {
            return Ok(false);
        }
        let Some(table) = state.table.as_ref().filter(|table| !table.has_ordered()) else {
            return Ok(false);
        };
        let Some(spill) = &self.spill else {
            return Ok(false);
        };
        let filled = table.len() >= state.sink_groups;
        if !filled && table.len() < slots / DENSE_GROUPS_PART {
            return Ok(false);
        }
        if self.grouping_sets.len() != 1
            || self.grouping_sets[0].groups.len() != 1
            || self.bytes_per_row() != 0
            || self.aggregates.iter().any(|a| a.distinct || !a.order_by.is_empty())
            || !state.states.iter().all(StateList::is_plain)
        {
            return Ok(false);
        }
        if table.len() < slots / DENSE_GROUPS_PART {
            // the groups it gave its partitions before count too, roughly
            let seen = state.seen_groups.get_or_insert_with(Default::default);
            for &hash in table.hashes() {
                seen.insert(hash);
            }
            if (seen.count().max(0) as usize) < slots / DENSE_GROUPS_PART {
                return Ok(false);
            }
        }
        if self.slots_are_many(state) {
            return Ok(false);
        }
        let memory = super::temporary::current();
        let bytes = self.dense_bytes(state, slots);
        if bytes > memory.limit() / memory.threads().max(1) / 2 {
            return Ok(false);
        }
        // what it holds now counts until it is in the slots
        let Some(taken) = spill.memory.try_grow_ahead(bytes, 0) else {
            return Ok(false);
        };
        spill.reserved.fetch_add(taken, Ordering::Relaxed);
        state.reserved += taken;
        Ok(true)
    }

    /// Gives the thread `state` its states by slot, with those of the groups it has: room for them is taken already
    /// ([`Self::starts_dense`]).
    fn start_dense(&self, state: &mut AggregateSinkState) -> Result<()> {
        let Some(ranges) = self.dense.as_deref() else {
            return Ok(());
        };
        self.flush_table(state, false)?;
        Self::hand_over_rows(state);
        state.table = None;
        state.table_bytes = 0;
        state.dictionary_groups = None;
        state.seen_groups = None;
        state.group_count = 0;
        let slots = 1usize << ranges[0].bits;
        for (states, aggregate) in state.states.iter_mut().zip(&self.aggregates) {
            *states = state_list(aggregate);
        }
        state.bytes = self.dense_bytes(state, slots);
        // the states of all aggregates side by side, where each can be: a row then finds them all in one place
        let side = match self.aggregates.iter().all(|aggregate| aggregate.filter.is_none()) {
            true => SlotRows::new(self.aggregates.iter().map(slot_aggregate), &state.states, slots),
            false => None,
        };
        if side.is_none() {
            for (states, aggregate) in state.states.iter_mut().zip(&self.aggregates) {
                states.resize(slots, aggregate.function.kind);
            }
        }
        state.slots = Some(SlotState {
            rows: vec![0; if side.is_some() { 0 } else { slots }],
            behind: vec![None; self.aggregates.len()],
            ids: Vec::new(),
            side,
        });
        let (parts, runs) = (std::mem::take(&mut state.parts), std::mem::take(&mut state.runs));
        state.part_groups = 0;
        state.unlooked = false;
        self.absorb_dense(ranges, state, parts, runs)
    }

    /// Puts the groups of `parts` and `runs` into the states by slot of `state`, whose counts are settled.
    fn absorb_dense(
        &self,
        ranges: &[PerfectHashGroup],
        state: &mut AggregateSinkState,
        parts: Vec<Vec<PartData>>,
        runs: Vec<OrderedRun>,
    ) -> Result<()> {
        let pieces = parts
            .into_iter()
            .flatten()
            .filter(|part| !part.hashes.is_empty())
            .map(|mut part| Ok((part.take_values()?, part.take_states())))
            .chain(runs.into_iter().map(|run| Ok(run.into_lists())));
        let AggregateSinkState {
            slots: Some(slots),
            states: merged,
            ..
        } = state
        else {
            return Err(Error::new(ErrorKind::Internal, "groups for slots a thread has not"));
        };
        for piece in pieces {
            let (values, states) = piece?;
            if let Some(side) = &mut slots.side {
                let mut ids = Vec::new();
                for chunk in &values {
                    ids.extend(crate::execution::group_table::perfect_hash_slots(ranges, chunk)?);
                }
                let targets: Vec<(u32, u32)> = ids.into_iter().zip(0..).collect();
                if side.absorb(&targets, &states) {
                    continue;
                }
                slots.leave_side(merged);
            }
            let mut targets = Vec::new();
            let mut chunks = Vec::with_capacity(values.len());
            for chunk in &values {
                let found = crate::execution::group_table::perfect_hash_slots(ranges, chunk)?;
                for &slot in &found {
                    // a row more, for the slot to have a group: no aggregate lags behind the rows now
                    slots.rows[slot as usize] += 1;
                }
                targets.extend(found.into_iter().map(|slot| slot as usize));
                chunks.push((chunk.len(), false));
            }
            for ((merged, aggregate), states) in merged.iter_mut().zip(&self.aggregates).zip(states) {
                let before = merged.len();
                merged.absorb(states, &chunks, &targets, before, &mut [], aggregate.function.kind)?;
            }
        }
        Ok(())
    }

    /// The output of threads of which some have their states by slot ([`Self::starts_dense`]), with their counts
    /// settled: the groups of the others go into the slots of those, then threads take a stretch of the slots each, put
    /// the states of all together and give the output of the slots that had a row, in the order of the values.
    fn merge_dense(&self, locals: Vec<AggregateSinkState>) -> Result<Vec<DataChunk>> {
        let ranges = self.dense.as_deref().expect("a thread has its states by slot");
        let (dense, others): (Vec<_>, Vec<_>) = locals.into_iter().partition(|local| local.slots.is_some());
        // those of a few threads for each that has slots, at once: one after the other they took longer than the rest
        // of the merge where half of the threads had seen too few rows for slots
        let count = dense.len();
        let mut given: Vec<_> = dense.into_iter().map(|local| (local, Vec::new())).collect();
        for (i, other) in others.into_iter().enumerate() {
            given[i % count].1.push(other);
        }
        let dense = super::workers::each(
            given
                .into_iter()
                .map(|(mut local, others)| {
                    move || -> Result<AggregateSinkState> {
                        for other in others {
                            self.absorb_dense(ranges, &mut local, other.parts, other.runs)?;
                        }
                        Ok(local)
                    }
                })
                .collect(),
        )?;
        let types = dense[0].group_values.types().to_vec();
        let slots = 1usize << ranges[0].bits;
        let mut dense = dense;
        let side_by_side = |local: &AggregateSinkState| local.slots.as_ref().is_some_and(|slots| slots.side.is_some());
        if dense.iter().all(side_by_side) {
            let sides = dense.into_iter().filter_map(|local| local.slots?.side).collect();
            return self.merge_side_by_side(ranges, &types, slots, sides);
        }
        for local in &mut dense {
            if let Some(slots) = &mut local.slots {
                slots.leave_side(&mut local.states);
            }
        }
        let dense: Vec<(Vec<u64>, Vec<StateList>)> = dense
            .into_iter()
            .filter_map(|local| Some((local.slots?.rows, local.states)))
            .collect();
        let (types, dense) = (&types, &dense);
        let outputs = super::workers::each(
            (0..slots)
                .step_by(DENSE_MERGE_SLOTS)
                .map(|start| {
                    move || -> Result<Vec<DataChunk>> {
                        let range = start..(start + DENSE_MERGE_SLOTS).min(slots);
                        let mut state = AggregateSinkState::new(types.clone(), &self.aggregates);
                        let mut seen = vec![false; range.len()];
                        for (rows, states) in dense {
                            let had: Vec<bool> = rows[range.clone()].iter().map(|&rows| rows > 0).collect();
                            for ((into, states), aggregate) in state.states.iter_mut().zip(states).zip(&self.aggregates)
                            {
                                let states = states.range(range.clone());
                                if into.is_empty() {
                                    *into = states;
                                } else {
                                    into.combine_each(states, aggregate.function.kind, &had)?;
                                }
                            }
                            seen.iter_mut().zip(had).for_each(|(seen, had)| *seen |= had);
                        }
                        state.states.iter_mut().for_each(|states| states.retain_mask(&seen));
                        let found: Vec<u32> = range
                            .zip(&seen)
                            .filter_map(|(slot, &seen)| seen.then_some(slot as u32))
                            .collect();
                        self.dense_output(ranges, types, state, &found)
                    }
                })
                .collect(),
        )?;
        Ok(outputs.into_iter().flatten().collect())
    }

    /// [`Self::merge_dense`] of threads that all have the states of their aggregates side by side.
    fn merge_side_by_side(
        &self,
        ranges: &[PerfectHashGroup],
        types: &[LogicalType],
        slots: usize,
        mut sides: Vec<SlotRows>,
    ) -> Result<Vec<DataChunk>> {
        // the same words in all: for the NULLs of every aggregate that had one on some thread
        let mut nullable = vec![false; self.aggregates.len()];
        for side in &sides {
            nullable
                .iter_mut()
                .zip(side.nullable())
                .for_each(|(all, one)| *all |= one);
        }
        let nullable = &nullable;
        super::workers::each(
            sides
                .iter_mut()
                .map(|side| {
                    move || -> Result<()> {
                        side.make_nullable(nullable);
                        Ok(())
                    }
                })
                .collect(),
        )?;
        let sides = &sides;
        let outputs = super::workers::each(
            (0..slots)
                .step_by(DENSE_MERGE_SLOTS)
                .map(|start| {
                    move || -> Result<Vec<DataChunk>> {
                        let merged = SlotRows::merged(sides, start..(start + DENSE_MERGE_SLOTS).min(slots));
                        let mut found: Vec<u32> = (0..merged.slots() as u32)
                            .filter(|&slot| merged.has_rows(slot as usize))
                            .collect();
                        let mut state = AggregateSinkState::new(types.to_vec(), &self.aggregates);
                        state.states = merged.lists(&found);
                        found.iter_mut().for_each(|slot| *slot += start as u32);
                        self.dense_output(ranges, types, state, &found)
                    }
                })
                .collect(),
        )?;
        Ok(outputs.into_iter().flatten().collect())
    }

    /// The output of the groups of the slots `found`, whose states `state` has.
    fn dense_output(
        &self,
        ranges: &[PerfectHashGroup],
        types: &[LogicalType],
        mut state: AggregateSinkState,
        found: &[u32],
    ) -> Result<Vec<DataChunk>> {
        state.group_count = found.len();
        let values = found.chunks(STANDARD_VECTOR_SIZE).map(|slots| {
            let columns = crate::execution::group_table::perfect_hash_values(ranges, types, slots);
            GroupValues::Chunk(DataChunk::from_columns(columns, slots.len()))
        });
        let mut output = Vec::new();
        self.set_output_of(&self.grouping_sets[0], &mut state.states, values, &mut output)?;
        Ok(output)
    }

    /// The groups of a thread that has its states by slot, with their counts settled, in partitions, as those of a
    /// thread that looked them up are.
    fn leave_dense(&self, local: &mut AggregateSinkState) -> Result<()> {
        let Some(ranges) = self.dense_ranges(local) else {
            return Ok(());
        };
        let Some(mut slots) = local.slots.take() else {
            return Ok(());
        };
        slots.leave_side(&mut local.states);
        let seen: Vec<bool> = slots.rows.iter().map(|&rows| rows > 0).collect();
        let found: Vec<u32> = (0..seen.len() as u32).filter(|&slot| seen[slot as usize]).collect();
        let mut states = std::mem::take(&mut local.states);
        states.iter_mut().for_each(|states| states.retain_mask(&seen));
        let types = local.group_values.types().to_vec();
        let mut hashes = Vec::with_capacity(found.len());
        let mut values = Vec::new();
        for slots in found.chunks(STANDARD_VECTOR_SIZE) {
            let columns = crate::execution::group_table::perfect_hash_values(ranges, &types, slots);
            let chunk = DataChunk::from_columns(columns, slots.len());
            hashes.extend(GroupTable::hash(&chunk)?);
            values.push(chunk);
        }
        let mut hashed = AggregateSinkState::new(types, &self.aggregates);
        hashed.may_flush = true;
        (hashed.bytes, hashed.reserved) = (local.bytes, local.reserved);
        self.absorb_values(&mut hashed, &values, &hashes, states, None)?;
        self.flush_table(&mut hashed, false)?;
        Self::hand_over_rows(&mut hashed);
        hashed.table = None;
        *local = hashed;
        Ok(())
    }

    /// What a chunk gives the groups and the aggregates: the part threads need no lock for.
    fn sink_inputs(&self, chunk: &DataChunk) -> Result<(Vec<Vector>, Vec<AggregateInput>)> {
        let vectors = self
            .groups
            .iter()
            .map(|g| execute(g, chunk))
            .collect::<Result<Vec<_>>>()?;
        let inputs = self
            .aggregates
            .iter()
            .zip(self.rows_by_joined_condition(chunk)?)
            .map(|(a, rows)| Self::aggregate_input(a, chunk, rows))
            .collect::<Result<Vec<_>>>()?;
        Ok((vectors, inputs))
    }

    /// Per aggregate, the rows its condition lets through (that of its FILTER or its CASE), where several have one that
    /// compares a string of the same joined rows with a constant: which conditions hold is told once per build row, and
    /// one pass over the chunk gives each of them its rows. `None` for the other aggregates.
    fn rows_by_joined_condition(&self, chunk: &DataChunk) -> Result<Vec<Option<Vec<usize>>>> {
        let mut rows: Vec<Option<Vec<usize>>> = self.aggregates.iter().map(|_| None).collect();
        let of_joined_string = |condition: &BoundExpr| {
            let BoundExprKind::Comparison { left, right, .. } = &condition.kind else {
                return false;
            };
            let column = match (&left.kind, &right.kind) {
                (BoundExprKind::Reference(column), BoundExprKind::Constant(_))
                | (BoundExprKind::Constant(_), BoundExprKind::Reference(column)) => column,
                _ => return false,
            };
            let column = chunk.column(*column);
            column.physical_type() == pintaildb_common::types::PhysicalType::Varchar
                && column.dictionary_hashes().is_some()
        };
        let conditions: Vec<(usize, &BoundExpr)> = self
            .aggregates
            .iter()
            .enumerate()
            .filter_map(|(at, a)| Some((at, a.filter.as_ref().or_else(|| Some(case_of_column(a)?.0))?)))
            .filter(|(_, condition)| of_joined_string(condition))
            .take(u64::BITS as usize)
            .collect();
        if conditions.len() < 2 {
            return Ok(rows);
        }
        let results = conditions
            .iter()
            .map(|&(at, condition)| Ok((at, execute(condition, chunk)?)))
            .collect::<Result<Vec<_>>>()?;
        // the results by build row, of those that select by the same indices as the first
        let mut joined = Vec::with_capacity(results.len());
        let mut build_rows: &[u32] = &[];
        for (at, result) in &results {
            let Some((sel, child, cache)) = result.dictionary_hashes() else {
                continue;
            };
            let Some(indices) = sel.indices().map(|indices| &indices[..chunk.len()]) else {
                continue;
            };
            if joined.is_empty() {
                build_rows = indices;
            }
            if std::ptr::eq(build_rows, indices) {
                joined.push((*at, child, cache));
            }
        }
        if joined.len() < 2 {
            return Ok(rows);
        }
        // a byte that no name of a function or a comparison starts with, then the other results
        let mut name = vec![0x11u8];
        for (_, _, cache) in &joined[1..] {
            name.extend_from_slice(&cache.id().to_le_bytes());
        }
        let cache = joined[0].2;
        let derived = cache.derived(&name, || {
            let mut masks = Vector::new(LogicalType::UBIGINT, cache.rows().max(1));
            masks.prepare_flat(cache.rows());
            let out = &mut masks.data_mut::<u64>()[..cache.rows()];
            out.fill(0);
            for (bit, (_, child, _)) in joined.iter().enumerate() {
                let holds = child.to_unified(cache.rows());
                let data = holds.data::<bool>();
                for (row, mask) in out.iter_mut().enumerate() {
                    *mask |= u64::from(holds.is_valid(row) && data[holds.sel.get(row)]) << bit;
                }
            }
            Ok(masks)
        })?;
        let Some((masks, _)) = derived else {
            return Ok(rows);
        };
        let masks = masks.to_unified(cache.rows());
        let masks = masks.data::<u64>();
        let mut lists: Vec<Vec<usize>> = joined
            .iter()
            .map(|_| Vec::with_capacity(chunk.len() / joined.len() * 2))
            .collect();
        for (row, &build_row) in build_rows.iter().enumerate() {
            let mut mask = masks[build_row as usize];
            while mask != 0 {
                lists[mask.trailing_zeros() as usize].push(row);
                mask &= mask - 1;
            }
        }
        for ((at, ..), list) in joined.iter().zip(lists) {
            rows[*at] = Some(list);
        }
        Ok(rows)
    }

    /// Whether the states of threads can wait to be put together by partition: one grouping set with
    /// groups, and aggregates that keep nothing apart (DISTINCT, ORDER BY).
    fn partitioned_merge(&self) -> bool {
        self.grouping_sets.len() == 1
            && !self.grouping_sets[0].groups.is_empty()
            && self.aggregates.iter().all(|a| !a.distinct && a.order_by.is_empty())
    }

    /// The states of threads of which some spilled, all of their groups in pieces by merge partition
    /// (`RadixPartitionedHashTable::Finalize` with external partitions): the pieces of a partition that has spilled
    /// rows wait for it, to be aggregated with them when it is read; the others are put together by partition now,
    /// and are the output. What the waiting pieces hold stays taken from the limit until their partition is read.
    fn finish_spilled_threads(
        &self,
        spill: &AggregateSpill,
        mut locals: Vec<AggregateSinkState>,
    ) -> Result<Vec<DataChunk>> {
        let types = locals[0].group_values.types().to_vec();
        let files = spill.target.take()?;
        debug_assert_eq!(merge_partitions(false) % AGGREGATE_PARTITIONS, 0);
        debug_assert_eq!(merge_partitions(true) % AGGREGATE_PARTITIONS, 0);
        // the spill partition of a piece's groups, by the same bits of their hashes
        let waits = |merge_partition: usize| files[merge_partition % AGGREGATE_PARTITIONS].is_some();
        let unlisted = |aggregate: usize, states: &StateList| self.unlisted_bytes_of(aggregate, states);
        // runs of a table read in order go into pieces like the groups of other tables: on threads, a run each, as
        // they have nearly all the groups of a table that is in the order of its key. The pieces that wait are made
        // small there, so that only the runs the threads are at take more than they did
        let runs: Vec<(usize, usize, OrderedRun)> = locals
            .iter_mut()
            .enumerate()
            .flat_map(|(index, local)| {
                let partitions = match local.parts.is_empty() {
                    true => merge_partitions(false),
                    false => local.parts.len(),
                };
                std::mem::take(&mut local.runs)
                    .into_iter()
                    .map(move |run| (index, partitions, run))
            })
            .collect();
        let of_runs = super::workers::each(
            runs.into_iter()
                .map(|(index, partitions, run)| {
                    let types = &types;
                    move || -> Result<_> {
                        let (values, states) = run.into_lists();
                        let table = GroupTable::from_values(types.clone(), &values)?;
                        drop(values);
                        let mut parts = Vec::new();
                        self.partition_table(&table, states, &mut parts, partitions);
                        let mut bytes = vec![0usize; AGGREGATE_PARTITIONS];
                        for (merge_partition, pieces) in parts.iter_mut().enumerate().filter(|(p, _)| waits(*p)) {
                            for piece in pieces {
                                bytes[merge_partition % AGGREGATE_PARTITIONS] += piece.wait(unlisted);
                            }
                        }
                        Ok((index, parts, bytes))
                    }
                })
                .collect(),
        )?;
        let mut pieces: Vec<Vec<PartData>> = (0..AGGREGATE_PARTITIONS).map(|_| Vec::new()).collect();
        let mut pieces_bytes = vec![0usize; AGGREGATE_PARTITIONS];
        // each thread's pieces, then those of its runs: of rows with equal keys, `arg_min` and `arg_max` keep the first
        let mut of_runs = of_runs.into_iter().peekable();
        for (index, local) in locals.iter_mut().enumerate() {
            let local = &mut local.parts;
            for (merge_partition, parts) in local.iter_mut().enumerate().filter(|(p, _)| waits(*p)) {
                let partition = merge_partition % AGGREGATE_PARTITIONS;
                for mut piece in std::mem::take(parts) {
                    pieces_bytes[partition] += piece.wait(unlisted);
                    pieces[partition].push(piece);
                }
            }
            while let Some((_, parts, bytes)) = of_runs.next_if(|(of, ..)| *of == index) {
                for (total, bytes) in pieces_bytes.iter_mut().zip(bytes) {
                    *total += bytes;
                }
                if local.is_empty() {
                    *local = (0..parts.len()).map(|_| Vec::new()).collect();
                }
                for (merge_partition, parts) in parts.into_iter().enumerate() {
                    match waits(merge_partition) {
                        true => pieces[merge_partition % AGGREGATE_PARTITIONS].extend(parts),
                        false => local[merge_partition].extend(parts),
                    }
                }
            }
        }
        let output = match locals
            .iter()
            .any(|local| local.parts.iter().any(|parts| !parts.is_empty()))
        {
            true => self.merge_parts(locals)?,
            false => Vec::new(),
        };
        let pending: Vec<PendingPartition> = files
            .into_iter()
            .enumerate()
            .filter_map(|(partition, file)| {
                file.map(|file| PendingPartition {
                    file: Some(file),
                    rows: None,
                    level: 1,
                    groups: None,
                    pieces: std::mem::take(&mut pieces[partition]),
                    pieces_bytes: pieces_bytes[partition],
                })
            })
            .collect();
        // what the threads took goes back, but for what the waiting pieces hold
        let waiting: usize = pending.iter().map(|partition| partition.pieces_bytes).sum();
        let reserved = spill.reserved.load(Ordering::Relaxed);
        let given = reserved.saturating_sub(waiting);
        spill.reserved.store(reserved - given, Ordering::Relaxed);
        spill.memory.release(given);
        spill.spilled.store(!pending.is_empty(), Ordering::Relaxed);
        *spill.pending.lock() = pending;
        Ok(output)
    }

    /// What a state of aggregate `aggregate` takes in `states`, if they don't say what they hold: an estimate.
    fn unlisted_bytes_of(&self, aggregate: usize, states: &StateList) -> usize {
        match states.listed_bytes() {
            Some(_) => 0,
            None => self.state_bytes_of(&self.aggregates[aggregate]),
        }
    }

    /// `RadixPartitionedHashTable::Finalize` on threads: the groups of each thread's state go into
    /// partitions by the hash of their key, then each partition is put together and gives its output
    /// on a thread of its own. The groups come out in partition order.
    fn merge_partitioned(&self, locals: Vec<AggregateSinkState>) -> Result<Vec<DataChunk>> {
        let threads = std::thread::available_parallelism().map_or(4, |n| n.get());
        let partitions = (threads * 2).next_power_of_two();
        if locals.iter().all(|local| local.group_count == 0) {
            // the groups of every thread are in their partitions
            return self.merge_parts(locals);
        }
        // split each thread's state, on threads
        let split: Vec<Vec<AggregateSinkState>> = super::workers::each(
            locals
                .into_iter()
                .map(|local| move || self.split_state(local, partitions))
                .collect(),
        )?;
        // partition p of every thread, together
        let mut by_partition: Vec<Vec<AggregateSinkState>> = (0..partitions).map(|_| Vec::new()).collect();
        for parts in split {
            for (p, part) in parts.into_iter().enumerate() {
                if part.group_count > 0 {
                    by_partition[p].push(part);
                }
            }
        }
        let set = &self.grouping_sets[0];
        let outputs: Vec<Vec<DataChunk>> = super::workers::each(
            by_partition
                .into_iter()
                .filter(|parts| !parts.is_empty())
                .map(|parts| {
                    move || -> Result<Vec<DataChunk>> {
                        let types = parts[0].group_values.types().to_vec();
                        let mut merged = AggregateSinkState::new(types, &self.aggregates);
                        let groups = parts.iter().map(|part| part.group_count).sum();
                        merged.group_ids.reserve(groups);
                        merged.states.iter_mut().for_each(|states| states.reserve_exact(groups));
                        for part in parts {
                            self.merge_groups(&mut merged, part)?;
                        }
                        let mut output = Vec::new();
                        self.set_output(set, &mut merged, &mut output)?;
                        Ok(output)
                    }
                })
                .collect(),
        )?;
        Ok(outputs.into_iter().flatten().collect())
    }

    /// Whether the groups of this aggregate are in tables, and so go to spill partitions by their hash: they are
    /// for one grouping set, with aggregates that keep nothing by key, of types a table takes.
    fn spills_by_hash(&self) -> bool {
        self.groups_in_table() && {
            let set = &self.grouping_sets[0];
            let types: Vec<LogicalType> = set.groups.iter().map(|&g| self.groups[g].return_type.clone()).collect();
            GroupTable::supports(&types)
        }
    }

    /// Groups `ids` of `source`, whose states per aggregate are `states` in that order, into the table of `into`, each
    /// a group of it or with its state combined with the one of the group it is: the values of each copied once.
    fn absorb(
        &self,
        into: &mut AggregateSinkState,
        source: &GroupTable,
        ids: &[usize],
        states: Vec<StateList>,
    ) -> Result<()> {
        let values: Vec<DataChunk> = ids
            .chunks(STANDARD_VECTOR_SIZE)
            .map(|part| source.gather(part))
            .collect();
        let hashes: Vec<u64> = ids.iter().map(|&id| source.hashes()[id]).collect();
        self.absorb_values(into, &values, &hashes, states, None)
    }

    /// [`Self::absorb`] of groups whose values are the rows of `values`, with `hashes` and `states` in that order.
    /// `new_values` gets the values of the groups new to `into`, in the order of their ids: rows of `values`.
    fn absorb_values(
        &self,
        into: &mut AggregateSinkState,
        values: &[DataChunk],
        hashes: &[u64],
        states: Vec<StateList>,
        mut new_values: Option<&mut Vec<DataChunk>>,
    ) -> Result<()> {
        if into.table.is_none() {
            if into.group_count > 0 {
                return Err(Error::new(
                    ErrorKind::Internal,
                    "groups in a table can't join groups by key",
                ));
            }
            into.table = Some(GroupTable::new(into.group_values.types().to_vec())?);
        }
        let table = into.table.as_mut().expect("made above");
        let mut targets = Vec::with_capacity(hashes.len());
        // per chunk, its rows and whether each is a new group, in the order of the rows: groups of threads that
        // read different parts of a table in the order of its key are mostly those
        let mut chunks: Vec<(usize, bool)> = Vec::with_capacity(values.len());
        let mut offset = 0;
        for chunk in values {
            let (found, new_rows) = table.find_or_create(chunk, &hashes[offset..offset + chunk.len()])?;
            let whole = new_rows.len() == chunk.len() && new_rows.iter().enumerate().all(|(i, &row)| row as usize == i);
            if let Some(new_values) = new_values.as_deref_mut() {
                if whole {
                    new_values.push(chunk.clone());
                } else if !new_rows.is_empty() {
                    let count = new_rows.len();
                    let mut made = chunk.clone();
                    made.slice(&SelectionVector::from_vec(new_rows), count);
                    new_values.push(made);
                }
            }
            chunks.push((chunk.len(), whole));
            targets.extend(found);
            offset += chunk.len();
        }
        let before = into.group_count;
        into.group_count = table.len();
        // the groups new here that have a state yet: groups from several tables of one thread can be the same
        let mut placed = vec![false; into.group_count - before];
        for (i, (aggregate, sourced)) in self.aggregates.iter().zip(states).enumerate() {
            let merged = &mut into.states[i];
            merged.reserve(into.group_count - merged.len());
            placed.fill(false);
            merged.absorb(sourced, &chunks, &targets, before, &mut placed, aggregate.function.kind)?;
        }
        Ok(())
    }

    /// [`Self::absorb_values`] of `part` for [`Self::merge_parts`], where only groups whose hash is in `shared` go
    /// into `table`, whose groups have the ids `ids_of_table`; the others are new groups, as no other group can be
    /// the same. Ids are given in the order of the rows, and `values` gets the values of the new groups in it.
    fn absorb_apart(
        &self,
        into: &mut AggregateSinkState,
        lookup: &mut MergeLookup,
        first: usize,
        mut part: PartData,
        values: &mut Vec<GroupValues>,
    ) -> Result<()> {
        let MergeLookup {
            table,
            ids_of_table,
            shared,
        } = lookup;
        let before = into.group_count;
        let mut next = before;
        let mut targets = Vec::with_capacity(part.hashes.len());
        // the groups a vector at a time; rows of a partition are gathered only for the groups other parts may have
        // too, which the table finds, and the output gathers those of the new groups
        let part_values = part.group_values()?;
        let mut chunks: Vec<(usize, bool)> = Vec::with_capacity(part_values.len());
        let mut offset = 0;
        for group_values in part_values {
            let count = group_values.len();
            let hashes = &part.hashes[offset..offset + count];
            offset += count;
            let in_table = shared.rows_of(first + offset - count, count);
            let mut found = Vec::new();
            if !in_table.is_empty() {
                let rows = match &group_values {
                    GroupValues::Chunk(chunk) => {
                        let mut rows = chunk.clone();
                        rows.slice(&SelectionVector::from_vec(in_table.clone()), in_table.len());
                        rows
                    }
                    GroupValues::Rows(data, ids) => {
                        let ids: Vec<u32> = in_table.iter().map(|&row| ids[row as usize]).collect();
                        GroupValues::Rows(data.clone(), ids).into_chunk()
                    }
                };
                let row_hashes: Vec<u64> = in_table.iter().map(|&row| hashes[row as usize]).collect();
                found = table.find_or_create(&rows, &row_hashes)?.0;
            }
            // the rows between those the table found are new groups of their own, the next ids in a run
            let mut new_rows = Vec::with_capacity(count);
            let mut row = 0u32;
            for (entry, at) in found.into_iter().zip(in_table.iter().copied()) {
                let run = (at - row) as usize;
                targets.extend(next..next + run);
                new_rows.extend(row..at);
                next += run;
                if entry >= ids_of_table.len() {
                    ids_of_table.resize(entry + 1, usize::MAX);
                }
                if ids_of_table[entry] == usize::MAX {
                    ids_of_table[entry] = next;
                    next += 1;
                    new_rows.push(at);
                }
                targets.push(ids_of_table[entry]);
                row = at + 1;
            }
            let run = count - row as usize;
            targets.extend(next..next + run);
            new_rows.extend(row..count as u32);
            next += run;
            let whole = new_rows.len() == count;
            match group_values {
                _ if new_rows.is_empty() => {}
                group_values if whole => values.push(group_values),
                GroupValues::Chunk(chunk) => {
                    let kept = new_rows.len();
                    let mut made = chunk;
                    made.slice(&SelectionVector::from_vec(new_rows), kept);
                    values.push(GroupValues::Chunk(made));
                }
                GroupValues::Rows(data, ids) => {
                    let ids = new_rows.iter().map(|&row| ids[row as usize]).collect();
                    values.push(GroupValues::Rows(data, ids));
                }
            }
            chunks.push((count, whole));
        }
        into.group_count = next;
        // the ids of new groups are the next ones in the order of the rows, as given above
        for (i, (aggregate, sourced)) in self.aggregates.iter().zip(part.states).enumerate() {
            let merged = &mut into.states[i];
            merged.reserve(next - merged.len());
            let kind = aggregate.function.kind;
            match sourced {
                PieceStates::Own(states) => merged.absorb_in_order(states, &chunks, &targets, kind)?,
                PieceStates::Table(states) => {
                    merged.absorb_selected_in_order(&states, &part.ids, &chunks, &targets, kind)?;
                }
                PieceStates::Packed(_) => unreachable!("pieces that wait for a file join its rows"),
            }
        }
        Ok(())
    }

    /// The output of the groups of one state that are each in its partitions once, partition by partition, in the
    /// order they are there: the order a table they went into would give them in.
    fn output_parts(&self, local: AggregateSinkState) -> Result<Vec<DataChunk>> {
        let set = &self.grouping_sets[0];
        let types = local.group_values.types().to_vec();
        let mut output = Vec::new();
        for mut part in local.parts.into_iter().flatten() {
            if part.hashes.is_empty() {
                continue;
            }
            let values = part.group_values()?;
            let mut state = AggregateSinkState::new(types.clone(), &self.aggregates);
            state.group_count = part.hashes.len();
            state.states = part.take_states();
            self.set_output_of(set, &mut state.states, values.into_iter(), &mut output)?;
        }
        Ok(output)
    }

    /// [`Self::merge_partitioned`] of states whose groups are in partitions (`RadixPartitionedHashTable::Finalize`):
    /// each partition puts what every thread has of it in a table of its own, and gives its output, on threads that
    /// take partitions until there are none.
    fn merge_parts(&self, locals: Vec<AggregateSinkState>) -> Result<Vec<DataChunk>> {
        let set = &self.grouping_sets[0];
        let types = locals[0].group_values.types().to_vec();
        // the threads' partitions, or the fewest when they differ: the groups of a thread's partition `p` of more
        // are those of its partition `p % partitions` of fewer ([`merge_partitions`])
        let counts = locals.iter().map(|local| local.parts.len()).filter(|&count| count > 0);
        let partitions = counts.min().unwrap_or_else(|| merge_partitions(false));
        let mut by_partition: Vec<Vec<PartData>> = (0..partitions).map(|_| Vec::new()).collect();
        let mut runs: Vec<OrderedRun> = Vec::new();
        for local in locals {
            for (p, parts) in local.parts.into_iter().enumerate() {
                by_partition[p % partitions].extend(parts);
            }
            runs.extend(local.runs);
        }
        if !runs.is_empty() {
            // in the order of their values, each run ends where the next starts or before it when no two have a
            // group in common but that one
            runs.sort_by_key(|run| run.range);
            let apart = runs.windows(2).all(|pair| pair[0].range.1 <= pair[1].range.0);
            if apart && by_partition.iter().all(Vec::is_empty) {
                return self.merge_runs(runs, &types);
            }
            // runs that overlap, or groups in partitions besides: the runs into partitions too, on threads
            let types = &types;
            let pieces = super::workers::each(
                runs.into_iter()
                    .map(|run| {
                        move || -> Result<Vec<Vec<PartData>>> {
                            let (values, states) = run.into_lists();
                            let table = GroupTable::from_values(types.clone(), &values)?;
                            let mut parts = Vec::new();
                            self.partition_table(&table, states, &mut parts, partitions);
                            Ok(parts)
                        }
                    })
                    .collect(),
            );
            for parts in pieces? {
                for (p, parts) in parts.into_iter().enumerate() {
                    by_partition[p].extend(parts);
                }
            }
        }
        // adjacent partitions together until they have enough groups for a table of their own; a group is in one
        // partition, so a table of several still has each group once
        let mut tasks: Vec<Vec<PartData>> = Vec::new();
        let mut task_groups = 0;
        for parts in by_partition.into_iter().filter(|parts| !parts.is_empty()) {
            if tasks.is_empty() || task_groups >= MIN_MERGE_TASK_GROUPS {
                tasks.push(Vec::new());
                task_groups = 0;
            }
            task_groups += parts.iter().map(|part| part.hashes.len()).sum::<usize>();
            tasks.last_mut().expect("pushed above").extend(parts);
        }
        let partitions = tasks.len();
        let work: Vec<Mutex<Vec<PartData>>> = tasks.into_iter().map(Mutex::new).collect();
        let outputs: Vec<Mutex<Vec<DataChunk>>> = (0..partitions).map(|_| Mutex::default()).collect();
        let next = AtomicUsize::new(0);
        let merge = |parts: Vec<PartData>| -> Result<Vec<DataChunk>> {
            let mut merged = AggregateSinkState::new(types.clone(), &self.aggregates);
            let total: usize = parts.iter().map(|part| part.hashes.len()).sum();
            // most groups are in one thread's part only: a group whose hash no other group of the parts has is one
            // of its own, which needs no table to be found in again
            let shared = SharedHashes::of(&parts, total);
            // room for every group that may be another's, as if none were the same, so that the table grows once
            // (`GetCapacityForCount(partition.data->Count())`)
            let mut table = GroupTable::new(types.clone())?;
            table.reserve(shared.len())?;
            merged.states.iter_mut().for_each(|states| states.reserve(total));
            let mut lookup = MergeLookup {
                table,
                ids_of_table: Vec::new(),
                shared,
            };
            // the values of the groups in the order of their ids, as the parts had them: the table has them for
            // comparing, and reading them back out of its rows would copy each a second time
            let mut values = Vec::new();
            let mut first = 0;
            for part in parts {
                let count = part.hashes.len();
                self.absorb_apart(&mut merged, &mut lookup, first, part, &mut values)?;
                first += count;
            }
            let mut output = Vec::new();
            self.set_output_of(set, &mut merged.states, values.into_iter(), &mut output)?;
            Ok(output)
        };
        // as many threads as the query has (`threads`), not one per core: with every core, the merge took 16 threads
        // on an 8-core machine with two threads a core, at `SET threads=8` (or 2)
        let threads = super::temporary::current().threads().clamp(1, partitions.max(1));
        super::workers::scoped(threads, |_| -> Result<()> {
            loop {
                let p = next.fetch_add(1, Ordering::Relaxed);
                if p >= partitions {
                    return Ok(());
                }
                let parts = std::mem::take(&mut *work[p].lock());
                if !parts.is_empty() {
                    *outputs[p].lock() = merge(parts)?;
                }
            }
        })
        .into_iter()
        .collect::<Result<()>>()?;
        Ok(outputs.into_iter().flat_map(Mutex::into_inner).collect())
    }

    /// [`Self::merge_parts`] of runs in the order of their values that share no group but the one a run ends with
    /// and the next starts with (a group whose rows two threads read): the state of that one is put together, and
    /// each run gives its output as it is, with no lookup. The groups come out in the order of their values.
    fn merge_runs(&self, mut runs: Vec<OrderedRun>, types: &[LogicalType]) -> Result<Vec<DataChunk>> {
        /// The states as a list, which they are from then on.
        fn as_list(states: &mut RunStates) -> &mut StateList {
            if let RunStates::Packed(packed) = states {
                *states = RunStates::List(packed.range(0..packed.len()));
            }
            match states {
                RunStates::List(list) => list,
                RunStates::Packed(_) => unreachable!("made a list above"),
            }
        }
        for next in 1..runs.len() {
            let (before, after) = runs.split_at_mut(next);
            let (run, next) = (&mut before[next - 1], &mut after[0]);
            if run.range.1 != next.range.0 {
                continue;
            }
            // the last group of the run goes into the first of the next, and leaves the run
            for ((aggregate, states), next_states) in self.aggregates.iter().zip(&mut run.states).zip(&mut next.states)
            {
                let kind = aggregate.function.kind;
                // (one of the sums may not fit any more, and few runs share a group where nearly every row is one)
                let (states, next_states) = (as_list(states), as_list(next_states));
                let (Some(state), false) = (states.pop(), next_states.is_empty()) else {
                    return Err(Error::new(ErrorKind::Internal, "a run of groups without a state"));
                };
                next_states.combine_at(0, state, kind)?;
            }
            if let Some(chunk) = run.values.last_mut() {
                let count = chunk.len() - 1;
                chunk.set_len(count);
                if count == 0 {
                    run.values.pop();
                }
            }
        }
        let set = &self.grouping_sets[0];
        let outputs = super::workers::each(
            runs.into_iter()
                .map(|run| {
                    move || -> Result<Vec<DataChunk>> {
                        let mut state = AggregateSinkState::new(types.to_vec(), &self.aggregates);
                        let mut output = Vec::new();
                        let packed: Option<Vec<&PackedStates>> = run
                            .states
                            .iter()
                            .map(|states| match states {
                                RunStates::Packed(packed) => Some(packed),
                                RunStates::List(_) => None,
                            })
                            .collect();
                        if let Some(packed) = packed {
                            // a chunk at a time: the lists of its states stay in the caches
                            let mut first = 0;
                            for chunk in run.values {
                                let groups = first..first + chunk.len();
                                first = groups.end;
                                state.states = packed.iter().map(|packed| packed.range(groups.clone())).collect();
                                let values = std::iter::once(GroupValues::Chunk(chunk));
                                self.set_output_of(set, &mut state.states, values, &mut output)?;
                            }
                            return Ok(output);
                        }
                        let (values, states) = run.into_lists();
                        state.states = states;
                        self.set_output_of(
                            set,
                            &mut state.states,
                            values.into_iter().map(GroupValues::Chunk),
                            &mut output,
                        )?;
                        Ok(output)
                    }
                })
                .collect(),
        );
        Ok(outputs?.into_iter().flatten().collect())
    }

    /// The groups of `state` in `partitions` states, by the hash of their key.
    fn split_state(&self, state: AggregateSinkState, partitions: usize) -> Result<Vec<AggregateSinkState>> {
        use std::hash::{BuildHasher, BuildHasherDefault};
        let AggregateSinkState {
            group_ids,
            group_values,
            group_count,
            states,
            ..
        } = state;
        let types = group_values.types().to_vec();
        let mut parts: Vec<AggregateSinkState> = (0..partitions)
            .map(|_| {
                let mut part = AggregateSinkState::new(types.clone(), &self.aggregates);
                part.states.iter_mut().for_each(StateList::clear);
                part
            })
            .collect();
        let hasher = BuildHasherDefault::<pintaildb_common::sort_key::KeyHasher>::default();
        let mut keys: Vec<Option<RowKey>> = vec![None; group_count];
        let mut partition_of = vec![0usize; group_count];
        let mut counts = vec![0usize; partitions];
        for (key, id) in group_ids {
            partition_of[id] = (hasher.hash_one(&key) >> 32) as usize & (partitions - 1);
            counts[partition_of[id]] += 1;
            keys[id] = Some(key);
        }
        // each part is as large as it gets from the start, so that nothing is copied to grow
        for (part, count) in parts.iter_mut().zip(&counts) {
            part.ordered_keys.reserve_exact(*count);
            part.states.iter_mut().for_each(|states| states.reserve_exact(*count));
        }
        // the values of the groups, chunk by chunk, into their partitions
        let mut first = 0;
        let mut rows: Vec<Vec<u32>> = vec![Vec::new(); partitions];
        for chunk in group_values.chunks() {
            for row in 0..chunk.len() {
                rows[partition_of[first + row]].push(row as u32);
            }
            for (p, rows) in rows.iter_mut().enumerate().filter(|(_, rows)| !rows.is_empty()) {
                let count = rows.len();
                let mut values = chunk.clone();
                values.slice(&SelectionVector::from_vec(std::mem::take(rows)), count);
                parts[p].group_values.append(&values);
            }
            first += chunk.len();
        }
        // the keys and states, in the order of the values
        for (id, key) in keys.into_iter().enumerate() {
            let part = &mut parts[partition_of[id]];
            part.ordered_keys.push(key.expect("a key per group"));
            part.group_count += 1;
        }
        for (i, sourced) in states.into_iter().enumerate() {
            for (part, list) in parts.iter_mut().zip(sourced.partition(|id| partition_of[id], &counts)) {
                part.states[i] = list;
            }
        }
        Ok(parts)
    }

    /// `CombineStates`: the groups of a thread go into `state`.
    fn merge_groups(&self, state: &mut AggregateSinkState, mut local: AggregateSinkState) -> Result<()> {
        // what the groups hold of the limit goes with them
        state.bytes += std::mem::take(&mut local.bytes);
        state.reserved += std::mem::take(&mut local.reserved);
        let counted = local.condensed.bytes;
        // a table whose rows are in partitions gives its groups to its pieces, and the rows with them
        if local.table.as_ref().is_some_and(GroupTable::has_partitions) {
            self.flush_table(&mut local, false)?;
            Self::hand_over_rows(&mut local);
            local.table = None;
        }
        for mut part in std::mem::take(&mut local.parts).into_iter().flatten() {
            if !part.hashes.is_empty() {
                let values = part.take_values()?;
                let states = part.take_states();
                self.absorb_values(state, &values, &part.hashes, states, None)?;
            }
        }
        for run in std::mem::take(&mut local.runs) {
            let (values, states) = run.into_lists();
            let mut hashes = Vec::new();
            for chunk in &values {
                hashes.extend(GroupTable::hash(chunk)?);
            }
            self.absorb_values(state, &values, &hashes, states, None)?;
        }
        // a thread that found no group of a set with groups adds nothing (a set without them has its one group)
        if local.table.is_none() && local.group_count == 0 && !local.group_values.types().is_empty() {
            return Ok(());
        }
        if let Some(mut table) = local.table.take() {
            table.store_ordered()?;
            let ids: Vec<usize> = (0..table.len()).collect();
            return self.absorb(state, &table, &ids, local.states);
        }
        if state.table.is_some() {
            return Err(Error::new(
                ErrorKind::Internal,
                "groups by key can't join groups in a table",
            ));
        }
        let AggregateSinkState {
            group_ids,
            ordered_keys,
            group_values,
            group_count,
            states,
            ..
        } = local;
        let groups_before = state.group_count;
        // a set without groups has its one group on both sides
        let mut targets = vec![0; group_count];
        if !group_ids.is_empty() || !ordered_keys.is_empty() {
            let mut keys: Box<dyn Iterator<Item = RowKey>> = if ordered_keys.is_empty() {
                let mut keys: Vec<Option<RowKey>> = vec![None; group_count];
                for (key, id) in group_ids {
                    keys[id] = Some(key);
                }
                Box::new(keys.into_iter().map(|key| key.expect("a key per group")))
            } else {
                Box::new(ordered_keys.into_iter())
            };
            let mut first = 0;
            for chunk in group_values.chunks() {
                let mut new_rows = Vec::new();
                for row in 0..chunk.len() {
                    let key = keys.next().expect("a key per group");
                    let next = state.group_count;
                    let id = *state.group_ids.entry(key).or_insert(next);
                    if id == next {
                        state.group_count += 1;
                        new_rows.push(row as u32);
                    }
                    targets[first + row] = id;
                }
                if new_rows.len() == chunk.len() {
                    state.group_values.append(chunk);
                } else if !new_rows.is_empty() {
                    let new_count = new_rows.len();
                    let mut values = chunk.clone();
                    values.slice(&SelectionVector::from_vec(new_rows), new_count);
                    state.group_values.append(&values);
                }
                first += chunk.len();
            }
            if self.spill.is_none() {
                check_buffered(&state.group_values)?;
            }
        }
        for (i, (aggregate, sourced)) in self.aggregates.iter().zip(states).enumerate() {
            let kind = aggregate.function.kind;
            let merged = state.states[i].states_mut();
            merged.resize(state.group_count, kind.initial_state());
            for (group, source) in sourced.into_states().into_iter().enumerate() {
                let slot = &mut merged[targets[group]];
                if targets[group] >= groups_before && !group_values.types().is_empty() {
                    // a group that is new here has no state yet, and no other group of `local` is it
                    *slot = source;
                    continue;
                }
                let current = std::mem::replace(slot, kind.initial_state());
                *slot = combine_states(kind, current, source)?;
            }
        }
        self.correct_merged(state, counted);
        Ok(())
    }

    /// Takes what [`Self::sink_inputs`] made of a chunk into `states`.
    fn sink_into(
        &self,
        chunk: &DataChunk,
        (vectors, inputs): &(Vec<Vector>, Vec<AggregateInput>),
        states: &mut [AggregateSinkState],
    ) -> Result<()> {
        // the totals of rows by group that a Parquet scan worked out for a row group, a row of the chunk each
        let totals = crate::function::aggregates::GroupTotals::of(chunk);
        // what the states grew by that say what they take: those of all grouping sets are counted with the first
        let mut grown = 0;
        let user_defined = states.first().is_some_and(|state| state.user_defined);
        let groups_of = |states: &[AggregateSinkState]| -> usize {
            states
                .iter()
                .map(|state| state.states.first().map_or(0, StateList::len))
                .sum()
        };
        let groups_before = if user_defined { groups_of(states) } else { 0 };
        for (set, state) in self.grouping_sets.iter().zip(states.iter_mut()) {
            if totals.is_none() && self.sink_entries(set, vectors, inputs, chunk.len(), state)? {
                continue;
            }
            if totals.is_none()
                && (self.sink_shared(set, vectors, inputs, chunk.len(), state)?
                    || self.sink_slots_at_once(set, vectors, inputs, chunk.len(), state)?)
            {
                continue;
            }
            if let Some(slots) = &mut state.slots {
                slots.leave_side(&mut state.states);
            }
            let found = self.find_groups(set, vectors, chunk.len(), state)?;
            if let Some(totals) = &totals {
                let ids = found.ids();
                if let Some(slots) = &mut state.slots {
                    for (i, states) in state.states.iter_mut().enumerate() {
                        slots.settle(i, ids, states)?;
                    }
                }
                for (i, aggregate) in self.aggregates.iter().enumerate() {
                    let column = totals.of_aggregate.get(i).copied().flatten();
                    for (row, &group) in ids.iter().enumerate() {
                        let read = column.map(|column| (totals.sums[column][row], totals.valid[column][row]));
                        aggregate
                            .function
                            .add_totals(&mut state.states[i], group, totals.rows[row], read)?;
                    }
                }
                continue;
            }
            // the rows of the aggregates without a filter are the same: made once, if one needs them
            let mut all_rows: Option<Vec<(usize, usize)>> = None;
            // the rows in the order of their groups, made once for the aggregates that add a group's values together
            let mut clustered: Option<Option<ClusteredRows>> = None;
            let ungrouped = set.groups.is_empty();
            for (i, (aggregate, input)) in self.aggregates.iter().zip(inputs).enumerate() {
                let plain = input.filtered.is_none() && input.distinct.is_none() && input.order_keys.is_none();
                if let Some(slots) = &mut state.slots {
                    // the rows of each slot are counted already: a sum of valid values needs only the values
                    let ids = found.ids();
                    if plain
                        && aggregate.function.add_uncounted(
                            input.input.as_ref(),
                            chunk.len(),
                            ids,
                            &mut state.states[i],
                        )?
                    {
                        if slots.behind[i].is_none() {
                            let mut before = slots.rows.clone();
                            for &id in ids {
                                before[id] -= 1;
                            }
                            slots.behind[i] = Some(before);
                        }
                        continue;
                    }
                    slots.settle(i, ids, &mut state.states[i])?;
                }
                if plain {
                    // an aggregate without groups takes the whole vector into its one state, where it can
                    if ungrouped
                        && aggregate.function.update_all(
                            input.input.as_ref(),
                            chunk.len(),
                            &mut state.states[i].states_mut()[0],
                        )?
                    {
                        continue;
                    }
                    // all the rows in one group: taken whole into a state of their own, then into the group's
                    if let Some(group) = found.same {
                        let kind = aggregate.function.kind;
                        let mut taken = kind.initial_state();
                        if aggregate
                            .function
                            .update_all(input.input.as_ref(), chunk.len(), &mut taken)?
                        {
                            state.states[i].combine_at(group, taken, kind)?;
                            continue;
                        }
                    }
                    let groups = state.states[i].len();
                    let clustered = clustered
                        .get_or_insert_with(|| match (&found.codes, &found.narrow) {
                            (Some((codes, groups_of, entry_rows)), _) => {
                                ClusteredRows::of_codes(codes, found.rows, groups_of, entry_rows, groups)
                            }
                            (None, Some(ids)) => ClusteredRows::of_bytes(ids, groups),
                            (None, None) => ClusteredRows::new(found.ids(), groups),
                        })
                        .as_ref()
                        .filter(|_| !ungrouped);
                    if let Some(clustered) = clustered
                        && aggregate.function.update_clustered_list(
                            input.input.as_ref(),
                            chunk.len(),
                            clustered,
                            &mut state.states[i],
                        )?
                    {
                        continue;
                    }
                    // counts and sums take the group of each row as it is, without pairs of rows and groups
                    if aggregate.function.update_list_each(
                        input.input.as_ref(),
                        chunk.len(),
                        found.ids(),
                        &mut state.states[i],
                    )? {
                        continue;
                    }
                    let rows = all_rows.get_or_insert_with(|| found.ids().iter().copied().enumerate().collect());
                    grown += aggregate.function.update_list_counted(
                        input.input.as_ref(),
                        chunk.len(),
                        rows,
                        &mut state.states[i],
                    )?;
                    continue;
                }
                let ids = found.ids();
                let mut rows: Vec<(usize, usize)> = match &input.filtered {
                    Some(filtered) => filtered.iter().map(|&row| (row, ids[row])).collect(),
                    None => ids.iter().copied().enumerate().collect(),
                };
                if let Some(distinct) = &input.distinct {
                    // each value counts once per group
                    distinct.keep_new(&mut rows, &mut state.distinct_seen[i])?;
                }
                if let Some(keys) = &input.order_keys {
                    state.ordered[i].append(&rows, |row| &keys[row], input.input.as_ref());
                    continue;
                }
                grown += aggregate.function.update_list_counted(
                    input.input.as_ref(),
                    chunk.len(),
                    &rows,
                    &mut state.states[i],
                )?;
            }
        }
        if user_defined {
            let groups = groups_of(states);
            let state = &mut states[0];
            state.bytes = state.bytes.saturating_add_signed(grown);
            // from the first rows, and later ones many of which are the first of their group: with few, what they add to
            // the states there were would count as the new ones'
            let new = groups.saturating_sub(groups_before);
            if state.user_state_bytes.is_none() || new * 8 >= chunk.len() {
                let each = usize::try_from(grown).unwrap_or(0) / new.max(1);
                state.user_state_bytes = Some(state.user_state_bytes.unwrap_or(0).max(each));
            }
        }
        Ok(())
    }
}

/// The combination of dictionary entries of each row of a chunk, where there are few of them, as a byte: loops over
/// them do many rows at once, where a table by combination is read row by row.
struct FewCodes {
    codes: Vec<u8>,
}

impl FewCodes {
    /// the most combinations, one per bit of the mask of those a chunk has
    const MAX: usize = 32;

    /// `None` where a dictionary's rows have no indices to read. The product of the entries is at most [`Self::MAX`].
    fn new(dictionaries: &[(&SelectionVector, usize)], count: usize) -> Option<Self> {
        let mut codes = vec![0u8; count];
        for (sel, entries) in dictionaries {
            let entries = *entries as u8;
            for (code, &index) in codes.iter_mut().zip(&sel.indices()?[..count]) {
                *code = code.wrapping_mul(entries).wrapping_add(index as u8);
            }
        }
        Some(Self { codes })
    }

    /// The first row of each combination the chunk has, in ascending order.
    fn first_rows(&self) -> Vec<u32> {
        let present = self.codes.iter().fold(0u32, |mask, &code| mask | 1 << (code & 31));
        let mut rows: Vec<u32> = (0..Self::MAX as u8)
            .filter(|code| present >> code & 1 == 1)
            .filter_map(|code| self.codes.iter().position(|&c| c == code))
            .map(|row| row as u32)
            .collect();
        rows.sort_unstable();
        rows
    }

    /// The group of each row: that of its combination in `group_of`. `first_rows` has a row of each combination.
    fn ids(&self, first_rows: &[u32], group_of: &[u8]) -> Vec<u8> {
        // past these, comparing with each combination takes longer than a read per row
        const MAX_COMPARED: usize = 8;
        if first_rows.len() > MAX_COMPARED {
            return self.codes.iter().map(|&code| group_of[usize::from(code)]).collect();
        }
        let mut ids = vec![0u8; self.codes.len()];
        for &row in first_rows {
            let code = self.codes[row as usize];
            let group = group_of[usize::from(code)];
            for (id, &c) in ids.iter_mut().zip(&self.codes) {
                *id |= if c == code { group } else { 0 };
            }
        }
        ids
    }
}

/// The most combinations of the entries of the dictionaries a chunk's groups are, for those to be found by
/// [`known_dictionary_groups`] before a table that knows the dictionaries' rows looks them up.
const SMALL_DICTIONARY_COMBINATIONS: usize = 1024;
const _: () = assert!(SMALL_DICTIONARY_COMBINATIONS.is_power_of_two());

/// The groups of the rows of a chunk whose group columns are the dictionaries `map` has the groups of the
/// combinations of ([`AggregateSinkState::dictionary_groups`]), in one pass over their indices. `None` where a row
/// has a combination `map` has no group of yet, or a dictionary has no indices to read.
/// Up to this many entries of the one dictionary a chunk is grouped by, [`known_dictionary_groups`] leaves the groups
/// of the rows as their dictionary indices (`ClusteredRows::of_codes`).
const DICTIONARY_CODE_GROUPS: usize = crate::function::aggregates::CODE_ENTRIES;

fn known_dictionary_groups(
    dictionaries: &[(&SelectionVector, usize)],
    map: &[u32],
    count: usize,
    groups: usize,
) -> Option<RowGroups> {
    let code_of = |row: usize, indices: &[&[u32]]| -> usize {
        let mut code = 0usize;
        for ((_, entries), indices) in dictionaries.iter().zip(indices) {
            code = code * entries + indices[row] as usize;
        }
        code
    };
    let indices: Vec<&[u32]> = dictionaries
        .iter()
        .map(|(sel, _)| sel.indices().map(|indices| &indices[..count]))
        .collect::<Option<_>>()?;
    // of one dictionary of few entries, each of a known group: the rows' groups are left as their indices
    if let ([(sel, entries)], [indices]) = (dictionaries, indices.as_slice())
        && *entries <= DICTIONARY_CODE_GROUPS
        && let Some(groups_of) = map.get(..*entries)
        && (indices.iter().fold(0, |all, &index| all | index) as usize) < DICTIONARY_CODE_GROUPS
    {
        // the rows of each entry; those the rows use must all be of known groups, and an entry no row uses, as the
        // NULL often is, may have none
        let entry_rows = crate::function::aggregates::count_codes(indices);
        let used = entry_rows
            .iter()
            .enumerate()
            .filter(|&(_, &rows)| rows > 0)
            .fold(0u64, |used, (entry, _)| used | 1 << entry);
        let known = groups_of
            .iter()
            .enumerate()
            .filter(|&(_, &group)| (group as usize) < groups)
            .fold(0u64, |known, (entry, _)| known | 1 << entry);
        if used & !known == 0 {
            let groups_of = groups_of
                .iter()
                .map(|&group| if (group as usize) < groups { group } else { 0 })
                .collect();
            return Some(RowGroups {
                narrow: None,
                wide: std::cell::OnceCell::new(),
                rows: count,
                codes: Some(((*sel).clone(), groups_of, entry_rows)),
                same: None,
            });
        }
    }
    if groups <= usize::from(u8::MAX) {
        // a group not known yet is `u32::MAX`, which sets bits no group below 256 has
        let mut seen = 0u32;
        let ids: Vec<u8> = match (
            indices.as_slice(),
            <&[u32; SMALL_DICTIONARY_COMBINATIONS]>::try_from(map),
        ) {
            // of one dictionary, of fewer entries than the table: an index below them all, masked to read with no
            // bounds check
            ([single], Ok(table)) => {
                let mut ids = vec![0u8; count];
                for (id, &index) in ids.iter_mut().zip(*single) {
                    let group = table[index as usize & (SMALL_DICTIONARY_COMBINATIONS - 1)];
                    seen |= group;
                    *id = group as u8;
                }
                ids
            }
            _ => (0..count)
                .map(|row| {
                    let group = map[code_of(row, &indices)];
                    seen |= group;
                    group as u8
                })
                .collect(),
        };
        return (seen <= u32::from(u8::MAX)).then(|| RowGroups::narrow(ids));
    }
    let ids: Vec<usize> = (0..count)
        .map(|row| map[code_of(row, &indices)])
        .map(|group| (group != u32::MAX).then_some(group as usize))
        .collect::<Option<_>>()?;
    Some(RowGroups::wide(ids))
}

/// The group of each row of a chunk. Of fewer than 256 groups, as a byte, which is all that adding the values of a
/// chunk by group reads; the ids as `usize` are made from those when something needs them.
struct RowGroups {
    narrow: Option<Arc<Vec<u8>>>,
    wide: std::cell::OnceCell<Vec<usize>>,
    /// The rows of the chunk, all of group 0 when neither of the above is given: an aggregate without groups,
    /// whose ids are made only if something reads them.
    rows: usize,
    /// of a chunk grouped by one dictionary column of few entries, every one of a known group: the dictionary index
    /// of each row and the group of each entry, from which the ids are made only if something needs them
    codes: Option<(
        SelectionVector,
        Vec<u32>,
        [u32; crate::function::aggregates::CODE_ENTRIES],
    )>,
    /// of a chunk whose group keys are constant: the one group of all its rows
    same: Option<usize>,
}

impl RowGroups {
    fn wide(ids: Vec<usize>) -> Self {
        Self {
            narrow: None,
            rows: ids.len(),
            wide: std::cell::OnceCell::from(ids),
            codes: None,
            same: None,
        }
    }

    fn narrow(ids: Vec<u8>) -> Self {
        Self {
            rows: ids.len(),
            narrow: Some(Arc::new(ids)),
            wide: std::cell::OnceCell::new(),
            codes: None,
            same: None,
        }
    }

    fn ungrouped(rows: usize) -> Self {
        Self {
            narrow: None,
            wide: std::cell::OnceCell::new(),
            rows,
            codes: None,
            same: None,
        }
    }

    /// All `rows` rows in `group`.
    fn same(group: usize, rows: usize) -> Self {
        Self {
            same: Some(group),
            ..Self::ungrouped(rows)
        }
    }

    fn ids(&self) -> &[usize] {
        self.wide
            .get_or_init(|| match (self.narrow.as_deref().map(Vec::as_slice), &self.codes) {
                (Some(narrow), _) => narrow.iter().map(|&id| usize::from(id)).collect(),
                (None, Some((codes, groups_of, _))) => {
                    (0..self.rows).map(|row| groups_of[codes.get(row)] as usize).collect()
                }
                (None, None) => vec![self.same.unwrap_or(0); self.rows],
            })
    }
}

/// What a statement that changes rows gives back: their count, or with RETURNING the rows.
fn changed_rows_output(
    types: &[LogicalType],
    rows: ColumnDataCollection,
    count: u64,
    returning: bool,
) -> ColumnDataCollection {
    if returning {
        return rows;
    }
    let mut output = ColumnDataCollection::new(types.to_vec());
    let mut column = Vector::new(LogicalType::BIGINT, 1);
    column.data_mut::<i64>()[0] = count as i64;
    output.append(&DataChunk::from_columns(vec![column], 1));
    output
}

/// Where the rows with these ids are, for those that are there.
fn row_positions(table: &TableCatalogEntry, ids: impl Iterator<Item = i64>, count: usize) -> HashSet<usize> {
    let row_ids = table.row_ids(count);
    ids.filter_map(|id| row_ids.position(id as u64)).collect()
}

/// `PhysicalDelete`: gathers the ids of its input (sink), and removes those rows at the end, so
/// that the statement reads the table as it was.
#[derive(Debug)]
pub struct PhysicalDelete {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    table: Arc<TableCatalogEntry>,
    returning: bool,
    /// what reads the row ids from the child's chunk
    row_id: BoundExpr,
    row_ids: Mutex<HashSet<i64>>,
    output: Mutex<ColumnDataCollection>,
}

impl PhysicalDelete {
    pub fn new(
        types: Vec<LogicalType>,
        children: Vec<Box<dyn PhysicalOperator>>,
        table: Arc<TableCatalogEntry>,
        returning: bool,
        row_id: BoundExpr,
    ) -> Self {
        let output = Mutex::new(ColumnDataCollection::new(types.clone()));
        Self {
            types,
            children,
            table,
            returning,
            row_id,
            row_ids: Mutex::default(),
            output,
        }
    }
}

impl PhysicalOperator for PhysicalDelete {
    fn name(&self) -> &'static str {
        "DELETE"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let row_ids = crate::execution::expression_executor::execute(&self.row_id, chunk)?;
        let row_ids = row_ids.to_unified(chunk.len());
        let data = row_ids.data::<i64>();
        let mut ids = self.row_ids.lock();
        for row in 0..chunk.len() {
            if row_ids.is_valid(row) {
                ids.insert(data[row_ids.sel.get(row)]);
            }
        }
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        let count = self.table.row_count();
        let positions = row_positions(&self.table, self.row_ids.lock().iter().copied(), count);
        self.table.claim_rows(positions.iter().copied(), count, false)?;
        if positions.is_empty() {
            // the table isn't written to: to other transactions that would be a change of its rows
            let none = ColumnDataCollection::new(self.types.clone());
            *self.output.lock() = changed_rows_output(&self.types, none, 0, self.returning);
            return Ok(());
        }
        if self.delete_in_file(&positions, count) {
            *self.output.lock() = changed_rows_output(
                &self.types,
                ColumnDataCollection::new(self.table.types()),
                positions.len() as u64,
                false,
            );
            return Ok(());
        }
        let mut storage = self.table.write_storage()?;
        let mut kept = ColumnDataCollection::new(storage.types().to_vec());
        let mut deleted = ColumnDataCollection::new(storage.types().to_vec());
        // with RETURNING, the `rowid` of each deleted row comes after its columns
        let ids = self.table.row_ids(count);
        let mut deleted_ids = Vec::new();
        for (index, chunk) in storage.chunks().enumerate() {
            let first_row = index * STANDARD_VECTOR_SIZE;
            let (gone, stay): (Vec<u32>, Vec<u32>) =
                (0..chunk.len() as u32).partition(|row| positions.contains(&(first_row + *row as usize)));
            if gone.is_empty() {
                kept.append(chunk);
                continue;
            }
            if self.returning {
                deleted_ids.extend(gone.iter().map(|row| ids.id(first_row + *row as usize) as i64));
            }
            for (rows, target) in [(stay, &mut kept), (gone, &mut deleted)] {
                let count = rows.len();
                if count > 0 {
                    let mut part = chunk.clone();
                    part.slice(&SelectionVector::from_vec(rows), count);
                    target.append(&part);
                }
            }
        }
        constraints::verify_delete(&self.table, &storage, &deleted)?;
        *storage = kept;
        *self.table.unique_keys.lock() = None;
        let mut removed: Vec<usize> = positions.iter().copied().collect();
        removed.sort_unstable();
        self.table.rows_moved(&removed, count);
        let deleted = if self.returning {
            let mut with_ids = ColumnDataCollection::new(self.types.clone());
            let mut at = 0;
            for chunk in deleted.chunks() {
                let mut column = Vector::new(LogicalType::BIGINT, chunk.len());
                column.data_mut::<i64>()[..chunk.len()].copy_from_slice(&deleted_ids[at..at + chunk.len()]);
                at += chunk.len();
                let mut columns = chunk.columns().to_vec();
                columns.push(column);
                with_ids.append(&DataChunk::from_columns(columns, chunk.len()));
            }
            with_ids
        } else {
            deleted
        };
        *self.output.lock() = changed_rows_output(&self.types, deleted, removed.len() as u64, self.returning);
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        Ok(scan_collection(&self.output, state))
    }
}

impl PhysicalDelete {
    /// `DataTable::Delete` of a table in a file: the rows go from its version info, and nothing is read. `false`
    /// where the rows have to be in memory: for the keys and indexes that have them, a foreign key that references
    /// them, or RETURNING.
    fn delete_in_file(&self, positions: &HashSet<usize>, count: usize) -> bool {
        let table = &self.table;
        let Some(source) = table.source() else {
            return false;
        };
        if self.returning || !delete_leaves_in_file(table) {
            return false;
        }
        let mut removed: Vec<usize> = positions.iter().copied().collect();
        removed.sort_unstable();
        let mut layered = crate::storage::layered::LayeredTable::of(&source, table.types());
        layered.delete(&removed);
        table.rows_moved(&removed, count);
        table.keep_in_file(Arc::new(layered));
        *table.unique_keys.lock() = None;
        true
    }
}

/// Whether rows of a table in a file can go without reading them: nothing keeps their keys.
pub(crate) fn delete_leaves_in_file(table: &TableCatalogEntry) -> bool {
    table.indexes.read().is_empty()
        && table.referenced_by.lock().is_empty()
        && !table
            .constraints
            .iter()
            .any(|c| matches!(c, TableConstraint::Unique { .. }))
}

/// `PhysicalUpdate`: gathers the new values (sink), and writes them at the end.
#[derive(Debug)]
pub struct PhysicalUpdate {
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    table: Arc<TableCatalogEntry>,
    columns: Vec<usize>,
    returning: bool,
    /// the new values by row id; a row a join matches twice keeps its first ones
    updates: Mutex<HashMap<i64, Vec<Value>>>,
    output: Mutex<ColumnDataCollection>,
}

impl PhysicalUpdate {
    pub fn new(
        types: Vec<LogicalType>,
        children: Vec<Box<dyn PhysicalOperator>>,
        table: Arc<TableCatalogEntry>,
        columns: Vec<usize>,
        returning: bool,
    ) -> Self {
        let output = Mutex::new(ColumnDataCollection::new(types.clone()));
        Self {
            types,
            children,
            table,
            columns,
            returning,
            updates: Mutex::default(),
            output,
        }
    }
}

impl PhysicalUpdate {
    /// `ColumnData::Update` of a table in a file: the columns it sets change in the row groups it updates, read
    /// from the file for that, and nothing else is read. `false` where the rows have to be in memory: what a key,
    /// a foreign key, a CHECK or RETURNING needs of them.
    fn update_in_file(&self, updates: &HashMap<usize, &Vec<Value>>) -> Result<bool> {
        use crate::storage::layered::{Layer, LayeredTable};
        let table = &self.table;
        let Some(source) = table.source() else {
            return Ok(false);
        };
        let checks = table
            .constraints
            .iter()
            .any(|c| matches!(c, TableConstraint::Check { .. }));
        if self.returning || checks || !table.referenced_by.lock().is_empty() {
            return Ok(false);
        }
        let mut layered = LayeredTable::of(&source, table.types());
        let mut by_group: Vec<Vec<(usize, &Vec<Value>)>> = vec![Vec::new(); layered.group_count()];
        let locate = layered.locator();
        for (&position, values) in updates {
            let (group, row) = locate(position);
            by_group[group].push((row, values));
        }
        for (at, &column) in self.columns.iter().enumerate() {
            let (mut groups, from) = match &layered.layers()[column] {
                Layer::Base(from) => (vec![None; layered.group_count()], Some(*from)),
                Layer::Memory { groups, from } => ((**groups).clone(), *from),
            };
            for (group, rows) in by_group.iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
                let mut vector = layered.column(column, group)?;
                vector.flatten(layered.group_rows(group));
                for (row, values) in rows {
                    vector.set_value(*row, &values[at])?;
                }
                groups[group] = Some(vector);
            }
            layered.set_layer(
                column,
                Layer::Memory {
                    groups: Arc::new(groups),
                    from,
                },
            );
        }
        for (group, rows) in by_group.iter().enumerate().filter(|(_, rows)| !rows.is_empty()) {
            let rows: Vec<u32> = rows.iter().map(|(row, _)| *row as u32).collect();
            constraints::verify_generated_after_update(table, &self.columns, &rows, |column| {
                layered.column(column, group)
            })?;
        }
        table.keep_in_file(Arc::new(layered));
        Ok(true)
    }
}

impl PhysicalOperator for PhysicalUpdate {
    fn name(&self) -> &'static str {
        "UPDATE"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        let id_column = self.columns.len();
        let mut updates = self.updates.lock();
        for row in 0..chunk.len() {
            let values: Vec<Value> = (0..id_column).map(|c| chunk.column(c).get_value(row)).collect();
            for (value, column) in values.iter().zip(&self.columns) {
                let column = &self.table.columns[*column];
                if column.not_null && value.is_null() {
                    return Err(Error::new(
                        ErrorKind::Constraint,
                        format!(
                            "NOT NULL constraint failed: {}.{}",
                            sql_identifier(&self.table.name),
                            sql_identifier(&column.name)
                        ),
                    ));
                }
            }
            let id = chunk.column(id_column).get_value(row).as_i128().expect("a row id") as i64;
            updates.entry(id).or_insert(values);
        }
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        let count = self.table.row_count();
        let ids = self.table.row_ids(count);
        let by_id = self.updates.lock();
        let updates: HashMap<usize, &Vec<Value>> = by_id
            .iter()
            .filter_map(|(id, values)| Some((ids.position(*id as u64)?, values)))
            .collect();
        let moves_rows = self.table.update_moves_rows(&self.columns);
        // C++ keeps statistics as rows are written, and an update only widens them: what is known
        // of the rows before has to be there for the updated values to add to
        if !moves_rows {
            crate::optimizer::statistics::warm_statistics(&self.table, &self.columns);
        }
        self.table.claim_rows(updates.keys().copied(), count, !moves_rows)?;
        if updates.is_empty() {
            // as for a DELETE of no rows
            let none = ColumnDataCollection::new(self.types.clone());
            *self.output.lock() = changed_rows_output(&self.types, none, 0, self.returning);
            return Ok(());
        }
        if !moves_rows && self.update_in_file(&updates)? {
            self.table.rows_updated_in_place(updates.keys().copied(), &self.columns);
            self.table.rows_updated(updates.keys().copied(), &self.columns, count);
            let changed = ColumnDataCollection::new(self.table.types());
            *self.output.lock() = changed_rows_output(&self.types, changed, updates.len() as u64, false);
            return Ok(());
        }
        let mut storage = self.table.write_storage()?;
        let mut rewritten = ColumnDataCollection::new(storage.types().to_vec());
        let mut changed = ColumnDataCollection::new(storage.types().to_vec());
        let referenced = !self.table.referenced_by.lock().is_empty();
        let key_update = moves_rows || referenced;
        // what a DELETE and an INSERT take away: the rows as they were
        let mut deleted = ColumnDataCollection::new(storage.types().to_vec());
        let mut batches = Vec::new();
        for (index, chunk) in storage.chunks().enumerate() {
            let first_row = index * STANDARD_VECTOR_SIZE;
            let rows: Vec<(usize, &Vec<Value>)> = (0..chunk.len())
                .filter_map(|row| Some((row, *updates.get(&(first_row + row))?)))
                .collect();
            if rows.is_empty() {
                rewritten.append(chunk);
                continue;
            }
            let mut columns: Vec<Vector> = chunk.columns().to_vec();
            for (position, &column) in self.columns.iter().enumerate() {
                let mut target = Vector::new(columns[column].logical_type().clone(), chunk.len().max(1));
                let mut updated = rows.iter();
                let mut next = updated.next();
                for row in 0..chunk.len() {
                    let value = match next {
                        Some((at, values)) if *at == row => {
                            let value = values[position].clone();
                            next = updated.next();
                            value
                        }
                        _ => columns[column].get_value(row),
                    };
                    target.set_value(row, &value)?;
                }
                columns[column] = target;
            }
            let updated = DataChunk::from_columns(columns, chunk.len());
            let picked: Vec<u32> = rows.iter().map(|(row, _)| *row as u32).collect();
            constraints::verify_generated_after_update(&self.table, &self.columns, &picked, |column| {
                Ok(updated.column(column).clone())
            })?;
            if moves_rows {
                let stay: Vec<u32> = (0..chunk.len() as u32)
                    .filter(|row| rows.iter().all(|(updated, _)| *updated != *row as usize))
                    .collect();
                let count = stay.len();
                if count > 0 {
                    let mut part = updated.clone();
                    part.slice(&SelectionVector::from_vec(stay), count);
                    rewritten.append(&part);
                }
            } else {
                rewritten.append(&updated);
            }
            constraints::verify_checks(&self.table, &updated)?;
            if self.returning || key_update {
                let count = picked.len();
                let mut part = updated.clone();
                part.slice(&SelectionVector::from_vec(picked.clone()), count);
                changed.append(&part);
                if moves_rows && referenced {
                    let mut old = chunk.clone();
                    old.slice(&SelectionVector::from_vec(picked.clone()), count);
                    deleted.append(&old);
                }
                if self.returning && moves_rows {
                    let mut old = chunk.clone();
                    old.slice(&SelectionVector::from_vec(picked), count);
                    batches.push((old, part));
                }
            }
        }
        if !batches.is_empty() {
            constraints::verify_chunked_key_update(&self.table, &storage, &batches)?;
        }
        if moves_rows {
            for chunk in changed.chunks() {
                rewritten.append(chunk);
            }
        }
        if !deleted.is_empty() {
            // `VerifyDeleteConstraints` of the DELETE half: a referenced row can't be deleted, even
            // to come back as it was, which C++ calls over-eager and doesn't fix for foreign keys
            constraints::verify_delete(&self.table, &storage, &deleted)?;
        }
        if key_update {
            constraints::verify_key_update(&self.table, &storage, &rewritten, &changed)?;
        }
        *storage = rewritten;
        if moves_rows {
            let mut removed: Vec<usize> = updates.keys().copied().collect();
            removed.sort_unstable();
            self.table.rows_moved(&removed, count);
        } else {
            self.table.rows_updated_in_place(updates.keys().copied(), &self.columns);
            drop(storage);
            self.table.rows_updated(updates.keys().copied(), &self.columns, count);
        }
        *self.output.lock() = changed_rows_output(&self.types, changed, updates.len() as u64, self.returning);
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(0usize)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        Ok(scan_collection(&self.output, state))
    }
}

/// `PhysicalInsert`: appends its input to a table (sink), then returns the row count (source).
#[derive(Debug)]
pub struct PhysicalInsert {
    pub types: Vec<LogicalType>,
    pub table: Arc<TableCatalogEntry>,
    pub column_index_map: Vec<Option<usize>>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub inserted: Mutex<u64>,
    /// The rows of the table when this statement started to add to them.
    pub first_new_row: Mutex<Option<usize>>,
    pub returning: bool,
    pub on_conflict: Option<OnConflict>,
    /// Where the query reads the table in a part that runs while its rows come, they wait here for its end, so that it
    /// doesn't find them in the table: in memory as far as `memory_limit` lets them, and then in a temporary file.
    pub aside: Option<GatheredSide>,
    /// With `on_conflict`, the rows wait here for the statement's end.
    pub pending: Mutex<ColumnDataCollection>,
    /// With `returning`, the rows to return.
    pub output: Mutex<ColumnDataCollection>,
    /// The morsels of a parallel input, until they are appended in their order.
    pub batches: InsertBatches,
    /// Whether threads sink the rows (`PhysicalBatchInsert`): their query doesn't read or write this table, which would
    /// change under it, or it is a scan of files.
    pub on_threads: bool,
}

/// `PhysicalBatchInsert`: of a parallel input, the morsels that threads sank and that wait for the ones before them
/// (the next to append, and those after it), and who appends them. They are appended in order, each as the `INSERT`
/// of one thread would, so that the rows and what is checked of them are those of one thread; the row groups that
/// they fill are encoded on threads at once (`write_ahead`).
#[derive(Debug, Default)]
pub struct InsertBatches {
    waiting: Mutex<Waiting>,
    appending: Mutex<()>,
    /// the rows of the table in memory while threads save them, against `memory_limit`
    memory: Mutex<Option<Offloadable>>,
    /// How many threads read the rows. One reads all morsels in their order, so its rows go to the table as they come
    /// (`append_alone`). Set before the threads start, as `memory_limit` can change while they run, and what the rows
    /// take is known better once there are some.
    readers: AtomicUsize,
    /// The threads of the pipeline that runs which haven't combined their states yet.
    active: AtomicUsize,
}

impl InsertBatches {
    /// A thread starts to read, before it takes its first morsel.
    fn local_state(&self) -> LocalSinkState {
        self.active.fetch_add(1, Ordering::SeqCst);
        Box::new(MorselRows::default())
    }

    /// A thread has read all, and others may still have row groups of `table` to encode. After the last of them, every
    /// morsel of the pipeline is appended; those of the next one (the rows of a RIGHT or FULL join that nothing
    /// matched) count from 0 again.
    fn combine(&self, table: &TableCatalogEntry) -> Result<()> {
        table.wait_for_room(0)?;
        if self.active.fetch_sub(1, Ordering::SeqCst) == 1 {
            self.start_over()?;
        }
        Ok(())
    }

    /// The morsels of the next pipeline count from 0. All of the one before are appended.
    fn start_over(&self) -> Result<()> {
        self.check_all_appended()?;
        self.waiting.lock().0 = 0;
        Ok(())
    }

    /// An error where morsels still wait for one that never came, rather than a table without their rows.
    fn check_all_appended(&self) -> Result<()> {
        let waiting = self.waiting.lock();
        match waiting.1.first_key_value() {
            None => Ok(()),
            Some((batch, _)) => Err(Error::new(
                ErrorKind::Internal,
                format!(
                    "morsel {} of the rows to save is missing, before morsel {batch}",
                    waiting.0
                ),
            )),
        }
    }

    /// How many of `threads` sink the rows to save in `table`.
    fn sink_threads(&self, table: &TableCatalogEntry, threads: usize) -> usize {
        let readers = readers(table, threads);
        self.readers.store(readers, Ordering::Relaxed);
        readers
    }

    /// Whether the only thread that reads appended a chunk by `append`; else it is one of its morsel.
    fn append_alone(&self, table: &TableCatalogEntry, append: impl FnOnce() -> Result<()>) -> Result<bool> {
        if self.readers.load(Ordering::Relaxed) != 1 {
            return Ok(false);
        }
        append()?;
        if table.row_bytes_in_memory() > most_held(table) {
            write_claimed(table, temporary::current().threads())?;
        }
        Ok(true)
    }

    /// Morsel `batch` of a thread that finished it, appended to `table` by `append` as in [`Self::finish`], and the row
    /// groups that are full by now written. The thread encodes what is claimed before it goes on to read more, and with
    /// too many rows in memory, it waits for some to be written.
    fn save(
        &self,
        table: &TableCatalogEntry,
        batch: usize,
        chunks: Vec<DataChunk>,
        append: &dyn Fn(&DataChunk) -> Result<()>,
    ) -> Result<()> {
        let most = most_held(table);
        // the threads that read help to encode; where few of them read, encoding takes threads of its own
        let threads = temporary::current().threads();
        let encoding = if self.readers.load(Ordering::Relaxed) < threads {
            threads
        } else {
            1
        };
        let make_room = || {
            write_claimed(table, encoding)?;
            table.wait_for_room(most)
        };
        self.finish(
            batch,
            chunks,
            append,
            &|| table.row_bytes_in_memory() <= most,
            &make_room,
        )?;
        if table.written_to_file() {
            self.count(table);
        }
        make_room()
    }

    /// Counts the rows of `table` in memory, for the other operators and queries to see.
    fn count(&self, table: &TableCatalogEntry) {
        let mut memory = self.memory.lock();
        let memory = memory
            .get_or_insert_with(|| Offloadable::new(temporary::current().pool().clone(), MemoryTag::InMemoryTable));
        let limit = memory.operators_limit();
        memory.set(table.row_bytes_in_memory(), limit);
    }

    /// The rows left are written, or are the table's to count.
    fn count_no_more(&self) {
        self.memory.lock().take();
    }

    /// Morsel `batch` of a thread that finished it, and with it those that are next, appended in order by `append`,
    /// each chunk of them. The rows wait for another thread that appends now where many wait already, and are left to
    /// it otherwise.
    fn finish(
        &self,
        batch: usize,
        chunks: Vec<DataChunk>,
        append: &dyn Fn(&DataChunk) -> Result<()>,
        has_room: &dyn Fn() -> bool,
        make_room: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        let waiting = {
            let mut waiting = self.waiting.lock();
            waiting.1.insert(batch, chunks);
            waiting.1.len()
        };
        self.append_waiting(waiting > WAITING_BATCHES, append, has_room, make_room)
    }

    /// The morsels that are next, appended in order; `wait` for another thread that appends them now, or leave
    /// them to it. After a morsel that leaves no room, `make_room` comes before the next one, with nothing locked, so
    /// that the threads that come meanwhile help to encode rather than wait for the lock.
    fn append_waiting(
        &self,
        wait: bool,
        append: &dyn Fn(&DataChunk) -> Result<()>,
        has_room: &dyn Fn() -> bool,
        make_room: &dyn Fn() -> Result<()>,
    ) -> Result<()> {
        loop {
            let appending = if wait {
                self.appending.lock()
            } else {
                match self.appending.try_lock() {
                    Some(appending) => appending,
                    None => return Ok(()),
                }
            };
            let full = loop {
                let chunks = {
                    let mut waiting = self.waiting.lock();
                    let next = waiting.0;
                    match waiting.1.remove(&next) {
                        Some(chunks) => {
                            waiting.0 += 1;
                            chunks
                        }
                        None => break false,
                    }
                };
                for chunk in &chunks {
                    append(chunk)?;
                }
                if !has_room() {
                    break true;
                }
            };
            drop(appending);
            if full {
                make_room()?;
            }
            // the next may have come while this thread appended, and its thread left it to this one
            let waiting = self.waiting.lock();
            if !waiting.1.contains_key(&waiting.0) {
                return Ok(());
            }
        }
    }
}

/// The rows of the morsel a thread sinks, for [`InsertBatches`]: what cannot be shared with the table is copied here, on
/// the thread, as the table takes rows from one thread at a time.
#[derive(Default)]
struct MorselRows(Vec<ColumnDataCollection>);

impl MorselRows {
    fn push(&mut self, chunk: &DataChunk) {
        let types = chunk.types();
        // an untyped NULL column can make the types of a chunk others than those before
        if self.0.last().is_none_or(|rows| rows.types() != types) {
            self.0.push(ColumnDataCollection::new(types));
        }
        self.0.last_mut().expect("just ensured").append_dense(chunk);
    }

    fn take(&mut self) -> Vec<DataChunk> {
        let rows = std::mem::take(&mut self.0);
        rows.iter().flat_map(|rows| rows.chunks().cloned()).collect()
    }
}

/// The next morsel to append, and the morsels by their index.
type Waiting = (usize, std::collections::BTreeMap<usize, Vec<DataChunk>>);

/// Morsels that wait for one before them, past which the thread with one more waits for its turn to append.
const WAITING_BATCHES: usize = 8;

/// Whether `op` streams the rows of a CSV or Parquet scan: of morsels numbered from 0 in the files' order, which
/// `PhysicalBatchInsert` appends in that order.
pub(super) fn reads_file(mut op: &dyn PhysicalOperator) -> bool {
    while !op.is_source() {
        match op.children().first() {
            Some(child) if !op.is_sink() => op = child.as_ref(),
            _ => return false,
        }
    }
    matches!(op.name(), "READ_CSV" | "READ_PARQUET")
}

/// What the rows of `table` in memory may take while threads save them, roughly, claimed or not: two row groups for each
/// thread keep all of them busy, and a small `memory_limit` allows less. Wide rows stay within `MAX_BUFFERED_BYTES`.
fn most_held(table: &TableCatalogEntry) -> usize {
    measure_rows(table);
    let memory = temporary::current();
    let groups = (2 * memory.threads()).max(8);
    (groups * table.row_group_size())
        .saturating_mul(table.row_bytes())
        .min(memory.limit() / 4)
        .min(MAX_BUFFERED_BYTES / 2)
}

/// Has the first rows added to `table` tell what its rows take, with their texts and lists, which their types don't.
fn measure_rows(table: &TableCatalogEntry) {
    table.measure_rows(&|chunk| temporary::estimated_bytes(chunk) / chunk.len().max(1));
}

/// How many row groups of rows added to `table` are written together: `WRITE_BUFFER_ROW_GROUP_COUNT`, or fewer where
/// they would take more than a third of `memory_limit`.
pub(super) fn written_at_once(table: &TableCatalogEntry) -> usize {
    measure_rows(table);
    let group = (table.row_group_size() * table.row_bytes()).max(1);
    (temporary::current().limit() / 3 / group).clamp(1, crate::storage::writer::WRITE_BUFFER_ROW_GROUP_COUNT)
}

/// How many of `threads` read rows to save in `table`: each holds a row group of its own while it reads, all of them an
/// eighth of `memory_limit` at most.
fn readers(table: &TableCatalogEntry, threads: usize) -> usize {
    let group = (table.row_group_size() * table.row_bytes()).max(1);
    (temporary::current().limit() / 8 / group).clamp(1, threads.max(1))
}

/// The row groups that threads appended to `table` in full, each claimed by one thread, encoded on it, and placed in
/// order.
/// `threads` is 1 where the threads of the append help, and their number where this thread is alone.
fn write_claimed(table: &TableCatalogEntry, threads: usize) -> Result<()> {
    let budget = most_held(table);
    while table.write_claimed_row_groups(written_at_once(table), budget, threads)? {}
    Ok(())
}

impl PhysicalInsert {
    /// `PhysicalInsert::Sink` of one chunk: its rows appended to the table, and with `write_ahead`, the row groups
    /// they fill written to blocks; threads that append at once write them after (`write_claimed`).
    fn append(&self, chunk: &DataChunk, write_ahead: bool) -> Result<()> {
        // ResolveDefaults: each table column from its input column, or its default
        let columns = self
            .table
            .columns
            .iter()
            .zip(&self.column_index_map)
            .map(|(column, source)| match (source, &column.default_value) {
                (Some(i), _) => Ok(chunk.column(*i).clone()),
                (None, Some(default)) => execute(default, chunk),
                (None, None) => Ok(Vector::constant_null(column.ty.clone())),
            })
            .collect::<Result<Vec<_>>>()?;
        let row = DataChunk::from_columns(columns, chunk.len());
        if self.on_conflict.is_some() {
            self.pending.lock().append(&row);
            return Ok(());
        }
        if let Some(aside) = &self.aside {
            return aside.append_serial(&row);
        }
        self.append_row(&row, write_ahead)
    }

    /// `row`, a chunk of the table's columns, checked and appended to the table.
    fn append_row(&self, row: &DataChunk, write_ahead: bool) -> Result<()> {
        constraints::verify_not_null(&self.table, row)?;
        let mut storage = self.table.append_storage()?;
        let first_new_row = *self.first_new_row.lock().get_or_insert(storage.len());
        constraints::verify_append(&self.table, &storage, row, first_new_row)?;
        // the chunk is the insert's own, written to by nobody after: kept as it is where it is mostly full
        storage.append_dense(row);
        drop(storage);
        // `LocalStorage::Append`: full row groups go to blocks, and out of memory
        if write_ahead {
            self.table.write_ahead_when_full(written_at_once(&self.table))?;
        }
        check_buffered_rows(&self.table.types(), self.table.rows_in_memory())?;
        *self.inserted.lock() += row.len() as u64;
        if self.returning {
            self.output.lock().append(row);
        }
        Ok(())
    }
}

impl PhysicalOperator for PhysicalInsert {
    fn name(&self) -> &'static str {
        "INSERT"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        self.append(chunk, true)
    }
    fn parallel_sink(&self) -> bool {
        self.on_threads
    }
    fn sink_threads(&self, threads: usize) -> usize {
        if self.table.written_to_file() {
            return self.batches.sink_threads(&self.table, threads);
        }
        threads
    }
    fn local_sink_state(&self) -> LocalSinkState {
        self.batches.local_state()
    }
    fn sink_local(&self, local: &mut LocalSinkState, _batch: usize, chunk: &DataChunk) -> Result<()> {
        let local: &mut MorselRows = local.downcast_mut().expect("insert local state");
        if !self.batches.append_alone(&self.table, || self.append(chunk, false))? {
            local.push(chunk);
        }
        Ok(())
    }
    fn batch_done_local(&self, local: &mut LocalSinkState, batch: usize) -> Result<()> {
        let local: &mut MorselRows = local.downcast_mut().expect("insert local state");
        self.batches
            .save(&self.table, batch, local.take(), &|chunk| self.append(chunk, false))
    }
    fn combine_local(&self, _local: LocalSinkState) -> Result<()> {
        self.batches.combine(&self.table)
    }
    fn finalize(&self) -> Result<()> {
        self.batches
            .append_waiting(true, &|chunk| self.append(chunk, false), &|| true, &|| Ok(()))?;
        self.batches.check_all_appended()?;
        write_claimed(&self.table, temporary::current().threads())?;
        self.table.end_claims();
        self.batches.count_no_more();
        if let Some(aside) = &self.aside {
            // the query has read all it reads
            for row in aside.finish()?.chunks() {
                self.append_row(&*row?, true)?;
            }
        }
        if let Some(action) = &self.on_conflict {
            let (count, rows) = upsert(&self.table, action, &self.pending.lock(), self.returning)?;
            *self.inserted.lock() = count;
            *self.output.lock() = rows;
        } else if let Some(first_new_row) = *self.first_new_row.lock() {
            crate::optimizer::statistics::note_appended_rows(&self.table, first_new_row);
            // into a table that was empty, as `CREATE TABLE AS`: the zones and distinct counts its first query would
            // gather; for rows added to others, that would scan the whole table again
            if first_new_row == 0 {
                super::zone_map::gather_appended_statistics(&self.table, temporary::current().threads(), &[]);
            }
        }
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        if self.returning {
            Box::new(0usize)
        } else {
            Box::new(false)
        }
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        if self.returning {
            return Ok(scan_collection(&self.output, state));
        }
        let done = state.downcast_mut::<bool>().expect("insert source state");
        if *done {
            return Ok(None);
        }
        *done = true;
        let count = *self.inserted.lock() as i64;
        let mut chunk = DataChunk::new(&self.types);
        chunk.append_row(&[Value::bigint(count)])?;
        Ok(Some(chunk))
    }
}

/// `PhysicalCreateTable` with a query (`PhysicalBatchInsert`): gathers the rows, then creates
/// the table with them, so that the query may read a table it replaces.
#[derive(Debug)]
pub struct PhysicalCreateTableAs {
    pub types: Vec<LogicalType>,
    pub schema: Arc<SchemaCatalogEntry>,
    pub table_name: String,
    pub columns: Vec<ColumnDefinition>,
    pub on_conflict: OnCreateConflict,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    pub data: Mutex<ColumnDataCollection>,
    /// Of a table of a database file, the rows instead of `data`: a table that isn't in the catalog, whose row groups
    /// go to blocks as they fill, and out of memory (`OptimisticDataWriter`). The new table takes over what it has.
    pub unlisted: std::sync::OnceLock<Arc<TableCatalogEntry>>,
    /// The morsels that threads sank into `unlisted`, until they are appended in their order.
    pub batches: InsertBatches,
    /// The rows threads sank, in the order of the source, where it runs on threads.
    pub ordered: Mutex<OrderedParts>,
    /// The rows in `ordered`, and those that went to `unlisted`.
    pub parallel_rows: std::sync::atomic::AtomicUsize,
}

/// The rows of [`PhysicalCreateTableAs`] that threads sank, by morsel of the source, with the statistics of each
/// that the thread found (where the columns' are of their values alone), in the order they go in the table.
#[derive(Debug, Default)]
pub struct OrderedParts {
    /// each morsel of the pipelines that finished, and the rows sunk without threads before them, in order
    parts: Vec<SunkRows>,
    /// the morsels finished so far of the pipeline that runs
    pending: BTreeMap<usize, SunkRows>,
    /// threads of that pipeline that haven't combined their states yet
    active: usize,
}

/// Rows sunk into a table being made, with the statistics of their columns where those come from their values alone,
/// and the zones and distinct values of their vectors that the thread that sank them found.
type SunkRows = (
    ColumnDataCollection,
    Option<Vec<ColumnStatistics>>,
    Option<super::zone_map::MorselStatistics>,
);

/// A thread's rows of the morsel it is on.
type CreateTableLocal = Option<(usize, ColumnDataCollection)>;

/// The rows of `parts`, one after another, in full chunks, on up to `threads` threads: a chunk of a part that is where
/// the rows will have one is taken as it is, and the others are copied into place.
fn concat_in_order(types: &[LogicalType], parts: Vec<ColumnDataCollection>, threads: usize) -> ColumnDataCollection {
    // each chunk of the parts, with the position of its first row among all of them
    let mut chunks: Vec<(usize, &DataChunk)> = Vec::new();
    let mut total = 0;
    for chunk in parts.iter().flat_map(ColumnDataCollection::chunks) {
        if !chunk.is_empty() {
            chunks.push((total, chunk));
            total += chunk.len();
        }
    }
    let count = total.div_ceil(STANDARD_VECTOR_SIZE);
    let build = |target: usize| -> DataChunk {
        let start = target * STANDARD_VECTOR_SIZE;
        let end = total.min(start + STANDARD_VECTOR_SIZE);
        // the chunk the first row is in
        let mut source = chunks.partition_point(|(first, _)| *first <= start) - 1;
        if let Some((first, chunk)) = chunks.get(source)
            && *first == start
            && chunk.len() == end - start
        {
            return (*chunk).clone();
        }
        let mut built = DataChunk::new(types);
        let mut at = start;
        while at < end {
            let (first, chunk) = chunks[source];
            let from = at - first;
            let n = (chunk.len() - from).min(end - at);
            for (column, vector) in built.columns_mut().iter_mut().zip(chunk.columns()) {
                column.copy_range_from(vector, from, n, at - start, StringCopy::Deep);
            }
            at += n;
            source += 1;
        }
        built.set_len(end - start);
        built
    };
    let threads = threads.clamp(1, count.max(1));
    let built: Vec<DataChunk> = if threads == 1 {
        (0..count).map(build).collect()
    } else {
        super::workers::scoped(threads, |thread| {
            (count * thread / threads..count * (thread + 1) / threads)
                .map(build)
                .collect::<Vec<_>>()
        })
        .into_iter()
        .flatten()
        .collect()
    };
    ColumnDataCollection::from_chunks(types.to_vec(), built)
}

impl PhysicalCreateTableAs {
    /// `chunk` with the types of the columns: an untyped NULL column becomes one of NULLs of its column's type.
    fn typed_chunk(&self, chunk: &DataChunk) -> DataChunk {
        let mut columns = chunk.columns().to_vec();
        for (vector, column) in columns.iter_mut().zip(&self.columns) {
            if vector.logical_type() != &column.ty {
                // an untyped NULL column
                *vector = Vector::constant_null(column.ty.clone());
            }
        }
        DataChunk::from_columns(columns, chunk.len())
    }

    /// Whether the statistics of the columns come from their values alone, so that a thread can find those of
    /// the rows it sank.
    fn typed_statistics(&self) -> bool {
        let types: Vec<LogicalType> = self.columns.iter().map(|column| column.ty.clone()).collect();
        crate::optimizer::statistics::takes_typed_statistics(&types)
    }

    /// The rows of a morsel a thread finished, with their statistics, into `pending`.
    fn finish_morsel(&self, batch: usize, rows: ColumnDataCollection) {
        if rows.is_empty() {
            return;
        }
        // the statistics of each chunk, once: merged they are the morsel's, and of a whole vector they are its zone
        let chunks = self
            .typed_statistics()
            .then(|| crate::optimizer::statistics::chunk_statistics(&rows));
        let stats = chunks.as_ref().and_then(|chunks| {
            chunks
                .iter()
                .flatten()
                .cloned()
                .reduce(crate::optimizer::statistics::merge_appended_statistics)
        });
        // the zones and distinct values that `finalize` gathers, of this morsel's vectors, while its rows are fresh
        let vectors = super::zone_map::morsel_statistics(&rows, chunks.as_deref());
        self.ordered.lock().pending.insert(batch, (rows, stats, Some(vectors)));
    }

    /// Whether the rows go to a database file.
    fn in_file(&self) -> bool {
        self.schema.ahead_writer().is_some()
    }

    /// The table that rows for a database file go to until the new one is made.
    fn unlisted(&self) -> &Arc<TableCatalogEntry> {
        self.unlisted
            .get_or_init(|| Arc::new(self.schema.unlisted_table(&self.table_name, self.columns.clone())))
    }

    /// A chunk appended to `unlisted`, after those before it.
    fn append_unlisted(&self, chunk: &DataChunk) -> Result<()> {
        let table = self.unlisted();
        // a full chunk is kept as it is, sharing its vectors, rather than copied
        table.append_storage()?.append_dense(&self.typed_chunk(chunk));
        self.parallel_rows
            .fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed);
        check_buffered_rows(&table.types(), table.rows_in_memory())
    }
}

impl PhysicalOperator for PhysicalCreateTableAs {
    fn name(&self) -> &'static str {
        "CREATE_TABLE_AS"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        if self.in_file() {
            self.append_unlisted(chunk)?;
            let table = self.unlisted();
            return table.write_ahead_when_full(written_at_once(table));
        }
        let mut data = self.data.lock();
        // a full chunk is kept as it is, sharing its vectors, rather than copied
        data.append_dense(&self.typed_chunk(chunk));
        let parallel = self.parallel_rows.load(std::sync::atomic::Ordering::Relaxed);
        check_buffered_rows(data.types(), data.len() + parallel)
    }
    /// Threads sink the rows of a table in memory, each morsel of the source into rows of its own. Those of a table of
    /// a database file are appended in the order of the morsels, as they come, and the row groups they fill are
    /// written by the threads.
    fn parallel_sink(&self) -> bool {
        // the morsels are numbered without gaps, also those of a materialized CTE: as it takes no rows from elsewhere
        // (`ExternalInput::Unsupported`), it reads the stored rows
        true
    }
    fn sink_threads(&self, threads: usize) -> usize {
        if self.in_file() {
            return self.batches.sink_threads(self.unlisted(), threads);
        }
        threads
    }
    fn local_sink_state(&self) -> LocalSinkState {
        if self.in_file() {
            return self.batches.local_state();
        }
        let mut ordered = self.ordered.lock();
        if ordered.active == 0 {
            // a pipeline starts: the rows sunk without threads so far go before its own
            let mut data = self.data.lock();
            if !data.is_empty() {
                let types = data.types().to_vec();
                let rows = std::mem::replace(&mut *data, ColumnDataCollection::new(types));
                self.parallel_rows
                    .fetch_add(rows.len(), std::sync::atomic::Ordering::Relaxed);
                ordered.parts.push((rows, None, None));
            }
        }
        ordered.active += 1;
        Box::new(CreateTableLocal::None)
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        if let Some(rows) = local.downcast_mut::<MorselRows>() {
            let unlisted = self.unlisted();
            if !self.batches.append_alone(unlisted, || self.append_unlisted(chunk))? {
                rows.push(&self.typed_chunk(chunk));
            }
            return Ok(());
        }
        let local: &mut CreateTableLocal = local.downcast_mut().expect("create table local state");
        if local.as_ref().is_some_and(|(current, _)| *current != batch)
            && let Some((current, rows)) = local.take()
        {
            self.finish_morsel(current, rows);
        }
        let (_, rows) = local.get_or_insert_with(|| {
            let types = self.columns.iter().map(|column| column.ty.clone()).collect();
            (batch, ColumnDataCollection::new(types))
        });
        rows.append_dense(&self.typed_chunk(chunk));
        let total = self
            .parallel_rows
            .fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed)
            + chunk.len();
        check_buffered_rows(rows.types(), total + self.data.lock().len())
    }
    fn batch_done_local(&self, local: &mut LocalSinkState, batch: usize) -> Result<()> {
        if let Some(rows) = local.downcast_mut::<MorselRows>() {
            let rows = rows.take();
            return self
                .batches
                .save(self.unlisted(), batch, rows, &|chunk| self.append_unlisted(chunk));
        }
        let local: &mut CreateTableLocal = local.downcast_mut().expect("create table local state");
        if let Some((batch, rows)) = local.take() {
            self.finish_morsel(batch, rows);
        }
        Ok(())
    }
    fn combine_local(&self, mut local: LocalSinkState) -> Result<()> {
        if local.is::<MorselRows>() {
            return self.batches.combine(self.unlisted());
        }
        self.batch_done_local(&mut local, 0)?;
        let mut ordered = self.ordered.lock();
        ordered.active -= 1;
        if ordered.active == 0 {
            // every morsel of the pipeline is claimed and sunk: they go in the order of the source
            let pending = std::mem::take(&mut ordered.pending);
            ordered.parts.extend(pending.into_values());
        }
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        if self.in_file() {
            let unlisted = self.unlisted();
            self.batches
                .append_waiting(true, &|chunk| self.append_unlisted(chunk), &|| true, &|| Ok(()))?;
            self.batches.check_all_appended()?;
            write_claimed(unlisted, temporary::current().threads())?;
            unlisted.end_claims();
            self.batches.count_no_more();
        }
        let table = self.schema.create_table(
            &self.table_name,
            self.columns.clone(),
            Vec::new(),
            Vec::new(),
            self.on_conflict,
        )?;
        if let Some(table) = table {
            table.from_query.store(true, std::sync::atomic::Ordering::Relaxed);
            let mut data = self.data.lock();
            // the row groups written so far are its first rows, the blocks still open its own, and the rest in memory
            if let Some(unlisted) = self.unlisted.get() {
                let rows = ColumnDataCollection::new(table.types());
                *data = std::mem::replace(&mut *unlisted.append_storage()?, rows);
                // without rows in memory, only what is in blocks
                if let Some(source) = unlisted.source() {
                    table.set_appended(source);
                }
                *table.append_blocks.lock() = std::mem::take(&mut *unlisted.append_blocks.lock());
            }
            let parts = std::mem::take(&mut self.ordered.lock().parts);
            if parts.is_empty() {
                // the rows move into the table, whose memory would otherwise be needed twice; `get_data` counts them
                let rows = std::mem::replace(&mut *data, ColumnDataCollection::new(table.types()));
                if self.unlisted.get().is_none() {
                    self.parallel_rows
                        .fetch_add(rows.len(), std::sync::atomic::Ordering::Relaxed);
                }
                table.append_storage()?.combine(rows);
                crate::optimizer::statistics::note_appended_rows(&table, 0);
                super::zone_map::gather_appended_statistics(&table, temporary::current().threads(), &[]);
                return Ok(());
            }
            let stats = if self.typed_statistics() {
                let threads = temporary::current().threads();
                let types = table.types();
                let found = |rows: &ColumnDataCollection, stats: &Option<Vec<ColumnStatistics>>| match stats {
                    Some(stats) => Some(stats.clone()),
                    None => crate::optimizer::statistics::appended_statistics(rows, &types, threads),
                };
                parts
                    .iter()
                    .map(|(rows, stats, _)| found(rows, stats))
                    .chain(std::iter::once(found(&data, &None)))
                    .flatten()
                    .reduce(crate::optimizer::statistics::merge_appended_statistics)
            } else {
                None
            };
            // the rows threads sank, morsel by morsel, then those sunk without threads after them: the chunks of a
            // morsel move into the table as they are, where the rows before them end on a full chunk
            // each morsel's statistics of its vectors, with the row of the table it starts at
            let mut start = 0;
            let mut known = Vec::new();
            let mut collections = Vec::with_capacity(parts.len());
            for (rows, _, vectors) in parts {
                if let Some(vectors) = vectors {
                    known.push((start, vectors));
                }
                start += rows.len();
                collections.push(rows);
            }
            let rows = concat_in_order(&table.types(), collections, temporary::current().threads());
            let mut storage = table.append_storage()?;
            storage.combine(rows);
            storage.append_collection(&data);
            drop(storage);
            if let Some(stats) = stats {
                crate::optimizer::statistics::record_appended_statistics(&table, 0, stats, None);
            }
            super::zone_map::gather_appended_statistics(&table, temporary::current().threads(), &known);
        }
        Ok(())
    }
    fn is_source(&self) -> bool {
        true
    }
    fn source_state(&self) -> SourceState {
        Box::new(false)
    }
    fn get_data(&self, state: &mut SourceState) -> Result<Option<DataChunk>> {
        let done = state.downcast_mut::<bool>().expect("create table state");
        if *done {
            return Ok(None);
        }
        *done = true;
        let mut chunk = DataChunk::new(&self.types);
        let flushed = self.parallel_rows.load(std::sync::atomic::Ordering::Relaxed);
        chunk.append_row(&[Value::bigint((self.data.lock().len() + flushed) as i64)])?;
        Ok(Some(chunk))
    }
}

/// `PhysicalCreateTable`.
#[derive(Debug)]
pub struct PhysicalCreateTable {
    pub types: Vec<LogicalType>,
    pub schema: Arc<SchemaCatalogEntry>,
    pub table_name: String,
    pub columns: Vec<ColumnDefinition>,
    pub generated: Vec<GeneratedColumn>,
    pub constraints: Vec<TableConstraint>,
    pub on_conflict: OnCreateConflict,
    pub type_dependencies: Vec<(String, UsedType)>,
}

impl PhysicalOperator for PhysicalCreateTable {
    fn name(&self) -> &'static str {
        "CREATE_TABLE"
    }
    fn types(&self) -> &[LogicalType] {
        &self.types
    }
    fn is_source(&self) -> bool {
        true
    }
    fn get_data(&self, _state: &mut SourceState) -> Result<Option<DataChunk>> {
        let table = self.schema.create_table(
            &self.table_name,
            self.columns.clone(),
            self.generated.clone(),
            self.constraints.clone(),
            self.on_conflict,
        )?;
        if let Some(table) = table {
            *table.type_dependencies.lock() = self.type_dependencies.clone();
        }
        Ok(None)
    }
}

/// `PhysicalMaterializedCollector`, and `PhysicalBatchCollector` when threads gather the query
/// result: each keeps the rows of a morsel together, and they go into the result in the order
/// of the morsels, which is the order one thread would have given them.
#[derive(Debug)]
pub struct PhysicalResultCollector {
    /// what its rows take of the memory limit, for rows that can't go to a temporary file
    pub buffered: Buffered,
    /// what its rows in memory take of the query's memory; `None` for rows that can't go to a temporary file
    /// (GEOMETRY, VARIANT), which stay in memory, up to 2 GiB
    memory: Option<OperatorMemory>,
    pub types: Vec<LogicalType>,
    pub children: Vec<Box<dyn PhysicalOperator>>,
    /// the rows of the serial sink
    gathered: Mutex<Gathered>,
    /// the rows of each morsel, from threads
    batches: Mutex<Vec<(usize, ResultCollection)>>,
    /// how many rows threads gathered
    parallel_rows: AtomicUsize,
    /// where the rows go instead of `result`, for a streaming result (`PhysicalBufferedCollector`)
    stream: Option<StreamTarget>,
    /// how many rows at each end of the result to keep, if it does not keep them all: those gathered are in `gathered`
    ends: Option<usize>,
}

/// The rows of each morsel a thread gathered, in the order it gathered them.
type LocalBatches = Vec<(usize, ColumnDataCollection)>;

/// What a thread (or the serial sink) of a collector gathered: in memory only, or in memory and in a temporary file.
#[derive(Debug)]
enum Gathered {
    Memory(LocalBatches),
    Spilling(Gatherer),
    /// the first and last rows only
    Ends(Ends),
}

impl Gathered {
    fn new(spills: bool) -> Self {
        if spills {
            Gathered::Spilling(Gatherer::default())
        } else {
            Gathered::Memory(LocalBatches::new())
        }
    }

    /// (what keeps only the ends of the result is finished once all of it is together)
    fn finish(self, types: &[LogicalType]) -> Result<Vec<(usize, ResultCollection)>> {
        match self {
            Gathered::Ends(ends) => Ok(vec![(0, ends.finish(types))]),
            Gathered::Memory(batches) => Ok(batches.into_iter().map(|(batch, rows)| (batch, rows.into())).collect()),
            Gathered::Spilling(gatherer) => gatherer.finish(types),
        }
    }
}

/// The reader of a streaming result, and the morsels threads finished ahead of those before them, which wait until
/// those are sent so that the reader gets the rows in the order one thread would have given them
/// (`BatchedBufferedData`).
#[derive(Debug)]
struct StreamTarget {
    sender: ResultSender,
    order: Mutex<StreamOrder>,
    /// the reader had no room for rows a thread finished: threads take no more morsels until it caught up
    behind: AtomicBool,
}

#[derive(Debug, Default)]
struct StreamOrder {
    /// the morsel whose rows go next
    next: usize,
    /// the rows of morsels finished before `next` was
    ready: BTreeMap<usize, Vec<DataChunk>>,
}

impl StreamTarget {
    fn send(&self, chunk: DataChunk) -> Result<()> {
        if chunk.is_empty() {
            return Ok(());
        }
        self.sender.send(StreamItem::Chunk(chunk))
    }

    /// Sends the rows of the morsels that are next in order, as long as they are finished, waiting for the reader.
    /// Only for the query's own thread: one of the shared threads that waited would keep it from other queries.
    fn send_ready(&self, order: &mut StreamOrder) -> Result<()> {
        while let Some(chunks) = order.ready.remove(&order.next) {
            order.next += 1;
            chunks.into_iter().try_for_each(|chunk| self.send(chunk))?;
        }
        self.behind.store(false, Ordering::Release);
        Ok(())
    }

    /// [`Self::send_ready`] for the threads of a pipeline, which don't wait: once the reader has no room, the rest
    /// stays queued, and the threads stop taking morsels.
    fn try_send_ready(&self, order: &mut StreamOrder) -> Result<()> {
        while let Some(chunks) = order.ready.remove(&order.next) {
            let mut chunks = chunks.into_iter();
            while let Some(chunk) = chunks.next() {
                if chunk.is_empty() {
                    continue;
                }
                if let Some(StreamItem::Chunk(chunk)) = self.sender.try_send(StreamItem::Chunk(chunk))? {
                    let rest = std::iter::once(chunk).chain(chunks).collect();
                    order.ready.insert(order.next, rest);
                    self.behind.store(true, Ordering::Release);
                    return Ok(());
                }
            }
            order.next += 1;
        }
        Ok(())
    }
}

impl PhysicalResultCollector {
    pub fn new(child: Box<dyn PhysicalOperator>) -> Self {
        let types = child.types().to_vec();
        let spills = crate::storage::log_writer::can_serialize(&types);
        Self {
            buffered: Buffered::new(MemoryTag::ColumnData),
            memory: spills.then(|| OperatorMemory::new(MemoryTag::ColumnData)),
            gathered: Mutex::new(Gathered::new(spills)),
            types,
            children: vec![child],
            batches: Mutex::default(),
            parallel_rows: AtomicUsize::new(0),
            stream: None,
            ends: None,
        }
    }

    /// A collector that keeps the first and the last `keep` rows, and counts those between, for a client that shows
    /// no others.
    pub fn ends(child: Box<dyn PhysicalOperator>, keep: usize) -> Self {
        Self {
            gathered: Mutex::new(Gathered::Ends(Ends::new(keep))),
            ends: Some(keep),
            buffered: Buffered::new(MemoryTag::ColumnData),
            ..Self::new(child)
        }
    }

    /// A collector that sends the rows to `sender` as the query gives them, instead of keeping them in `result`
    /// (`PhysicalBufferedCollector`).
    pub fn streaming(child: Box<dyn PhysicalOperator>, sender: ResultSender) -> Self {
        Self {
            buffered: Buffered::new(MemoryTag::ColumnData),
            stream: Some(StreamTarget {
                sender,
                order: Mutex::default(),
                behind: AtomicBool::new(false),
            }),
            ..Self::new(child)
        }
    }

    /// What a thread starts to gather in.
    fn new_gathered(&self) -> Gathered {
        match self.ends {
            Some(keep) => Gathered::Ends(Ends::new(keep)),
            None => Gathered::new(self.memory.is_some()),
        }
    }

    /// Whether the rows went to a stream rather than into `result`.
    pub fn is_streaming(&self) -> bool {
        self.stream.is_some()
    }

    /// The rows it gathered, once the plan ran: in memory, and in temporary files past what the memory limit let it
    /// keep there.
    pub fn take_result(&self) -> Result<ResultCollection> {
        let mut result = ResultCollection::new(self.types.clone());
        let gathered = std::mem::replace(&mut *self.gathered.lock(), self.new_gathered());
        for (_, rows) in gathered.finish(&self.types)? {
            result.combine(rows);
        }
        let mut batches = std::mem::take(&mut *self.batches.lock());
        batches.sort_by_key(|(batch, _)| *batch);
        for (_, rows) in batches {
            result.combine(rows);
        }
        Ok(result)
    }

    /// Adds the rows of `chunk`, of morsel `batch`, to `gathered`.
    fn gather(&self, gathered: &mut Gathered, batch: usize, chunk: &DataChunk) -> Result<()> {
        match gathered {
            Gathered::Spilling(gatherer) => {
                let memory = self.memory.as_ref().expect("a spilling collector has its memory");
                gatherer.append(batch, chunk, memory)
            }
            Gathered::Ends(ends) => {
                ends.append(batch, chunk);
                Ok(())
            }
            Gathered::Memory(local) => {
                if local.last().is_none_or(|(last, _)| *last != batch) {
                    local.push((batch, ColumnDataCollection::new(self.types.clone())));
                }
                self.buffered.add_chunk(chunk);
                local.last_mut().expect("just pushed").1.append(chunk);
                let rows = self.parallel_rows.fetch_add(chunk.len(), Ordering::Relaxed) + chunk.len();
                check_buffered_rows(&self.types, rows)
            }
        }
    }
}

impl PhysicalOperator for PhysicalResultCollector {
    fn name(&self) -> &'static str {
        "RESULT_COLLECTOR"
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
    fn sink(&self, chunk: &DataChunk) -> Result<()> {
        if let Some(stream) = &self.stream {
            return stream.send(flat_copy(chunk));
        }
        let mut gathered = self.gathered.lock();
        self.gather(&mut gathered, 0, chunk)
    }
    fn parallel_sink(&self) -> bool {
        true
    }
    fn local_sink_state(&self) -> LocalSinkState {
        if self.stream.is_some() {
            return Box::new(Vec::<DataChunk>::new());
        }
        Box::new(self.new_gathered())
    }
    fn sink_local(&self, local: &mut LocalSinkState, batch: usize, chunk: &DataChunk) -> Result<()> {
        if self.stream.is_some() {
            // the rows of the morsel this thread is on, until it finishes it
            let local: &mut Vec<DataChunk> = local.downcast_mut().expect("streaming collector local state");
            if !chunk.is_empty() {
                local.push(flat_copy(chunk));
            }
            return Ok(());
        }
        let local: &mut Gathered = local.downcast_mut().expect("collector local state");
        // (the rows of the serial sink, as morsel 0, come before those of threads)
        let batch = if self.ends.is_some() { batch + 1 } else { batch };
        self.gather(local, batch, chunk)
    }
    fn batch_done_local(&self, local: &mut LocalSinkState, batch: usize) -> Result<()> {
        let Some(stream) = &self.stream else {
            return Ok(());
        };
        let local: &mut Vec<DataChunk> = local.downcast_mut().expect("streaming collector local state");
        let chunks = std::mem::take(local);
        let mut order = stream.order.lock();
        order.ready.insert(batch, chunks);
        stream.try_send_ready(&mut order)
    }
    fn sink_paused(&self) -> bool {
        self.stream
            .as_ref()
            .is_some_and(|stream| stream.behind.load(Ordering::Acquire))
    }
    fn wait_for_reader(&self) -> Result<()> {
        let Some(stream) = &self.stream else {
            return Ok(());
        };
        let mut order = stream.order.lock();
        stream.send_ready(&mut order)
    }
    fn combine_local(&self, local: LocalSinkState) -> Result<()> {
        if self.stream.is_some() {
            // `batch_done_local` sent or queued every morsel the thread finished
            return Ok(());
        }
        let local = *local.downcast::<Gathered>().expect("collector local state");
        let local = match local {
            Gathered::Ends(ends) => {
                if let Gathered::Ends(all) = &mut *self.gathered.lock() {
                    all.combine(ends);
                }
                return Ok(());
            }
            local => local,
        };
        let batches = local.finish(&self.types)?;
        self.batches.lock().extend(batches);
        Ok(())
    }
    fn finalize(&self) -> Result<()> {
        if let Some(stream) = &self.stream {
            // every morsel is finished, so those still queued go in their order
            let mut order = stream.order.lock();
            for (_, chunks) in std::mem::take(&mut order.ready) {
                chunks.into_iter().try_for_each(|chunk| stream.send(chunk))?;
            }
            return Ok(());
        }
        // the rows are taken with `take_result`, once the plan ran
        Ok(())
    }
}

/// A chunk of its own for the reader of a stream, its vectors flat as a gathered result's are.
fn flat_copy(chunk: &DataChunk) -> DataChunk {
    let mut copy = chunk.clone();
    copy.flatten();
    copy
}

/// `Dynamic Filters` of a scan: the join filters among the conjuncts of its filter, once their joins gave them.
pub(crate) fn dynamic_filters_of(filter: Option<&BoundExpr>) -> Option<String> {
    let mut found: Vec<(String, Vec<String>)> = Vec::new();
    let mut visit = |expr: &BoundExpr| {
        // a join's bound of its build keys, once it has one
        if let BoundExprKind::TopNFilter { child, filter } = &expr.kind
            && filter.join_bound
            && let Some(bound) = filter.boundary()
        {
            let op = if filter.comparison == pintaildb_parser::ast::ComparisonOp::GreaterThanOrEqual {
                ">="
            } else {
                "<="
            };
            let text = format!("optional: {child} {op} {}", BoundExpr::constant(bound));
            let name = child.to_string();
            match found.iter_mut().find(|(n, _)| *n == name) {
                Some((_, texts)) => texts.push(text),
                None => found.push((name, vec![text])),
            }
            return;
        }
        if let BoundExprKind::JoinFilter {
            child,
            filter,
            keep_null,
        } = &expr.kind
            && let Some(text) = filter.describe(child, *keep_null)
        {
            let name = child.to_string();
            match found.iter_mut().find(|(n, _)| *n == name) {
                Some((_, texts)) => texts.push(text),
                None => found.push((name, vec![text])),
            }
        }
    };
    match filter.map(|f| &f.kind) {
        Some(BoundExprKind::Conjunction { and: true, children }) => children.iter().for_each(&mut visit),
        Some(_) => visit(filter.expect("matched")),
        None => {}
    }
    // `TableFilterSet::PushFilter`: the filters of one column are one AND
    let lines: Vec<String> = found
        .into_iter()
        .map(|(_, texts)| match texts.as_slice() {
            [one] => one.clone(),
            _ => format!("({})", texts.join(" AND ")),
        })
        .collect();
    (!lines.is_empty()).then(|| lines.join("\n"))
}

/// The Top-N filters among the conjuncts of a scan's filter, as `Filters` shows them.
pub(crate) fn top_n_filters_of(filter: Option<&BoundExpr>) -> Vec<String> {
    let conjuncts: Vec<&BoundExpr> = match filter.map(|f| &f.kind) {
        Some(BoundExprKind::Conjunction { and: true, children }) => children.iter().collect(),
        Some(_) => filter.into_iter().collect(),
        None => Vec::new(),
    };
    conjuncts
        .into_iter()
        .filter(|c| matches!(&c.kind, BoundExprKind::TopNFilter { filter, .. } if !filter.join_bound))
        .map(|c| c.to_string())
        .collect()
}

/// `prune` with each `struct_extract` of a column of the scan, of constant fields, as a position past `column_ids`,
/// and the table column and field of each: the segments of a STRUCT's fields have statistics of their own.
fn struct_fields_of(
    prune: &BoundExpr,
    column_ids: &[usize],
) -> Option<(BoundExpr, Vec<(usize, crate::planner::logical::PushedExtract)>)> {
    // the column of the chain of extracts `expr` is, and the expression of the field on `Reference(0)`
    fn chain(expr: &BoundExpr) -> Option<(usize, BoundExpr, Vec<String>)> {
        let BoundExprKind::Function { function, children, .. } = &expr.kind else {
            return None;
        };
        if function.name != "struct_extract"
            || children.len() != 2
            || !matches!(children[1].kind, BoundExprKind::Constant(_))
        {
            return None;
        }
        let key = match &children[1].kind {
            BoundExprKind::Constant(value) => value.try_to_string().ok()?,
            _ => unreachable!("checked"),
        };
        let (position, base, mut names) = match &children[0].kind {
            BoundExprKind::Reference(position) => (
                *position,
                BoundExpr::new(BoundExprKind::Reference(0), children[0].return_type.clone()),
                Vec::new(),
            ),
            _ => chain(&children[0])?,
        };
        let mut field = expr.clone();
        if let BoundExprKind::Function { children, .. } = &mut field.kind {
            children[0] = base;
        }
        names.push(key);
        Some((position, field, names))
    }
    fn rewrite(
        expr: &mut BoundExpr,
        column_ids: &[usize],
        fields: &mut Vec<(usize, crate::planner::logical::PushedExtract)>,
    ) {
        if let Some((position, field, names)) = chain(expr)
            && let Some(&column) = column_ids.get(position)
            && column != COLUMN_IDENTIFIER_ROW_ID
            && column != COLUMN_IDENTIFIER_ROW_NUMBER
        {
            let ty = expr.return_type.clone();
            let at = match fields.iter().position(|(c, f)| *c == column && f.names == names) {
                Some(at) => at,
                None => {
                    fields.push((
                        column,
                        crate::planner::logical::PushedExtract {
                            names,
                            expression: field,
                            variant_path: None,
                        },
                    ));
                    fields.len() - 1
                }
            };
            *expr = BoundExpr::new(BoundExprKind::Reference(column_ids.len() + at), ty);
            return;
        }
        for child in expr.children_mut() {
            rewrite(child, column_ids, fields);
        }
    }
    let mut prune = prune.clone();
    let mut fields = Vec::new();
    rewrite(&mut prune, column_ids, &mut fields);
    Some((prune, fields))
}

/// Replaces the subtrees of `expr` equal to `subtree` with the first column of the input; whether there were any.
fn replace_subtree(expr: &mut BoundExpr, subtree: &BoundExpr) -> bool {
    if format!("{expr:?}") == format!("{subtree:?}") {
        *expr = BoundExpr {
            kind: BoundExprKind::Reference(0),
            return_type: subtree.return_type.clone(),
            alias: String::new(),
        };
        return true;
    }
    let mut replaced = false;
    for child in expr.children_mut() {
        replaced |= replace_subtree(child, subtree);
    }
    replaced
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Rows to save behind a morsel that never came are an error, not left out.
    #[test]
    fn a_missing_morsel_to_save_is_an_error() {
        let batches = InsertBatches::default();
        let finish = |batch| batches.finish(batch, Vec::new(), &|_| Ok(()), &|| true, &|| Ok(()));
        finish(0).unwrap();
        batches.check_all_appended().unwrap();
        finish(2).unwrap();
        let error = batches.start_over().expect_err("morsel 1 is missing");
        assert_eq!(error.kind, ErrorKind::Internal);
        finish(1).unwrap();
        batches.start_over().unwrap();
        // the next pipeline counts from 0
        finish(0).unwrap();
        batches.check_all_appended().unwrap();
    }

    /// A thread whose rows are nearly all of groups of their own stops looking them up, but not where they come in the
    /// order of their group, when they are not looked up anyway.
    #[test]
    fn lookups_are_not_skipped_for_groups_in_order() {
        let memory = temporary::QueryMemory::new(crate::storage::buffer_pool::BufferPool::new(1 << 30), None, None);
        memory.set_threads(8);
        let skips = |key: fn(usize) -> i64| {
            let mut state = AggregateSinkState::new(vec![LogicalType::BIGINT], &[]);
            let mut table = GroupTable::new(vec![LogicalType::BIGINT]).unwrap();
            for chunk in 0..4 {
                let keys = |row| key(chunk * STANDARD_VECTOR_SIZE + row);
                let keys = Vector::from_fn::<i64>(LogicalType::BIGINT, STANDARD_VECTOR_SIZE, keys);
                let groups = DataChunk::from_columns(vec![keys], STANDARD_VECTOR_SIZE);
                table.find_or_create_runs(&groups).unwrap();
            }
            state.cycle_rows = table.len();
            state.sink_rows = LOOKUP_SAMPLE_ROWS;
            state.table = Some(table);
            temporary::with_memory(memory.clone(), || PhysicalAggregate::maybe_skip_lookups(&mut state));
            state.lookups_skipped_at.is_some()
        };
        assert!(skips(|row| (row as i64 * 7919) % 1_000_003));
        assert!(!skips(|row| row as i64));
    }

    #[test]
    fn shared_hashes_are_those_of_more_than_one_group() {
        let part = |hashes: Vec<u64>| PartData {
            values: Vec::new(),
            rows: None,
            hashes,
            states: Vec::new(),
            ids: Vec::new(),
        };
        // 5_000 hashes of one part, 5_000 of another, of which every tenth is in the first too; and two hashes that
        // differ only in the two lowest bits, which the table takes for the same
        let mix = |i: u64| pintaildb_common::hash::murmur64(i).wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let first: Vec<u64> = (0..5_000).map(mix).collect();
        let second: Vec<u64> = (0..5_000u64)
            .map(|i| if i % 10 == 0 { mix(i) } else { mix(i + 1_000_000) })
            .collect();
        let near = mix(42_000_000) & !3;
        let parts = [
            part(first),
            part(second.clone()),
            part(vec![near]),
            part(vec![near | 1]),
        ];
        let shared = SharedHashes::of(&parts, 10_002);
        assert_eq!(shared.len(), 500 + 1);
        // every tenth group of each of the first two parts, and both of the last two, by their place among all
        let tenths: Vec<u32> = (0..5_000u32).filter(|i| i % 10 == 0).collect();
        assert_eq!(shared.rows_of(0, 5_000), tenths);
        assert_eq!(shared.rows_of(5_000, 5_000), tenths);
        assert_eq!(shared.rows_of(10_000, 2), vec![0, 1]);
        // spans that start and end within words of the marks
        assert_eq!(shared.rows_of(3, 25), vec![7, 17]);
        assert_eq!(shared.rows_of(4_990, 30), vec![0, 10, 20]);
        assert_eq!(shared.rows_of(9_999, 2), vec![1]);
        assert_eq!(shared.rows_of(130, 0), Vec::<u32>::new());
    }

    /// A thread that has its states by slot joins one that ran out of memory and spilled, or one that never got that
    /// far: every group comes out once, with the rows of both.
    #[test]
    fn threads_by_slot_join_those_that_look_groups_up() {
        const GROUPS: i64 = 50_000;
        for spills in [true, false] {
            let types = vec![LogicalType::BIGINT, LogicalType::BIGINT];
            let column = |i: usize| BoundExpr::new(BoundExprKind::Reference(i), LogicalType::BIGINT);
            let count = crate::function::BuiltinFunctions::get()
                .aggregate("count_star")
                .and_then(|set| crate::function::binder::bind_aggregate_function(set, Vec::new(), None, false).ok())
                .expect("count(*) binds");
            let scan = PhysicalDummyScan { types: types.clone() };
            let mut aggregate =
                PhysicalAggregate::new(types, vec![column(0)], vec![count], &[], &[], vec![Box::new(scan)]);
            aggregate.dense = Some(vec![PerfectHashGroup { min: 0, bits: 16 }]);
            let sink = |local: &mut LocalSinkState, rows: std::ops::Range<i64>| {
                for start in rows.step_by(STANDARD_VECTOR_SIZE) {
                    let key = |i: usize| (start + i as i64) * 7919 % GROUPS;
                    let keys = Vector::from_fn::<i64>(LogicalType::BIGINT, STANDARD_VECTOR_SIZE, key);
                    let chunk = DataChunk::from_columns(vec![keys.clone(), keys], STANDARD_VECTOR_SIZE);
                    aggregate.sink_local(local, 0, &chunk).unwrap();
                }
            };
            let rows = (200 * STANDARD_VECTOR_SIZE) as i64;
            let state = |local: &LocalSinkState, by_slot: bool| {
                let states: &Vec<AggregateSinkState> = local.downcast_ref().expect("aggregate local state");
                assert_eq!(states[0].slots.is_some(), by_slot);
            };
            let (mut dense, mut other) = (aggregate.local_sink_state(), aggregate.local_sink_state());
            sink(&mut dense, 0..rows);
            state(&dense, true);
            let few = (2 * STANDARD_VECTOR_SIZE) as i64;
            sink(&mut other, 0..few);
            if spills {
                let states: &mut Vec<AggregateSinkState> = other.downcast_mut().expect("aggregate local state");
                states[0].full = true;
                sink(&mut other, few..rows);
            }
            state(&other, false);
            aggregate.combine_local(dense).unwrap();
            aggregate.combine_local(other).unwrap();
            aggregate.finalize().unwrap();
            let (mut groups, mut total) = (std::collections::HashSet::new(), 0);
            let mut source = aggregate.source_state();
            while let Some(chunk) = aggregate.get_data(&mut source).unwrap() {
                for row in 0..chunk.len() {
                    let value = |column: usize| chunk.column(column).get_value(row).as_i128().unwrap();
                    assert!(groups.insert(value(0)), "a group twice");
                    total += value(1);
                }
            }
            assert_eq!(groups.len() as i64, GROUPS);
            assert_eq!(total as i64, rows + if spills { rows } else { few });
        }
    }

    /// A piece that waits for the spilled rows of its partition takes less than half of what it did, and gives the same
    /// values, hashes and states after.
    #[test]
    fn waiting_pieces_are_small_and_whole() {
        const GROUPS: usize = 100_000;
        let sum = {
            let argument = BoundExpr::new(BoundExprKind::Reference(1), LogicalType::BIGINT);
            crate::function::BuiltinFunctions::get()
                .aggregate("sum")
                .and_then(|set| crate::function::binder::bind_aggregate_function(set, vec![argument], None, false).ok())
                .expect("the aggregate binds")
        };
        let kind = sum.function.kind;
        let types = vec![LogicalType::BIGINT, LogicalType::BIGINT];
        let column = BoundExpr::new(BoundExprKind::Reference(0), LogicalType::BIGINT);
        let output = vec![LogicalType::BIGINT, sum.return_type.clone()];
        let scan = PhysicalDummyScan { types };
        let aggregate = PhysicalAggregate::new(output, vec![column], vec![sum], &[], &[], vec![Box::new(scan)]);
        let values: Vec<DataChunk> = (0..GROUPS)
            .step_by(STANDARD_VECTOR_SIZE)
            .map(|first| {
                let count = STANDARD_VECTOR_SIZE.min(GROUPS - first);
                let keys = Vector::from_fn::<i64>(LogicalType::BIGINT, count, |i| (first + i) as i64);
                DataChunk::from_columns(vec![keys], count)
            })
            .collect();
        let pieces = || {
            let table = GroupTable::from_values(vec![LogicalType::BIGINT], &values).unwrap();
            let mut states = state_list(&aggregate.aggregates[0]);
            states.resize(GROUPS, kind);
            let mut parts = Vec::new();
            let bytes = aggregate.partition_table(&table, vec![states], &mut parts, merge_partitions(false));
            (parts.into_iter().flatten().collect::<Vec<PartData>>(), bytes)
        };
        let (before, bytes) = pieces();
        let (mut waiting, _) = pieces();
        let small: usize = waiting.iter_mut().map(|piece| piece.wait(|_, _| 0)).sum();
        assert!(small * 2 < bytes, "{small} bytes of {bytes}");
        assert_eq!(before.len(), waiting.len());
        let mut groups = 0;
        for (mut before, mut after) in before.into_iter().zip(waiting) {
            let values = after.take_values().unwrap();
            let states = after.take_states();
            assert_eq!(after.take_hashes(&values).unwrap(), before.hashes);
            assert_eq!(format!("{states:?}"), format!("{:?}", before.take_states()));
            let keys = |chunks: Vec<DataChunk>| -> Vec<Value> {
                let of = |chunk: &DataChunk| {
                    (0..chunk.len())
                        .map(|row| chunk.column(0).get_value(row))
                        .collect::<Vec<_>>()
                };
                chunks.iter().flat_map(of).collect()
            };
            groups += before.hashes.len();
            assert_eq!(
                format!("{:?}", keys(values)),
                format!("{:?}", keys(before.take_values().unwrap()))
            );
        }
        assert_eq!(groups, GROUPS);
    }

    /// Threads that sum DOUBLEs of many groups share tables where they get few rows for the states that each would have
    /// by slot, and have their own where there are many rows, their number isn't known, or the sums are of integers.
    #[test]
    fn wide_states_by_slot_need_many_rows() {
        let chosen = |name: &str, ty: LogicalType, most_rows: Option<u64>, threads: usize| {
            let argument = BoundExpr::new(BoundExprKind::Reference(1), ty.clone());
            let sum = crate::function::BuiltinFunctions::get()
                .aggregate(name)
                .and_then(|set| crate::function::binder::bind_aggregate_function(set, vec![argument], None, false).ok())
                .expect("the aggregate binds");
            let types = vec![LogicalType::BIGINT, ty.clone()];
            let group = BoundExpr::new(BoundExprKind::Reference(0), LogicalType::BIGINT);
            let scan = PhysicalDummyScan { types: types.clone() };
            let output = vec![LogicalType::BIGINT, sum.return_type.clone()];
            let mut aggregate = PhysicalAggregate::new(output, vec![group], vec![sum], &[], &[], vec![Box::new(scan)]);
            aggregate.dense = Some(vec![PerfectHashGroup { min: 0, bits: 18 }]);
            aggregate.most_rows = most_rows;
            temporary::with_threads(threads, || {
                let mut local = aggregate.local_sink_state();
                // (a slot is for NULL, and the values count from one)
                for chunk in 0..160 {
                    let key = |i: usize| ((chunk * STANDARD_VECTOR_SIZE + i) as i64 * 7919) % ((1 << 18) - 2);
                    let keys = Vector::from_fn::<i64>(LogicalType::BIGINT, STANDARD_VECTOR_SIZE, key);
                    let values = match ty.id() {
                        pintaildb_common::types::LogicalTypeId::Double => {
                            Vector::from_fn::<f64>(ty.clone(), STANDARD_VECTOR_SIZE, |i| key(i) as f64)
                        }
                        _ => keys.clone(),
                    };
                    let chunk = DataChunk::from_columns(vec![keys, values], STANDARD_VECTOR_SIZE);
                    aggregate.sink_local(&mut local, 0, &chunk).unwrap();
                }
                let states: &Vec<AggregateSinkState> = local.downcast_ref().expect("aggregate local state");
                states[0].slots.is_some()
            })
        };
        let (few, many) = (Some(2_000_000), Some(200_000_000));
        for name in ["sum", "avg"] {
            assert!(!chosen(name, LogicalType::DOUBLE, few, 8));
            assert!(chosen(name, LogicalType::DOUBLE, many, 8));
            assert!(chosen(name, LogicalType::DOUBLE, None, 8));
            assert!(chosen(name, LogicalType::BIGINT, few, 8));
        }
    }

    #[test]
    fn rows_to_come_are_told_from_those_of_morsels_done() {
        let morsels = |left, done, done_rows| Morsels { left, done, done_rows };
        assert_eq!(morsels(40, 0, 0).rows_to_come(500, 8), None);
        // 1000 rows a morsel: 700 of this one, and a fourth of the 8000 of the others
        assert_eq!(morsels(8, 3, 3000).rows_to_come(3300, 4), Some(2700));
        assert_eq!(morsels(0, 3, 3000).rows_to_come(4500, 4), Some(0));
        assert_eq!(morsels(8, 3, 0).rows_to_come(0, 4), Some(0));
        // four threads at a morsel each, and those left; a row group each before one is done
        assert_eq!(morsels(8, 3, 3000).rows_in_all(3300, 4), 24_000);
        assert_eq!(
            morsels(1, 0, 0).rows_in_all(500, 2),
            3 * super::super::zone_map::ROW_GROUP_SIZE
        );
    }

    /// A number for each `seed`, in no order.
    fn random(seed: u64) -> u64 {
        let mixed = (seed ^ seed >> 31).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let mixed = (mixed ^ mixed >> 29).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed ^ mixed >> 32
    }

    /// Groups spread evenly let a thread expect as many of them whenever it asks; where new ones keep coming beside some that
    /// come often, as in logs, it expects more each time.
    #[test]
    fn groups_spread_evenly_are_steady() {
        const COUNT: usize = 2048;
        // groups and rows at each of the parts of a table of 64,000, as a thread notes them
        let samples = |key: &dyn Fn(u64) -> u64| {
            let (mut seen, mut samples) = (std::collections::HashSet::new(), Vec::new());
            for row in 0.. {
                seen.insert(key(row));
                if seen.len() == 64_000 >> (4 - samples.len()) {
                    samples.push((seen.len(), row as usize + 1));
                    if samples.len() == 5 {
                        return samples;
                    }
                }
            }
            unreachable!()
        };
        let steady = |samples: &[(usize, usize)], heavy: f64| -> Vec<bool> {
            let pairs = samples.windows(2);
            pairs
                .map(|pair| groups_are_steady(pair[0], pair[1], heavy, COUNT))
                .collect()
        };
        for groups in [100_000, 250_000, 1_000_000, 10_000_000, u64::MAX] {
            let even = samples(&|row| random(row) % groups);
            assert_eq!(steady(&even, 0.0), [true; 4], "{groups}: {even:?}");
        }
        // one group with 9 of 10 rows, and the others spread evenly
        let of_one = samples(&|row| {
            if random(row) % 10 < 9 {
                0
            } else {
                random(row + (1 << 40)) % 5_000_000
            }
        });
        assert_eq!(steady(&of_one, 0.9), [true; 4], "{of_one:?}");
        // half of the rows of 2000 groups, and each of the others in two rows one after the other
        let logs = samples(&|row| {
            if random(row).is_multiple_of(2) {
                random(row + (1 << 40)) % 2000
            } else {
                2000 + row / 4
            }
        });
        assert_eq!(steady(&logs, 0.0), [false; 4], "{logs:?}");
        // the smaller its number, the more rows a group has
        let skewed = samples(&|row| {
            ((random(row) >> 11) as f64 / (1u64 << 53) as f64)
                .powi(6)
                .mul_add(5e7, 0.0) as u64
        });
        assert!(!steady(&skewed, 0.0)[3], "{skewed:?}");
    }

    #[test]
    fn expected_groups_are_about_those_there_are() {
        for groups in [70_000.0f64, 1e6, 3e7] {
            for rows in [100_000.0f64, 1e6] {
                let seen = groups * (1.0 - (-rows / groups).exp());
                let expected = expected_groups(seen.round() as usize, rows as usize);
                assert!((expected / groups - 1.0).abs() < 0.05, "{groups} {rows}: {expected}");
            }
        }
        assert_eq!(expected_groups(1000, 1000), f64::INFINITY);
        for (groups, rows, some) in [(5e7, 5e6, 4.758e6), (1e6, 2e7, 1e6), (f64::INFINITY, 7e6, 7e6)] {
            let of_rows = groups_of_rows(groups, rows);
            assert!((of_rows / some - 1.0).abs() < 0.001, "{groups} {rows}: {of_rows}");
        }
    }

    /// Two threads that share tables, also where those close while rows come in, where a chunk has a key they can't
    /// have, or where the other thread spilled: every group comes out once, with the rows of both.
    #[test]
    fn threads_share_tables_until_they_cannot() {
        const GROUPS: i64 = 300_007;
        #[derive(Debug, PartialEq, Clone, Copy)]
        enum Case {
            Shared,
            Closed,
            TakenKey,
            Spilled,
            Few,
            /// the rows wait for the end, as no group came twice at first
            Later,
            LaterClosed,
            /// the rows wait as not many more are to come, or do not, as many are
            FewMorsels,
            ManyMorsels,
            /// few rows are to come, hardly any of the same group, so that each thread keeps its table
            OwnTables,
            /// some rows come twice at first and only new groups after them, which let a thread expect more each time
            Uneven,
            /// the same with more aggregates, for which the threads share tables
            UnevenWide,
        }
        for case in [
            Case::Shared,
            Case::Closed,
            Case::TakenKey,
            Case::Spilled,
            Case::Few,
            Case::Later,
            Case::LaterClosed,
            Case::FewMorsels,
            Case::ManyMorsels,
            Case::OwnTables,
            Case::Uneven,
            Case::UnevenWide,
        ] {
            let own = matches!(case, Case::OwnTables | Case::Uneven);
            let in_all = if case == Case::OwnTables { 10 * GROUPS } else { GROUPS };
            let types = vec![LogicalType::BIGINT, LogicalType::BIGINT];
            let column = |i: usize| BoundExpr::new(BoundExprKind::Reference(i), LogicalType::BIGINT);
            let count = crate::function::BuiltinFunctions::get()
                .aggregate("count_star")
                .and_then(|set| crate::function::binder::bind_aggregate_function(set, Vec::new(), None, false).ok())
                .expect("count(*) binds");
            let scan = PhysicalDummyScan { types: types.clone() };
            let counts = match case {
                Case::UnevenWide => vec![count; UNSTEADY_AGGREGATES + 1],
                _ => vec![count],
            };
            let output = vec![LogicalType::BIGINT; 1 + counts.len()];
            let aggregate = PhysicalAggregate::new(output, vec![column(0)], counts, &[], &[], vec![Box::new(scan)]);
            let mut sunk = 0;
            let mut sink = |local: &mut LocalSinkState, from: i64, chunks: i64| {
                for chunk in from..from + chunks {
                    let key = |i: usize| match case {
                        // (what a NULL has in a key)
                        Case::TakenKey if chunk % 50 == 49 && i == 0 => 0x93c4_67e3_7db0_c7a4u64 as i64,
                        // (a few rows of groups that came before, as there would be with many millions of them)
                        Case::OwnTables if chunk == 1 && i < 4 => (i as i64 * 7919) << 20,
                        // (the chunks before the first are of any groups)
                        _ if chunk < 0 => {
                            let row = chunk * STANDARD_VECTOR_SIZE as i64 + i as i64;
                            ((random(row as u64) % in_all as u64) as i64) << 20
                        }
                        _ => ((chunk * STANDARD_VECTOR_SIZE as i64 + i as i64) * 7919 % in_all) << 20,
                    };
                    let keys = Vector::from_fn::<i64>(LogicalType::BIGINT, STANDARD_VECTOR_SIZE, key);
                    let chunk = DataChunk::from_columns(vec![keys.clone(), keys], STANDARD_VECTOR_SIZE);
                    aggregate.sink_local(local, 0, &chunk).unwrap();
                    sunk += STANDARD_VECTOR_SIZE;
                }
            };
            fn state(local: &mut LocalSinkState) -> &mut AggregateSinkState {
                let states: &mut Vec<AggregateSinkState> = local.downcast_mut().expect("aggregate local state");
                &mut states[0]
            }
            let (mut first, mut other) = (aggregate.local_sink_state(), aggregate.local_sink_state());
            let left = match case {
                Case::OwnTables => Some(0),
                Case::FewMorsels => Some(2),
                Case::ManyMorsels => Some(1000),
                _ => None,
            };
            state(&mut first).morsels = left.map(|left| Morsels {
                left,
                done: 0,
                done_rows: 0,
            });
            // rows that repeat none of their groups say nothing of how many there are, so those of any groups come first
            let later = matches!(case, Case::Later | Case::LaterClosed);
            match case {
                Case::Uneven | Case::UnevenWide => sink(&mut first, 0, 8),
                _ if !later && !own => sink(&mut first, -40, 40),
                _ => {}
            }
            let later = later || case == Case::FewMorsels;
            sink(&mut first, 0, 200);
            let closed = matches!(case, Case::Closed | Case::LaterClosed);
            if !own {
                let (shared, _) = state(&mut first)
                    .shared
                    .as_ref()
                    .unwrap_or_else(|| panic!("{case:?}: no shared tables"));
                assert_eq!(shared.later(), later, "{case:?}");
                if closed {
                    shared.closed.store(true, Ordering::Relaxed);
                }
            }
            sink(&mut first, 200, 100);
            assert_eq!(state(&mut first).shared.is_some(), !closed && !own, "{case:?}");
            match case {
                Case::Few => sink(&mut other, 0, 3),
                Case::Spilled => {
                    sink(&mut other, 0, 3);
                    state(&mut other).full = true;
                    sink(&mut other, 0, 200);
                }
                _ => {
                    sink(&mut other, 100, 8);
                    sink(&mut other, 100, 200);
                }
            }
            if own {
                assert!(
                    state(&mut other).shared.is_none(),
                    "one thread shares tables, the other does not"
                );
            }
            aggregate.combine_local(first).unwrap();
            aggregate.combine_local(other).unwrap();
            aggregate.finalize().unwrap();
            let (mut groups, mut total) = (std::collections::HashSet::new(), 0);
            let mut source = aggregate.source_state();
            while let Some(chunk) = aggregate.get_data(&mut source).unwrap() {
                for row in 0..chunk.len() {
                    let value = |column: usize| chunk.column(column).get_value(row).as_i128().unwrap();
                    assert!(groups.insert(value(0)), "{case:?}: a group twice");
                    total += value(1);
                }
            }
            assert_eq!(total as usize, sunk, "{case:?}");
            assert!(own || groups.len() as i64 >= GROUPS - 1, "{case:?}: {}", groups.len());
        }
    }

    /// Groups of the shared tables go into pieces on the query's threads where a thread spilled: every group comes out
    /// once with the rows of both threads, for keys of one column and of two, with NULLs and texts; also where there is
    /// no memory for it, which leaves one thread at it. An interrupt ends it, and what it took of the limit goes back.
    #[test]
    fn shared_groups_are_split_on_threads() {
        const ROWS: i64 = 200 * STANDARD_VECTOR_SIZE as i64;
        #[derive(Debug, PartialEq, Clone, Copy)]
        enum Case {
            Room,
            NoRoom,
            Interrupted,
            /// few rows in the shared tables, which don't use the room that was taken for them
            Few,
            FewInterrupted,
        }
        // the group of a row; those before the first are of any groups, so that it is seen that groups come again
        let group = |row: i64| match row < 0 {
            true => (random(row as u64) % 300_007) as i64,
            false => row % 300_007,
        };
        let number = |row: i64| (group(row) * 7919 % 300_007) << 20;
        let keys_of: [(&str, Vec<LogicalType>); 3] = [
            ("one", vec![LogicalType::BIGINT]),
            ("two", vec![LogicalType::BIGINT, LogicalType::INTEGER]),
            ("text", vec![LogicalType::VARCHAR, LogicalType::BIGINT]),
        ];
        let run = |name: &str, key_types: &[LogicalType], threads: usize, case: Case| {
            let what = format!("{name}, {threads} threads, {case:?}");
            let column = |i: usize, ty: &LogicalType| BoundExpr::new(BoundExprKind::Reference(i), ty.clone());
            let bind = |name: &str, arguments: Vec<BoundExpr>| {
                crate::function::BuiltinFunctions::get()
                    .aggregate(name)
                    .and_then(|set| crate::function::binder::bind_aggregate_function(set, arguments, None, false).ok())
                    .expect("the aggregate binds")
            };
            let value = column(key_types.len(), &LogicalType::BIGINT);
            let aggregates = vec![
                bind("count_star", Vec::new()),
                bind("sum", vec![value.clone()]),
                bind("min", vec![value]),
            ];
            let mut input = key_types.to_vec();
            input.push(LogicalType::BIGINT);
            let mut output = key_types.to_vec();
            output.extend(aggregates.iter().map(|aggregate| aggregate.return_type.clone()));
            let groups = key_types.iter().enumerate().map(|(i, ty)| column(i, ty)).collect();
            let scan = PhysicalDummyScan { types: input };
            let aggregate = PhysicalAggregate::new(output, groups, aggregates, &[], &[], vec![Box::new(scan)]);
            // what a row has in a key: the number, a few values and NULL, or a text longer than what fits in its place
            let key = |ty: &LogicalType, row: i64| match ty.id() {
                pintaildb_common::types::LogicalTypeId::BigInt => Value::bigint(number(row)),
                pintaildb_common::types::LogicalTypeId::Integer if group(row) % 5 == 0 => Value::null(ty.clone()),
                pintaildb_common::types::LogicalTypeId::Integer => Value::integer((group(row) % 5) as i32),
                _ => Value::varchar(format!("the text of group {}", number(row))),
            };
            let mut expected: std::collections::HashMap<Vec<String>, (i128, i128, i128)> = Default::default();
            let mut sink = |local: &mut LocalSinkState, from: i64, rows: i64| {
                for first in (from..from + rows).step_by(STANDARD_VECTOR_SIZE) {
                    let mut columns: Vec<Vector> = Vec::new();
                    for ty in key_types {
                        let mut vector = Vector::new(ty.clone(), STANDARD_VECTOR_SIZE);
                        for i in 0..STANDARD_VECTOR_SIZE {
                            vector.set_value(i, &key(ty, first + i as i64)).unwrap();
                        }
                        columns.push(vector);
                    }
                    let value = |i: usize| (first + i as i64) % 1000 - 300;
                    columns.push(Vector::from_fn::<i64>(LogicalType::BIGINT, STANDARD_VECTOR_SIZE, value));
                    let chunk = DataChunk::from_columns(columns, STANDARD_VECTOR_SIZE);
                    for row in 0..STANDARD_VECTOR_SIZE {
                        let keys = key_types.iter().map(|ty| format!("{:?}", key(ty, first + row as i64)));
                        let value = i128::from(value(row));
                        let state = expected.entry(keys.collect()).or_insert((0, 0, value));
                        *state = (state.0 + 1, state.1 + value, state.2.min(value));
                    }
                    aggregate.sink_local(local, 0, &chunk).unwrap();
                }
            };
            fn state(local: &mut LocalSinkState) -> &mut AggregateSinkState {
                let states: &mut Vec<AggregateSinkState> = local.downcast_mut().expect("aggregate local state");
                &mut states[0]
            }
            let (mut first, mut other) = (aggregate.local_sink_state(), aggregate.local_sink_state());
            let any = 40 * STANDARD_VECTOR_SIZE as i64;
            sink(&mut first, -any, any);
            let few = matches!(case, Case::Few | Case::FewInterrupted);
            sink(&mut first, 0, if few { ROWS / 5 } else { ROWS });
            let shared = &state(&mut first).shared.as_ref().expect("it shares tables").0;
            let (reserved, bytes) = (*shared.reserved.lock(), shared.bytes.load(Ordering::Relaxed));
            assert!(!few || bytes < reserved, "{what}: {bytes} of {reserved}");
            sink(&mut other, 0, 3 * STANDARD_VECTOR_SIZE as i64);
            state(&mut other).full = true;
            sink(&mut other, ROWS / 2, ROWS);
            aggregate.combine_local(first).unwrap();
            aggregate.combine_local(other).unwrap();
            let spill = aggregate.spill.as_ref().expect("it can spill");
            let files = (0..AGGREGATE_PARTITIONS).filter(|&partition| spill.target.files.has_rows(partition));
            assert!(files.count() > 0, "{what}: rows went to files");
            let pool = Arc::clone(temporary::current().pool());
            let taken = match case {
                Case::NoRoom => {
                    // (the room the tables did not use would go back, and there would be some)
                    if let Some(shared) = &*aggregate.shared.lock() {
                        *shared.reserved.lock() = 0;
                    }
                    let mut taken = 0;
                    for step in [1 << 20, 1 << 10, 1] {
                        while pool.try_reserve(MemoryTag::OrderBy, step) {
                            taken += step;
                        }
                    }
                    taken
                }
                _ => 0,
            };
            assert_eq!(spill.memory.held(), spill.reserved.load(Ordering::Relaxed), "{what}");
            if matches!(case, Case::Interrupted | Case::FewInterrupted) {
                let past = Some(std::time::Instant::now() - std::time::Duration::from_secs(1));
                super::super::interrupt::with_deadline(past, || aggregate.finalize()).expect_err("interrupted");
                // only what the partitions took before is still taken, and that goes with the aggregate
                assert_eq!(spill.memory.held(), spill.reserved.load(Ordering::Relaxed), "{what}");
                drop(aggregate);
                assert_eq!(pool.used_by(MemoryTag::HashTable), 0, "{what}");
                return;
            }
            aggregate.finalize().unwrap();
            assert_eq!(spill.memory.held(), spill.reserved.load(Ordering::Relaxed), "{what}");
            pool.release(MemoryTag::OrderBy, taken);
            let (split, stopped) = (&spill.split.0, &spill.split.1);
            let groups = if few { 60_000 } else { 300_000 };
            assert!(split.load(Ordering::Relaxed) > groups, "{what}: groups split");
            match case {
                Case::NoRoom => assert_eq!(stopped.load(Ordering::Relaxed), threads - 1, "{what}"),
                _ => assert_eq!(stopped.load(Ordering::Relaxed), 0, "{what}"),
            }
            let mut source = aggregate.source_state();
            while let Some(chunk) = aggregate.get_data(&mut source).unwrap() {
                for row in 0..chunk.len() {
                    let keys = (0..key_types.len()).map(|column| format!("{:?}", chunk.column(column).get_value(row)));
                    let number = |i: usize| chunk.column(key_types.len() + i).get_value(row).as_i128().unwrap();
                    let keys: Vec<String> = keys.collect();
                    let state = expected.remove(&keys);
                    assert_eq!(state, Some((number(0), number(1), number(2))), "{what}: {keys:?}");
                }
            }
            assert!(expected.is_empty(), "{what}: {} groups missing", expected.len());
        };
        // (a case each on a thread of its own, as they take a while in a debug build)
        std::thread::scope(|scope| {
            for (name, types) in &keys_of {
                for (threads, case) in [
                    (4, Case::Room),
                    (1, Case::Room),
                    (4, Case::NoRoom),
                    (4, Case::Interrupted),
                    (4, Case::Few),
                    (4, Case::FewInterrupted),
                ] {
                    if *name != "two" && threads == 1 {
                        continue;
                    }
                    let run = &run;
                    scope.spawn(move || {
                        let directory = std::env::temp_dir();
                        let pool = crate::storage::buffer_pool::BufferPool::new(4 << 30);
                        let memory = temporary::QueryMemory::new(pool, Some(directory), None);
                        temporary::with_memory(memory, || {
                            temporary::with_threads(threads, || run(name, types, threads, case))
                        })
                    });
                }
            }
        });
    }

    /// One pass gives each row its slot and counts it; a chunk with a value outside the ranges has no slots, and
    /// counts none of its rows.
    #[test]
    fn slots_of_one_counts_the_rows_of_a_chunk_in_range() {
        let ranges = [PerfectHashGroup { min: -2, bits: 3 }];
        let mut rows = vec![0u64; 8];
        let values = [-2i16, 4, 0, 0, -1];
        let column = Vector::from_fn::<i16>(LogicalType::SMALLINT, values.len(), |i| values[i]);
        assert_eq!(
            slots_of_one(&ranges, &column, values.len(), &mut rows),
            Some(vec![1, 7, 3, 3, 2])
        );
        assert_eq!(rows, [0, 1, 1, 2, 0, 0, 0, 1]);
        for outside in [-3i16, 5, i16::MIN, i16::MAX] {
            let values = [0i16, outside, 4];
            let column = Vector::from_fn::<i16>(LogicalType::SMALLINT, values.len(), |i| values[i]);
            assert_eq!(slots_of_one(&ranges, &column, values.len(), &mut rows), None);
            assert_eq!(rows, [0, 1, 1, 2, 0, 0, 0, 1], "{outside}");
        }
    }

    /// The combinations of a chunk as bytes give the first row of each and the group of each row that going through
    /// the rows one by one gives, for few combinations and for all 32.
    #[test]
    fn few_codes_are_the_combinations_row_by_row() {
        for (left, right) in [(1, 1), (4, 3), (3, 3), (8, 4), (1, 32), (32, 1)] {
            for count in [0usize, 1, 7, 100, STANDARD_VECTOR_SIZE] {
                let a: Vec<u32> = (0..count as u32).map(|i| (i * 7 + i / 5) % left).collect();
                let b: Vec<u32> = (0..count as u32).map(|i| (i / 3) % right).collect();
                let codes: Vec<u32> = a.iter().zip(&b).map(|(a, b)| a * right + b).collect();
                let (a, b) = (SelectionVector::from_vec(a), SelectionVector::from_vec(b));
                let few = FewCodes::new(&[(&a, left as usize), (&b, right as usize)], count).unwrap();
                assert!(few.codes.iter().map(|&code| u32::from(code)).eq(codes.iter().copied()));
                let mut seen = std::collections::HashSet::new();
                let first: Vec<u32> = (0..count as u32)
                    .filter(|&row| seen.insert(codes[row as usize]))
                    .collect();
                assert_eq!(few.first_rows(), first);
                // any group up to the last a byte has
                let group_of: Vec<u8> = (0..32).map(|code| 255 - code * 5).collect();
                let expected: Vec<u8> = codes.iter().map(|&code| group_of[code as usize]).collect();
                assert_eq!(few.ids(&first, &group_of), expected);
            }
        }
    }

    #[test]
    fn marked_rows_make_the_same_chunks_as_listed_rows() {
        // of 5 vectors: all rows, every third, none, one, all but the last
        let keeps = |row: usize| match row / STANDARD_VECTOR_SIZE {
            0 => true,
            1 => row.is_multiple_of(3),
            2 => false,
            3 => row % STANDARD_VECTOR_SIZE == 77,
            _ => row % STANDARD_VECTOR_SIZE != STANDARD_VECTOR_SIZE - 1,
        };
        for rows in [5 * STANDARD_VECTOR_SIZE, 4 * STANDARD_VECTOR_SIZE + 70, 65, 0] {
            for keeps in [&keeps as &dyn Fn(usize) -> bool, &|row| row.is_multiple_of(5), &|_| {
                false
            }] {
                let mut marks = vec![0u64; rows.div_ceil(64)];
                let kept: Vec<u32> = (0..rows).filter(|&row| keeps(row)).map(|row| row as u32).collect();
                kept.iter().for_each(|&row| marks[row as usize / 64] |= 1 << (row % 64));
                assert_eq!(rows_of(&marks), kept);
                let marked = Marked {
                    marks,
                    count: kept.len(),
                    conjuncts: 1,
                };
                let listed: Vec<usize> = output_chunks(&kept, true, STANDARD_VECTOR_SIZE)
                    .iter()
                    .map(|chunk| chunk.len())
                    .collect();
                assert_eq!(marked.chunk_lengths().collect::<Vec<_>>(), listed);
            }
        }
    }

    #[test]
    fn output_chunks_are_whole_vectors_of_kept_rows() {
        const V: u32 = STANDARD_VECTOR_SIZE as u32;
        // every row of two vectors, then a few of each of the next three, then all of a sixth but its first row
        let mut selection: Vec<u32> = (0..2 * V).collect();
        selection.extend([2 * V + 5, 3 * V + 1, 3 * V + 7, 4 * V]);
        selection.extend(5 * V + 1..6 * V);
        let chunks = output_chunks(&selection, true, STANDARD_VECTOR_SIZE);
        let full = 2 * STANDARD_VECTOR_SIZE;
        assert_eq!(
            chunks,
            vec![
                0..STANDARD_VECTOR_SIZE,
                STANDARD_VECTOR_SIZE..full,
                full..full + 4,
                full + 4..selection.len()
            ]
        );
        // each chunk is the rows of whole vectors: none has rows of the vector another has
        for pair in chunks.windows(2) {
            assert_ne!(
                selection[pair[0].end - 1] / V,
                selection[pair[1].start] / V,
                "a vector split between chunks"
            );
        }
        // a vector's worth of rows at most, and all the rows once
        assert!(chunks.iter().all(|chunk| chunk.len() <= STANDARD_VECTOR_SIZE));
        assert_eq!(chunks.iter().map(|chunk| chunk.len()).sum::<usize>(), selection.len());
        // with 3 rows being enough no vector is added to one that has them, but one is to the vector of a single row
        assert_eq!(
            output_chunks(&selection, true, 3),
            [
                0..STANDARD_VECTOR_SIZE,
                STANDARD_VECTOR_SIZE..full,
                full..full + 3,
                full + 3..selection.len()
            ]
        );
        // otherwise a vector's worth of rows each, wherever their vectors start
        let by_rows = output_chunks(&selection, false, STANDARD_VECTOR_SIZE);
        assert_eq!(by_rows.len(), selection.len().div_ceil(STANDARD_VECTOR_SIZE));
        assert!(
            by_rows[..by_rows.len() - 1]
                .iter()
                .all(|chunk| chunk.len() == STANDARD_VECTOR_SIZE)
        );
        assert!(output_chunks(&[], true, STANDARD_VECTOR_SIZE).is_empty());
    }
}
