// Ported from cpp-baseline/src/planner/operator/*.cpp and cpp-baseline/src/planner/logical_operator.cpp
// @ rust-port-baseline
//
//! Logical operators (`LogicalOperator` and its subclasses), as an enum. Each operator knows
//! its output types and the column bindings its parents refer to.

use super::expression::{BoundAggregate, BoundExpr, BoundExprKind, BoundWindow, ColumnBinding};
use crate::catalog::{
    ColumnDefinition, GeneratedColumn, OnCreateConflict, SchemaCatalogEntry, TableCatalogEntry, TableConstraint,
    UsedType,
};
use parking_lot::Mutex;
use pintaildb_common::column_data::ColumnDataCollection;
use pintaildb_common::sort_key::OrderModifiers;
use pintaildb_common::types::LogicalType;
use pintaildb_common::value::Value;
use pintaildb_parser::ast::{ComparisonOp, JoinType, MergeActionType, MergeCondition, SampleOptions};
use std::collections::BTreeSet;
use std::sync::Arc;

/// The `column_ids` entry of a scan for the `rowid` pseudo-column (`COLUMN_IDENTIFIER_ROW_ID`).
pub const COLUMN_IDENTIFIER_ROW_ID: usize = usize::MAX;
/// The `column_ids` entry of a scan for the `row_number` virtual column
/// (`COLUMN_IDENTIFIER_ROW_NUMBER`): the place of a row among the rows of the table, from 1.
pub const COLUMN_IDENTIFIER_ROW_NUMBER: usize = usize::MAX - 1;

/// A field of a STRUCT or VARIANT column that a scan outputs in place of the column, cast or not.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PushedExtract {
    /// the names along the path, as `column.a.b` shows it
    pub names: Vec<String>,
    /// what gives it from the column, which is `Reference(0)` in it
    pub expression: crate::planner::expression::BoundExpr,
    /// of a field of a VARIANT by keys, those keys and what gives it from the field (at `Reference(0)`): the
    /// cast, if any, which a scan that reads the field from the typed part applies
    pub variant_path: Option<(Vec<String>, crate::planner::expression::BoundExpr)>,
}

/// The range of a group of a perfect hash aggregate (`group_minima` and `required_bits` of
/// `PhysicalPerfectHashAggregate`): its smallest value, and the bits of a value's offset from it,
/// where 0 is NULL and the smallest value is 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PerfectHashGroup {
    pub min: i128,
    pub bits: u32,
}

/// The ranges of the groups of an aggregate of integers, from their statistics.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct GroupRanges {
    pub groups: Vec<PerfectHashGroup>,
    /// whether they are small enough for a perfect hash aggregate (`perfect_ht_threshold`); a larger range, of one
    /// group column, is for a hash aggregate whose threads may find that its values are most of the range
    pub perfect: bool,
    /// the most rows the aggregate can get, if that is known
    pub most_rows: Option<u64>,
}

/// The most bits of the range of a group column that a hash aggregate may keep a state for every value of.
const DENSE_GROUP_BITS: u64 = 22;

impl GroupRanges {
    /// The ranges `groups`, when they are of use: with at most `perfect_ht_threshold` bits, or of one column.
    pub fn new(groups: Vec<PerfectHashGroup>, perfect_ht_threshold: u64, most_rows: Option<u64>) -> Option<Self> {
        let bits: u64 = groups.iter().map(|group| u64::from(group.bits)).sum();
        let perfect = bits <= perfect_ht_threshold;
        (perfect || (groups.len() == 1 && bits <= DENSE_GROUP_BITS)).then_some(Self {
            groups,
            perfect,
            most_rows,
        })
    }
}

/// A LIMIT or OFFSET that failed to evaluate when the plan was bound: the error, which a row that reaches the limit
/// raises, and the LIMIT and OFFSET as they were written, which SQL export spells again (`BoundLimitNode` of an
/// expression).
#[derive(Debug, Clone)]
pub struct LimitFailure {
    pub error: pintaildb_common::Error,
    pub limit: Option<pintaildb_parser::ast::Expr>,
    pub offset: Option<pintaildb_parser::ast::Expr>,
}

/// How a [`LogicalOperatorKind::Exchange`] places its rows.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ExchangePartitioning {
    /// by the hash of these columns of its child (positions: exchanges are placed after the column bindings are
    /// resolved): rows with equal keys go to one partition
    Hash(Vec<usize>),
    /// in turn, whatever they hold
    RoundRobin,
    /// all into one, for what needs them together
    Gather,
    /// every row into every partition: the build side of a broadcast join
    Broadcast,
}

/// A placeholder exchange (Ballista's `UnresolvedShuffleExec`, `docs/DISTRIBUTED.md` §4.4): where a fragment reads
/// one partition of an exchange that other fragments write, bound to the exchange when the fragments are made.
#[derive(Clone)]
pub struct ExchangeSource {
    /// which exchange of the fragments, and which of its partitions
    pub exchange: u32,
    pub partition: usize,
    /// the columns of the rows, as the exchange's child had them
    pub types: Vec<LogicalType>,
    pub bindings: Vec<ColumnBinding>,
    /// where the exchange is, which only execution reads: in one process, the transport of the fragments
    pub location: Arc<dyn std::any::Any + Send + Sync>,
}

impl std::fmt::Debug for ExchangeSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ExchangeSource")
            .field("exchange", &self.exchange)
            .field("partition", &self.partition)
            .field("types", &self.types)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum LogicalOperatorKind {
    /// `LogicalGet` of a table: scans `column_ids` (indexes into the table's columns).
    Get {
        #[serde(with = "crate::planner::fragment::table")]
        table: Arc<TableCatalogEntry>,
        table_index: usize,
        column_ids: Vec<usize>,
        /// conditions on `column_ids`, each on one column, that rows must meet (`TableFilterSet`)
        filters: Vec<BoundExpr>,
        /// `multi_column_filters`: conditions on several of `column_ids`, copies of filters that stay above the
        /// scan, which only tell it which row groups it need not read
        zone_filters: Vec<BoundExpr>,
        /// `OptionalFilter`s: conditions on one column each that, like `zone_filters`, only skip row
        /// groups, as the rows are filtered elsewhere (the scan late materialization adds)
        optional_filters: Vec<BoundExpr>,
        /// `projection_ids`: the positions in `column_ids` that it outputs, without one all of them.
        /// A column keeps its binding either way.
        projection: Option<Vec<usize>>,
        /// `is_index_scan`: the rows that an ART found, by position, which is all that gets read.
        /// The filters still run on them.
        index_rows: Option<Arc<Vec<usize>>>,
        /// `extra_info.sample_options`: a SYSTEM sample the scan takes (`SamplingPushdown`)
        sample: Option<TableSample>,
        /// Per position of `column_ids` (or empty for none), a field of the column that the scan outputs in
        /// its place (`ColumnIndex::IsPushdownExtract`).
        extracts: Vec<Option<Arc<PushedExtract>>>,
    },
    /// The `range` and `generate_series` table functions: `count` integers from `start`.
    Range {
        table_index: usize,
        /// `generate_series` rather than `range` (`LogicalGet::GetName`)
        generate_series: bool,
        start: i128,
        increment: i128,
        count: u64,
    },
    /// The `read_csv` table function.
    CsvScan {
        table_index: usize,
        scan: Arc<crate::execution::csv::CsvScanData>,
    },
    /// The `read_json` table function.
    JsonScan {
        table_index: usize,
        scan: Arc<crate::execution::json_scan::JsonScanData>,
    },
    /// The `read_parquet` table function.
    ParquetScan {
        table_index: usize,
        scan: Arc<crate::execution::parquet::ParquetScanData>,
    },
    /// `LogicalCopyToFile` with FORMAT PARQUET.
    #[serde(skip_serializing)]
    CopyToParquet {
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        path: String,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        names: Vec<String>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        options: crate::execution::parquet::ParquetWriteOptions,
    },
    /// `LogicalCopyToFile` with a copy function a client registered: its child's rows go to the function's sink.
    #[serde(skip_serializing)]
    UserCopyTo {
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        names: Vec<String>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        copy: crate::function::udf::UserCopyTo,
    },
    /// `LogicalCopyToFile`: writes the rows of its child to a CSV file.
    #[serde(skip_serializing)]
    CopyToFile {
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        path: String,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        names: Vec<String>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        options: crate::execution::csv::CsvWriteOptions,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        compression: crate::execution::file_system::Compression,
    },
    /// `LogicalEmptyResult`: no rows, with the columns of the plan it replaced.
    EmptyResult {
        types: Vec<LogicalType>,
        bindings: Vec<ColumnBinding>,
    },
    /// `LogicalDummyScan`: a single row with no columns, for a SELECT without FROM.
    DummyScan { table_index: usize },
    /// `LogicalColumnDataGet`: rows that are there already, as chunks whose vectors keep their
    /// kind (constant, dictionary, sequence).
    ChunkGet {
        table_index: usize,
        types: Vec<LogicalType>,
        chunks: Arc<Vec<pintaildb_common::vector::DataChunk>>,
    },
    /// `LogicalGet` of a table function the client registered ([`crate::function::udf`]): what its bind gave, scanned
    /// when the plan runs.
    #[serde(skip_serializing)]
    UserTableScan {
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        table_index: usize,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        types: Vec<LogicalType>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        scan: crate::function::udf::UserTableScan,
    },
    /// `LogicalExpressionGet`: rows of expressions (VALUES), evaluated once per row.
    ExpressionGet {
        table_index: usize,
        types: Vec<LogicalType>,
        expressions: Rows,
        /// the table function whose rows these are, computed while binding (`pintaildb_types()`), which
        /// EXPLAIN names the scan after as C++'s `PhysicalTableScan` does
        function: Option<String>,
        /// the rows can differ between runs of the plan (`FunctionStability::VOLATILE` of the table function):
        /// `pragma_table_info` of a view, which is bound again when it runs
        volatile: bool,
        /// rows computed while binding, as SHOW and DESCRIBE give them, which C++ plans as a
        /// `LogicalColumnDataGet` of their collection rather than as VALUES
        materialized: bool,
        /// the rows are those of `pintaildb_tables()`, `pintaildb_views()` or `pintaildb_columns()`, which take filters on
        /// the names and oids of what they list (`SystemCatalogScanner`)
        catalog_scan: Option<Box<CatalogScan>>,
        /// the table function call the rows were computed from while binding, with its named arguments, which SQL
        /// export spells in their place (`LogicalGet::ToSQL` of the function C++ scans)
        call: Option<Box<TableFunctionCall>>,
        /// the rows before `RemoveUnusedColumns` dropped the columns nothing reads, which a serialized plan writes
        /// whole with the ids of the columns kept (`LogicalColumnDataGet::column_ids`)
        pruned: Option<Box<PrunedRows>>,
    },
    /// `LogicalFilter`: keeps the rows for which all expressions are true.
    Filter { expressions: Vec<BoundExpr> },
    /// `LogicalWindow`: the columns of the child and those of the `windows`.
    Window {
        table_index: usize,
        windows: Vec<BoundWindow>,
    },
    /// MATCH_RECOGNIZE over its child, whose expressions the operator holds already resolved.
    #[serde(skip_serializing)]
    MatchRecognize {
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        table_index: usize,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        data: Arc<crate::execution::match_recognize::MatchRecognizeData>,
    },
    /// `LogicalAggregate`: one row per distinct `groups`, with the `aggregates` of its rows. With
    /// `grouping_sets` there is such a set of rows per set, where the groups outside of the set
    /// are NULL; without any, all groups form the one set. The `grouping_functions` are the
    /// GROUPING calls, as the groups each one reports on.
    Aggregate {
        group_index: usize,
        aggregate_index: usize,
        groupings_index: usize,
        groups: Vec<BoundExpr>,
        aggregates: Vec<BoundAggregate>,
        grouping_sets: Vec<BTreeSet<usize>>,
        grouping_functions: Vec<Vec<usize>>,
        /// `CanUsePerfectHashAggregate`, which the statistics tell: the groups are integers of so
        /// small a range that a value's offset from the minimum can index the groups' table; the
        /// range of each group (`group_stats`)
        perfect_hash: Option<GroupRanges>,
        /// `CapGroupedAggregateCardinalityByKeyDomain`, which the statistics tell: at most how many
        /// combinations of groups there are, from the ranges and types of the groups
        domain_cap: Option<u64>,
    },
    /// `LogicalOrder`: sorts by the expressions, in order.
    Order { orders: Vec<BoundOrderByNode> },
    /// `LogicalTopN`: the rows `offset..offset + limit` of what `orders` sorts.
    TopN {
        orders: Vec<BoundOrderByNode>,
        limit: u64,
        offset: u64,
        /// `LogicalTopN::dynamic_filter`: the filter of its boundary it gave the scans below
        #[serde(with = "crate::planner::fragment::none")]
        dynamic: Option<Arc<crate::execution::join_filter::TopNFilter>>,
    },
    /// `LogicalLimit` with constant values: skips `offset` rows, then keeps `limit` rows (all
    /// of them with `None`).
    /// `failure`: a LIMIT or OFFSET that failed to fold, which is the error once a row reaches it
    /// (`BindLimitValue`, evaluated at runtime).
    Limit {
        limit: Option<u64>,
        offset: u64,
        #[serde(with = "crate::planner::fragment::none")]
        failure: Option<Box<LimitFailure>>,
    },
    /// `LogicalLimit` with a percentage of the rows.
    LimitPercent { percent: f64, offset: u64 },
    /// `LogicalSample`: a random part of the child's rows.
    Sample { options: SampleOptions },
    /// `LogicalDistinct`: one row per distinct `targets`, the first one with DISTINCT ON (`on`), in the order of
    /// `orders` where there are any (`order_by`, the ORDER BY of the statement).
    Distinct {
        targets: Vec<BoundExpr>,
        on: bool,
        orders: Vec<BoundOrderByNode>,
    },
    /// `LogicalSecureView`: the plan of a SECURE VIEW, which it passes on. The optimizer pushes
    /// nothing into it, so that no expression of the query sees the rows the view hides.
    SecureView {
        view_name: String,
        /// `LogicalSecureView::pushed_filters`: the filters pushed into the view, as text, which the boundary shows
        /// in place of the operators inside it
        pushed_filters: Vec<String>,
        /// `propagate_statistics`: the view emits every row it reads, so the statistics of its columns may leave it
        propagate_statistics: bool,
        /// the estimate of its rows, frozen before filters were pushed into it
        estimate: Option<u64>,
    },
    /// `LogicalPivot`: the groups of its child, then a column for each pivot value and aggregate, which the lists of
    /// the child's aggregates fill where its list of pivot keys has that value, and the aggregate of no rows elsewhere.
    Pivot {
        table_index: usize,
        /// `BoundPivotInfo::group_count`
        group_count: usize,
        /// `BoundPivotInfo::pivot_values`: the key of each pivot column, a value and aggregate at a time
        pivot_values: Vec<String>,
        /// `BoundPivotInfo::aggregates`: the aggregates of the child's first stage, one per aggregate of the PIVOT
        aggregates: Vec<BoundAggregate>,
        /// `BoundPivotInfo::types`: the groups, then the pivot columns
        types: Vec<LogicalType>,
    },
    /// `LogicalUnnest`: a row per element of the lists of `expressions`, next to the child's
    /// columns. A list that runs out gives NULL.
    Unnest {
        table_index: usize,
        expressions: Vec<BoundExpr>,
    },
    /// `LogicalSetOperation` for UNION: the rows of all children.
    Union {
        table_index: usize,
        types: Vec<LogicalType>,
    },
    /// `LogicalSetOperation` for EXCEPT and INTERSECT of the first child with the second. With
    /// `all` they work on bags; without, on the rows of the first child (DISTINCT goes on top).
    ExceptIntersect {
        table_index: usize,
        types: Vec<LogicalType>,
        except: bool,
        all: bool,
        /// what rows are matched by, as expressions of the columns of a row by position: their
        /// collated values (the join conditions of `PlanSetOperation`); empty to match whole rows
        keys: Vec<BoundExpr>,
    },
    /// `LogicalRecursiveCTE`: the rows of its child, then those of `recursive`, run over and over
    /// on the rows of the last round in `working`, until a round adds nothing.
    RecursiveCte {
        /// the name of the CTE, for `EXPLAIN`
        name: String,
        table_index: usize,
        types: Vec<LogicalType>,
        union_all: bool,
        #[serde(with = "crate::planner::fragment::shared_rows")]
        working: Arc<Mutex<ColumnDataCollection>>,
        /// what `recurring.name` reads: all rows so far
        #[serde(with = "crate::planner::fragment::shared_rows")]
        recurring: Arc<Mutex<ColumnDataCollection>>,
        /// USING KEY: the key columns and the aggregates of the others; empty without one
        key: CteKey,
        recursive: Box<LogicalOperator>,
        /// `recursive` before its column bindings were resolved, for `EXPLAIN (SQL)`
        unresolved: Box<LogicalOperator>,
    },
    /// `LogicalCTERef` of a recursive CTE, inside of its recursive part: the rows of the last round.
    WorkingTable {
        table_index: usize,
        types: Vec<LogicalType>,
        #[serde(with = "crate::planner::fragment::shared_rows")]
        working: Arc<Mutex<ColumnDataCollection>>,
    },
    /// `LogicalMaterializedCTE`: runs `children[0]` once, into `data`, and is then `children[1]`,
    /// whose `CteRef`s of `table_index` read those rows.
    MaterializedCte {
        name: String,
        table_index: usize,
        #[serde(with = "crate::planner::fragment::shared_rows")]
        data: Arc<Mutex<ColumnDataCollection>>,
        /// `CTE_MATERIALIZE_ALWAYS`: `CTEInlining` must leave it
        always: bool,
        /// `CTE_MATERIALIZE_NEVER` (`NOT MATERIALIZED`): `CTEInlining` inlines it, copying the
        /// definition, wherever it can. Neither flag is `CTE_MATERIALIZE_DEFAULT`.
        never: bool,
    },
    /// `LogicalCTERef` of a materialized CTE: the rows of the CTE `cte_index`, from its `data`.
    CteRef {
        table_index: usize,
        cte_index: usize,
        types: Vec<LogicalType>,
        names: Vec<String>,
        #[serde(with = "crate::planner::fragment::shared_rows")]
        data: Arc<Mutex<ColumnDataCollection>>,
    },
    /// `LogicalDelimGet`: the distinct values of the correlated columns of a `DelimJoin` around it.
    DelimGet {
        table_index: usize,
        types: Vec<LogicalType>,
        #[serde(with = "crate::planner::fragment::shared_rows")]
        delim: Arc<Mutex<ColumnDataCollection>>,
    },
    /// `LogicalComparisonJoin` of type DELIM_JOIN: a flattened subquery. The left side is gathered,
    /// the distinct values of the left sides of `conditions` go into `delim`, and then the right
    /// side runs, which reads them through `DelimGet`. All left rows stay, in their order, each
    /// with either the one right row it matches (SINGLE) or a BOOLEAN (MARK, in `mark_index`) for
    /// whether `predicate` holds for its right rows.
    DelimJoin {
        join_type: JoinType,
        conditions: Vec<JoinCondition>,
        predicate: Option<BoundExpr>,
        #[serde(with = "crate::planner::fragment::shared_rows")]
        delim: Arc<Mutex<ColumnDataCollection>>,
        mark_index: Option<usize>,
        /// `scalar_subquery_error_on_multiple_rows`
        error_on_multiple_rows: bool,
    },
    /// A join whose right side reads columns of its left side: `right` runs for each combination
    /// of values of `correlated`, as constants for the columns `bindings`. The C++ baseline flattens these,
    /// which `planner::subquery` does not do yet.
    LateralJoin {
        join_type: JoinType,
        right: Box<LogicalOperator>,
        bindings: Vec<ColumnBinding>,
        /// reads the left child
        correlated: Vec<BoundExpr>,
        /// reads both sides
        predicate: Option<BoundExpr>,
    },
    /// The columns `keep` of its child, under the bindings they have there, so that an operator that
    /// keeps rows does not copy what nothing reads. C++ has projection maps in those operators.
    ColumnSelect { keep: Vec<ColumnBinding> },
    /// `LogicalProjection`.
    Projection {
        table_index: usize,
        expressions: Vec<BoundExpr>,
    },
    /// `LogicalCrossProduct`: every pair of rows of its two children.
    CrossProduct,
    /// An exchange the distributed planner placed (`docs/DISTRIBUTED.md` §4, `optimizer/distribute.rs`): its child's
    /// rows, split into `partitions` by `partitioning`, or gathered into one. Its rows and columns are its child's. The
    /// operators between a split and the gather above it run once for each partition (`execution/exchange/plan.rs`).
    /// With a `source`, it is a placeholder for one partition of the exchange, which has no child.
    Exchange {
        partitioning: ExchangePartitioning,
        partitions: usize,
        /// a fragment holds only placeholders: an exchange that is not cut is not written
        #[serde(with = "crate::planner::fragment::placeholder")]
        source: Option<ExchangeSource>,
    },
    /// The share of its child's rows, a scan's, that partition `partition` of `partitions` reads: the distributed
    /// planner (`optimizer/distribute.rs`) splits a scan into its units (row groups, morsels), and each copy of the
    /// region above it reads every `partitions`-th of them. Its rows and columns are its child's.
    ScanSplit { partition: usize, partitions: usize },
    /// `LogicalComparisonJoin` and `LogicalAnyJoin`: the pairs of rows of its two children with
    /// equal `conditions` for which `predicate`, which sees both sides, holds.
    Join {
        join_type: JoinType,
        conditions: Vec<JoinCondition>,
        predicate: Option<BoundExpr>,
        /// the operator its comparisons make, which the end of the optimizer picks
        algorithm: JoinAlgorithm,
        /// of a SINGLE join, `scalar_subquery_error_on_multiple_rows`: a left row with more than one match fails
        error_on_multiple_rows: bool,
    },
    /// `LogicalAsOfJoin`: for each left row, the closest right row with `left op right` among those
    /// with equal `conditions` that `predicate` lets through.
    AsOfJoin {
        join_type: JoinType,
        conditions: Vec<JoinCondition>,
        left: BoundExpr,
        op: ComparisonOp,
        right: BoundExpr,
        predicate: Option<BoundExpr>,
    },
    /// `LogicalPositionalJoin`: the rows of its children side by side.
    PositionalJoin,
    /// A MARK join: the left rows with a BOOLEAN for whether `predicate` finds a right row. With
    /// `conditions` it is whether a right row equals the left one, which is NULL where no right
    /// row does but there are right rows and a key of the comparison is NULL.
    MarkJoin {
        table_index: usize,
        conditions: Vec<JoinCondition>,
        predicate: Option<BoundExpr>,
    },
    /// `LogicalInsert`: appends its child's rows to `table`. `column_index_map[i]` is the child
    /// column that fills table column `i`, or `None` for the column's default (NULL).
    #[serde(skip_serializing)]
    Insert {
        #[serde(with = "crate::planner::fragment::table")]
        table: Arc<TableCatalogEntry>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        column_index_map: Vec<Option<usize>>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        table_index: usize,
        /// Return the rows instead of their count.
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        returning: bool,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        on_conflict: Option<Box<OnConflict>>,
    },
    /// `LogicalDelete`: removes the rows whose ids `row_id` reads from the child. Returns their count, or with
    /// `returning` the rows.
    #[serde(skip_serializing)]
    Delete {
        #[serde(with = "crate::planner::fragment::table")]
        table: Arc<TableCatalogEntry>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        table_index: usize,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        returning: bool,
        /// `LogicalDelete::expressions`: the reference to the row id among the child's columns
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        row_id: Box<BoundExpr>,
    },
    /// `LogicalUpdate`: the child's columns are the new values of `columns`, and then the row id.
    #[serde(skip_serializing)]
    Update {
        #[serde(with = "crate::planner::fragment::table")]
        table: Arc<TableCatalogEntry>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        table_index: usize,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        columns: Vec<usize>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        returning: bool,
    },
    /// `LogicalMergeInto`: its child is the join of the source and the target.
    #[serde(skip_serializing)]
    MergeInto {
        #[serde(with = "crate::planner::fragment::table")]
        table: Arc<TableCatalogEntry>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        table_index: usize,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        actions: Vec<(MergeCondition, Vec<BoundMergeAction>)>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        row_id: BoundExpr,
        /// NULL in a row without a source row; only with WHEN NOT MATCHED BY SOURCE
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        marker: Option<BoundExpr>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        returning: bool,
    },
    /// `LogicalCreateTable` with a query: creates the table with the child's rows.
    #[serde(skip_serializing)]
    CreateTableAs {
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        schema: Arc<SchemaCatalogEntry>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        name: String,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        columns: Vec<ColumnDefinition>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        on_conflict: OnCreateConflict,
    },
    /// `LogicalCreateTable`.
    #[serde(skip_serializing)]
    CreateTable {
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        schema: Arc<SchemaCatalogEntry>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        name: String,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        columns: Vec<ColumnDefinition>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        generated: Vec<GeneratedColumn>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        constraints: Vec<TableConstraint>,
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        on_conflict: OnCreateConflict,
        /// the user types its columns name, which it depends on, by column
        #[serde(deserialize_with = "crate::planner::fragment::never")]
        type_dependencies: Vec<(String, UsedType)>,
    },
}

/// The physical operator of a join (`PlanComparisonJoin`): a hash join with equalities among its
/// conditions, a blockwise nested loop join without conditions, and for comparisons the others.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum JoinAlgorithm {
    /// `PhysicalHashJoin`, or `PhysicalBlockwiseNLJoin` without conditions it can use
    #[default]
    Hash,
    /// `PhysicalNestedLoopJoin`
    NestedLoop,
    /// `PhysicalPiecewiseMergeJoin`
    PiecewiseMerge,
    /// `PhysicalIEJoin`
    IeJoin,
}

/// The USING KEY of a recursive CTE (`LogicalRecursiveCTE::key_targets` and `payload_aggregates`).
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CteKey {
    /// the key columns, by position, in the order USING KEY names them
    pub keys: Vec<usize>,
    /// every other column, in order, and the aggregate that gives it from the rows of the CTE; its
    /// children read those rows by position ([`BoundExprKind::Reference`])
    pub payload: Vec<(usize, BoundAggregate)>,
    /// the types of the rows of the anchor and the recursive part (`internal_types`); the CTE's own
    /// types are the results of the aggregates
    pub internal_types: Vec<LogicalType>,
    /// per key column, the collation its rows group by, over the rows of the CTE
    /// (`key_normalizers`); a group's value is that of its first row
    pub key_normalizers: Vec<Option<BoundExpr>>,
    /// per aggregate, the collation its finalized values compare by, over `Reference(0)`
    /// (`payload_comparisons`)
    pub payload_comparisons: Vec<Option<BoundExpr>>,
    /// the recursive part reads neither the CTE nor `recurring`: its rows are aggregated with the
    /// anchor's once (`LogicalSetOperation` under a `LogicalAggregate`)
    pub once: bool,
}

impl CteKey {
    /// Whether the CTE has no USING KEY.
    pub fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// `BoundMergeIntoAction`.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BoundMergeAction {
    pub action_type: MergeActionType,
    pub condition: Option<BoundExpr>,
    /// The condition for error messages.
    pub text: String,
    /// UPDATE: the columns that `expressions` set.
    pub columns: Vec<usize>,
    /// UPDATE: the values; INSERT: every stored column; ERROR: the message.
    pub expressions: Vec<BoundExpr>,
}

/// What an INSERT does about conflicts on keys (`OnConflictInfo`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct OnConflict {
    /// DO UPDATE; otherwise DO NOTHING.
    pub do_update: bool,
    /// The columns of the UNIQUEs and PRIMARY KEYs it catches. The rest raise their errors.
    pub targets: Vec<Vec<usize>>,
    pub set_columns: Vec<usize>,
    /// These and the condition read the columns of the table, then those of `excluded`.
    pub set_expressions: Vec<BoundExpr>,
    pub condition: Option<BoundExpr>,
    /// per target, if one of its columns has a collation, the key of a row of the table as the join of
    /// `GenerateMergeInto` compares it: its columns, collated
    pub collated_keys: Vec<Option<Vec<BoundExpr>>>,
    /// where the rows that DO UPDATE changes go, for the triggers that read them
    #[serde(with = "crate::planner::fragment::none")]
    pub updated_rows: Option<std::sync::Arc<crate::planner::trigger_scope::UpdatedRows>>,
}

/// A comparison between the two sides of a join (`JoinCondition`): `left comparison right`.
/// The optimizer only sees equalities; the comparisons of `predicate` that are conditions in C++
/// join them at the end of it ([`crate::optimizer::range_joins`]).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct JoinCondition {
    /// reads the left child
    pub left: BoundExpr,
    /// reads the right child
    pub right: BoundExpr,
    /// `=`, or `IS NOT DISTINCT FROM`, where NULLs are equal; past the optimizer also the others
    pub comparison: ComparisonOp,
    /// what the join tells a scan below its left side of its keys on the right
    #[serde(with = "crate::planner::fragment::none")]
    pub filter: Option<std::sync::Arc<crate::execution::join_filter::JoinFilter>>,
    /// of an inequality, the bound of the right side's keys the join gives that scan (`CreateDynamicMinMaxFilters`)
    #[serde(with = "crate::planner::fragment::none")]
    pub bound: Option<std::sync::Arc<crate::execution::join_filter::TopNFilter>>,
}

impl JoinCondition {
    /// `IS NOT DISTINCT FROM`: NULLs are equal.
    pub fn null_safe(&self) -> bool {
        self.comparison == ComparisonOp::NotDistinctFrom
    }
    /// `=` or `IS NOT DISTINCT FROM`: a key of a hash join.
    pub fn is_equality(&self) -> bool {
        matches!(self.comparison, ComparisonOp::Equal | ComparisonOp::NotDistinctFrom)
    }
    /// The comparison of the condition for its sides, `IS NOT DISTINCT FROM` if `null_safe`.
    pub fn equality(null_safe: bool) -> ComparisonOp {
        if null_safe {
            ComparisonOp::NotDistinctFrom
        } else {
            ComparisonOp::Equal
        }
    }
}

/// A SYSTEM sample of a table scan: whole vectors at `sample_size` percent, or about as many rows
/// as asked for, at `rate` of them (`SampleOptions` with its `sample_rate`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct TableSample {
    pub options: SampleOptions,
    pub rate: f64,
}

/// An ORDER BY term with its resolved order and NULL order (`BoundOrderByNode`).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct BoundOrderByNode {
    pub modifiers: OrderModifiers,
    pub expr: BoundExpr,
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct LogicalOperator {
    pub kind: LogicalOperatorKind,
    pub children: Vec<LogicalOperator>,
    /// the rows the optimizer estimates it gives, written before the column bindings are resolved
    /// (`join_order::stamp_estimates`), for what plans after that: the estimates no longer find their statistics
    /// there. Only plans the distributed planner's pass runs on have them, and what it adds (exchanges, split scans,
    /// the steps of a split aggregate) gets one of its own.
    pub estimate: Option<u64>,
}

impl LogicalOperator {
    /// Replaces the correlated columns of `columns`, here and in the operators below.
    pub fn substitute_columns(&mut self, columns: &[(ColumnBinding, Value)]) {
        for child in &mut self.children {
            child.substitute_columns(columns);
        }
        for expr in self.expressions_mut() {
            expr.substitute_columns(columns);
        }
        match &mut self.kind {
            LogicalOperatorKind::Join { conditions, .. }
            | LogicalOperatorKind::DelimJoin { conditions, .. }
            | LogicalOperatorKind::MarkJoin { conditions, .. } => {
                for condition in conditions {
                    condition.left.substitute_columns(columns);
                    condition.right.substitute_columns(columns);
                }
            }
            LogicalOperatorKind::AsOfJoin { conditions, .. } => {
                for condition in conditions {
                    condition.left.substitute_columns(columns);
                    condition.right.substitute_columns(columns);
                }
            }
            LogicalOperatorKind::RecursiveCte { recursive: inner, .. }
            | LogicalOperatorKind::LateralJoin { right: inner, .. } => inner.substitute_columns(columns),
            _ => {}
        }
    }

    /// Every expression of this plan, in the operators below too.
    pub(crate) fn visit_expressions(&mut self, f: &mut impl FnMut(&mut BoundExpr)) {
        for child in &mut self.children {
            child.visit_expressions(f);
        }
        for expr in self.expressions_mut() {
            expr.walk_mut(f);
        }
        match &mut self.kind {
            LogicalOperatorKind::Join { conditions, .. }
            | LogicalOperatorKind::DelimJoin { conditions, .. }
            | LogicalOperatorKind::MarkJoin { conditions, .. }
            | LogicalOperatorKind::AsOfJoin { conditions, .. } => {
                for condition in conditions {
                    condition.left.walk_mut(f);
                    condition.right.walk_mut(f);
                }
            }
            LogicalOperatorKind::RecursiveCte { recursive: inner, .. }
            | LogicalOperatorKind::LateralJoin { right: inner, .. } => inner.visit_expressions(f),
            _ => {}
        }
    }

    /// Forgets what the subqueries of this plan ran, as their input changed.
    pub fn clear_subquery_results(&mut self) {
        self.visit_expressions(&mut |e| {
            if let BoundExprKind::Subquery { subquery, .. } = &e.kind {
                subquery.results.lock().clear();
                subquery.plan.clone().clear_subquery_results();
            }
        });
    }

    /// `Expression::IsVolatile` for a plan: whether running it twice can differ.
    pub fn is_volatile(&self) -> bool {
        let mut volatile = false;
        self.clone().visit_expressions(&mut |e| match &e.kind {
            BoundExprKind::Subquery { subquery, .. } => volatile |= subquery.plan.is_volatile(),
            _ => volatile |= e.is_volatile(),
        });
        volatile
    }

    pub fn new(kind: LogicalOperatorKind, children: Vec<LogicalOperator>) -> Self {
        Self {
            kind,
            children,
            estimate: None,
        }
    }

    /// `LogicalOperator::types` after `ResolveOperatorTypes`.
    pub fn types(&self) -> Vec<LogicalType> {
        match &self.kind {
            LogicalOperatorKind::Exchange {
                source: Some(source), ..
            } => source.types.clone(),
            LogicalOperatorKind::Get {
                table,
                column_ids,
                projection,
                extracts,
                ..
            } => {
                let type_of = |p: usize| {
                    let i = column_ids[p];
                    if let Some(Some(extract)) = extracts.get(p) {
                        extract.expression.return_type.clone()
                    } else if i == COLUMN_IDENTIFIER_ROW_ID || i == COLUMN_IDENTIFIER_ROW_NUMBER {
                        LogicalType::BIGINT
                    } else {
                        table.columns[i].ty.clone()
                    }
                };
                match projection {
                    Some(positions) => positions.iter().map(|&p| type_of(p)).collect(),
                    None => (0..column_ids.len()).map(type_of).collect(),
                }
            }
            LogicalOperatorKind::ColumnSelect { keep } => {
                let (bindings, types) = (self.children[0].column_bindings(), self.children[0].types());
                keep.iter()
                    .map(|binding| {
                        let position = bindings.iter().position(|b| b == binding);
                        types[position.expect("a column of the child")].clone()
                    })
                    .collect()
            }
            LogicalOperatorKind::CopyToParquet { options, .. } => options.output.types(),
            LogicalOperatorKind::CopyToFile { options, .. } => options.output.types(),
            LogicalOperatorKind::UserCopyTo { .. } => vec![LogicalType::BIGINT],
            LogicalOperatorKind::Range { .. } => vec![LogicalType::BIGINT],
            LogicalOperatorKind::JsonScan { scan, .. } => scan.projected_types(),
            LogicalOperatorKind::ParquetScan { scan, .. } => scan.emitted_types(),
            LogicalOperatorKind::CsvScan { scan, .. } => scan.projected_types(),
            LogicalOperatorKind::EmptyResult { types, .. } => types.clone(),
            // the dummy scan's single column is never read
            LogicalOperatorKind::DummyScan { .. } => vec![LogicalType::INTEGER],
            LogicalOperatorKind::ExpressionGet { types, .. }
            | LogicalOperatorKind::ChunkGet { types, .. }
            | LogicalOperatorKind::UserTableScan { types, .. } => types.clone(),
            LogicalOperatorKind::MatchRecognize { data, .. } => data.output_types.clone(),
            LogicalOperatorKind::Window { windows, .. } => {
                let mut types = self.children[0].types();
                types.extend(windows.iter().map(|w| w.return_type.clone()));
                types
            }
            LogicalOperatorKind::Aggregate {
                groups,
                aggregates,
                grouping_functions,
                ..
            } => groups
                .iter()
                .map(|g| g.return_type.clone())
                .chain(aggregates.iter().map(|a| a.return_type.clone()))
                .chain(grouping_functions.iter().map(|_| LogicalType::BIGINT))
                .collect(),
            LogicalOperatorKind::Filter { .. }
            | LogicalOperatorKind::Exchange { .. }
            | LogicalOperatorKind::ScanSplit { .. }
            | LogicalOperatorKind::Order { .. }
            | LogicalOperatorKind::TopN { .. }
            | LogicalOperatorKind::Limit { .. }
            | LogicalOperatorKind::Sample { .. }
            | LogicalOperatorKind::LimitPercent { .. }
            | LogicalOperatorKind::SecureView { .. }
            | LogicalOperatorKind::Distinct { .. } => self.children[0].types(),
            LogicalOperatorKind::Projection { expressions, .. } => {
                expressions.iter().map(|e| e.return_type.clone()).collect()
            }
            // and the `rowid` of each row
            LogicalOperatorKind::Delete {
                table, returning: true, ..
            } => {
                let mut types = table.types();
                types.push(LogicalType::BIGINT);
                types
            }
            LogicalOperatorKind::Insert {
                table, returning: true, ..
            }
            | LogicalOperatorKind::Update {
                table, returning: true, ..
            } => table.types(),
            LogicalOperatorKind::MergeInto {
                table, returning: true, ..
            } => {
                let mut types = table.types();
                types.push(LogicalType::VARCHAR);
                types
            }
            LogicalOperatorKind::Delete { .. }
            | LogicalOperatorKind::Update { .. }
            | LogicalOperatorKind::MergeInto { .. } => vec![LogicalType::BIGINT],
            LogicalOperatorKind::Union { types, .. }
            | LogicalOperatorKind::ExceptIntersect { types, .. }
            | LogicalOperatorKind::RecursiveCte { types, .. }
            | LogicalOperatorKind::WorkingTable { types, .. }
            | LogicalOperatorKind::CteRef { types, .. }
            | LogicalOperatorKind::DelimGet { types, .. } => types.clone(),
            LogicalOperatorKind::MaterializedCte { .. } => self.children[1].types(),
            LogicalOperatorKind::DelimJoin { mark_index, .. } => {
                let mut types = self.children[0].types();
                match mark_index {
                    Some(_) => types.push(LogicalType::BOOLEAN),
                    None => types.extend(self.children[1].types()),
                }
                types
            }
            LogicalOperatorKind::LateralJoin { right, .. } => {
                let mut types = self.children[0].types();
                types.extend(right.types());
                types
            }
            LogicalOperatorKind::Pivot { types, .. } => types.clone(),
            LogicalOperatorKind::Unnest { expressions, .. } => {
                let mut types = self.children[0].types();
                types.extend(
                    expressions
                        .iter()
                        .map(|e| e.return_type.child_type().cloned().unwrap_or(LogicalType::SQLNULL)),
                );
                types
            }
            LogicalOperatorKind::MarkJoin { .. } => {
                let mut types = self.children[0].types();
                types.push(LogicalType::BOOLEAN);
                types
            }
            LogicalOperatorKind::CrossProduct
            | LogicalOperatorKind::Join { .. }
            | LogicalOperatorKind::AsOfJoin { .. }
            | LogicalOperatorKind::PositionalJoin => self.join_output(|child| child.types()),
            LogicalOperatorKind::Insert { .. }
            | LogicalOperatorKind::CreateTable { .. }
            | LogicalOperatorKind::CreateTableAs { .. } => vec![LogicalType::BIGINT],
        }
    }

    /// What a join outputs of its children: both, or only one for SEMI and ANTI joins.
    fn join_output<T>(&self, of_child: impl Fn(&LogicalOperator) -> Vec<T>) -> Vec<T> {
        match self.kind {
            LogicalOperatorKind::Join {
                join_type: JoinType::Semi | JoinType::Anti,
                ..
            }
            | LogicalOperatorKind::AsOfJoin {
                join_type: JoinType::Semi | JoinType::Anti,
                ..
            } => of_child(&self.children[0]),
            LogicalOperatorKind::Join {
                join_type: JoinType::RightSemi | JoinType::RightAnti,
                ..
            } => of_child(&self.children[1]),
            _ => {
                let mut output = of_child(&self.children[0]);
                output.extend(of_child(&self.children[1]));
                output
            }
        }
    }

    /// `LogicalOperator::GetColumnBindings`.
    pub fn column_bindings(&self) -> Vec<ColumnBinding> {
        let numbered = |table_index: usize, count: usize| -> Vec<ColumnBinding> {
            (0..count).map(|i| ColumnBinding::new(table_index, i)).collect()
        };
        match &self.kind {
            LogicalOperatorKind::Exchange {
                source: Some(source), ..
            } => source.bindings.clone(),
            LogicalOperatorKind::Get {
                table_index,
                column_ids,
                projection,
                ..
            } => match projection {
                Some(positions) => positions.iter().map(|&p| ColumnBinding::new(*table_index, p)).collect(),
                None => numbered(*table_index, column_ids.len()),
            },
            LogicalOperatorKind::EmptyResult { bindings, .. } => bindings.clone(),
            LogicalOperatorKind::ColumnSelect { keep } => keep.clone(),
            LogicalOperatorKind::DummyScan { table_index } | LogicalOperatorKind::Range { table_index, .. } => {
                numbered(*table_index, 1)
            }
            LogicalOperatorKind::ExpressionGet { table_index, types, .. }
            | LogicalOperatorKind::ChunkGet { table_index, types, .. }
            | LogicalOperatorKind::UserTableScan { table_index, types, .. } => numbered(*table_index, types.len()),
            LogicalOperatorKind::ParquetScan { table_index, scan } => {
                // of a scan that emits some of its columns, the bindings of those columns
                match &scan.output {
                    Some(output) => output.iter().map(|&at| ColumnBinding::new(*table_index, at)).collect(),
                    None => numbered(*table_index, scan.output_types().len()),
                }
            }
            LogicalOperatorKind::JsonScan { table_index, scan } => scan
                .projected_columns()
                .into_iter()
                .map(|column| ColumnBinding::new(*table_index, column))
                .collect(),
            LogicalOperatorKind::CsvScan { table_index, scan } => scan
                .projected_columns()
                .into_iter()
                .map(|column| ColumnBinding::new(*table_index, column))
                .collect(),
            LogicalOperatorKind::MatchRecognize { table_index, data } => {
                numbered(*table_index, data.output_types.len())
            }
            LogicalOperatorKind::Window { table_index, windows } => {
                let mut bindings = self.children[0].column_bindings();
                bindings.extend(numbered(*table_index, windows.len()));
                bindings
            }
            LogicalOperatorKind::Aggregate {
                group_index,
                aggregate_index,
                groupings_index,
                groups,
                aggregates,
                grouping_functions,
                ..
            } => {
                let mut bindings = numbered(*group_index, groups.len());
                bindings.extend(numbered(*aggregate_index, aggregates.len()));
                bindings.extend(numbered(*groupings_index, grouping_functions.len()));
                bindings
            }
            LogicalOperatorKind::Filter { .. }
            | LogicalOperatorKind::Exchange { .. }
            | LogicalOperatorKind::ScanSplit { .. }
            | LogicalOperatorKind::Order { .. }
            | LogicalOperatorKind::TopN { .. }
            | LogicalOperatorKind::Limit { .. }
            | LogicalOperatorKind::Sample { .. }
            | LogicalOperatorKind::LimitPercent { .. }
            | LogicalOperatorKind::SecureView { .. }
            | LogicalOperatorKind::Distinct { .. } => self.children[0].column_bindings(),
            LogicalOperatorKind::Projection {
                table_index,
                expressions,
            } => numbered(*table_index, expressions.len()),
            LogicalOperatorKind::Delete {
                table,
                table_index,
                returning,
                ..
            } => numbered(*table_index, if *returning { table.columns.len() + 1 } else { 1 }),
            LogicalOperatorKind::Insert {
                table,
                table_index,
                returning,
                ..
            }
            | LogicalOperatorKind::Update {
                table,
                table_index,
                returning,
                ..
            } => numbered(*table_index, if *returning { table.columns.len() } else { 1 }),
            LogicalOperatorKind::MergeInto {
                table,
                table_index,
                returning,
                ..
            } => numbered(*table_index, if *returning { table.columns.len() + 1 } else { 1 }),
            LogicalOperatorKind::Union { table_index, types }
            | LogicalOperatorKind::ExceptIntersect { table_index, types, .. }
            | LogicalOperatorKind::RecursiveCte { table_index, types, .. }
            | LogicalOperatorKind::WorkingTable { table_index, types, .. }
            | LogicalOperatorKind::CteRef { table_index, types, .. }
            | LogicalOperatorKind::DelimGet { table_index, types, .. } => numbered(*table_index, types.len()),
            LogicalOperatorKind::MaterializedCte { .. } => self.children[1].column_bindings(),
            LogicalOperatorKind::DelimJoin { mark_index, .. } => {
                let mut bindings = self.children[0].column_bindings();
                match mark_index {
                    Some(index) => bindings.push(ColumnBinding::new(*index, 0)),
                    None => bindings.extend(self.children[1].column_bindings()),
                }
                bindings
            }
            LogicalOperatorKind::LateralJoin { right, .. } => {
                let mut bindings = self.children[0].column_bindings();
                bindings.extend(right.column_bindings());
                bindings
            }
            LogicalOperatorKind::Pivot { table_index, types, .. } => numbered(*table_index, types.len()),
            LogicalOperatorKind::Unnest {
                table_index,
                expressions,
            } => {
                let mut bindings = self.children[0].column_bindings();
                bindings.extend(numbered(*table_index, expressions.len()));
                bindings
            }
            LogicalOperatorKind::MarkJoin { table_index, .. } => {
                let mut bindings = self.children[0].column_bindings();
                bindings.push(ColumnBinding::new(*table_index, 0));
                bindings
            }
            LogicalOperatorKind::CrossProduct
            | LogicalOperatorKind::Join { .. }
            | LogicalOperatorKind::AsOfJoin { .. }
            | LogicalOperatorKind::PositionalJoin => self.join_output(|child| child.column_bindings()),
            LogicalOperatorKind::CreateTable { .. } | LogicalOperatorKind::CreateTableAs { .. } => numbered(0, 1),
            LogicalOperatorKind::CopyToParquet { options, .. } => numbered(0, options.output.types().len()),
            LogicalOperatorKind::CopyToFile { options, .. } => numbered(0, options.output.types().len()),
            LogicalOperatorKind::UserCopyTo { .. } => numbered(0, 1),
        }
    }

    /// The expressions of this operator, for passes over the plan.
    pub fn expressions_mut(&mut self) -> Vec<&mut BoundExpr> {
        match &mut self.kind {
            LogicalOperatorKind::AsOfJoin {
                left, right, predicate, ..
            } => {
                let mut result: Vec<&mut BoundExpr> = vec![left, right];
                result.extend(predicate.iter_mut());
                result
            }
            LogicalOperatorKind::MarkJoin { predicate, .. } => predicate.iter_mut().collect(),
            LogicalOperatorKind::Get {
                filters,
                zone_filters,
                optional_filters,
                ..
            } => filters
                .iter_mut()
                .chain(zone_filters.iter_mut())
                .chain(optional_filters.iter_mut())
                .collect(),
            LogicalOperatorKind::ParquetScan { scan, .. } => {
                let scan = std::sync::Arc::make_mut(scan);
                scan.filters
                    .iter_mut()
                    .chain(scan.optional_filters.iter_mut())
                    .collect()
            }
            LogicalOperatorKind::Delete { row_id, .. } => vec![&mut **row_id],
            LogicalOperatorKind::MergeInto {
                actions,
                row_id,
                marker,
                ..
            } => {
                let mut result: Vec<&mut BoundExpr> = vec![row_id];
                result.extend(marker.iter_mut());
                for action in actions.iter_mut().flat_map(|(_, actions)| actions) {
                    result.extend(action.condition.iter_mut());
                    result.extend(action.expressions.iter_mut());
                }
                result
            }
            LogicalOperatorKind::Filter { expressions }
            | LogicalOperatorKind::Projection { expressions, .. }
            | LogicalOperatorKind::Unnest { expressions, .. } => expressions.iter_mut().collect(),
            LogicalOperatorKind::Distinct { targets, orders, .. } => targets
                .iter_mut()
                .chain(orders.iter_mut().map(|o| &mut o.expr))
                .collect(),
            LogicalOperatorKind::LateralJoin {
                correlated, predicate, ..
            } => correlated.iter_mut().chain(predicate.iter_mut()).collect(),
            LogicalOperatorKind::Order { orders } | LogicalOperatorKind::TopN { orders, .. } => {
                orders.iter_mut().map(|o| &mut o.expr).collect()
            }
            LogicalOperatorKind::Aggregate { groups, aggregates, .. } => groups
                .iter_mut()
                .chain(aggregates.iter_mut().flat_map(|a| {
                    a.children
                        .iter_mut()
                        .chain(a.filter.iter_mut())
                        .chain(a.order_by.iter_mut().map(|(expr, _)| expr))
                        .chain(a.distinct_key.iter_mut())
                }))
                .collect(),
            LogicalOperatorKind::Window { windows, .. } => {
                windows.iter_mut().flat_map(BoundWindow::expressions_mut).collect()
            }
            LogicalOperatorKind::ExpressionGet { expressions, .. } if expressions.is_constant() => Vec::new(),
            LogicalOperatorKind::ExpressionGet { expressions, .. } => expressions.iter_mut().flatten().collect(),
            // the join conditions read one child each, see `resolve_column_bindings`
            LogicalOperatorKind::Join { predicate, .. } | LogicalOperatorKind::DelimJoin { predicate, .. } => {
                predicate.iter_mut().collect()
            }
            _ => Vec::new(),
        }
    }

    /// The expressions of this operator, as `expressions_mut` gives them, for passes that only read them.
    pub fn expressions(&self) -> Vec<&BoundExpr> {
        match &self.kind {
            LogicalOperatorKind::AsOfJoin {
                left, right, predicate, ..
            } => {
                let mut result: Vec<&BoundExpr> = vec![left, right];
                result.extend(predicate.iter());
                result
            }
            LogicalOperatorKind::MarkJoin { predicate, .. } => predicate.iter().collect(),
            LogicalOperatorKind::Get {
                filters,
                zone_filters,
                optional_filters,
                ..
            } => filters
                .iter()
                .chain(zone_filters.iter())
                .chain(optional_filters.iter())
                .collect(),
            LogicalOperatorKind::ParquetScan { scan, .. } => {
                scan.filters.iter().chain(scan.optional_filters.iter()).collect()
            }
            LogicalOperatorKind::Delete { row_id, .. } => vec![&**row_id],
            LogicalOperatorKind::MergeInto {
                actions,
                row_id,
                marker,
                ..
            } => {
                let mut result: Vec<&BoundExpr> = vec![row_id];
                result.extend(marker.iter());
                for action in actions.iter().flat_map(|(_, actions)| actions) {
                    result.extend(action.condition.iter());
                    result.extend(action.expressions.iter());
                }
                result
            }
            LogicalOperatorKind::Filter { expressions }
            | LogicalOperatorKind::Projection { expressions, .. }
            | LogicalOperatorKind::Unnest { expressions, .. } => expressions.iter().collect(),
            LogicalOperatorKind::Distinct { targets, orders, .. } => {
                targets.iter().chain(orders.iter().map(|o| &o.expr)).collect()
            }
            LogicalOperatorKind::LateralJoin {
                correlated, predicate, ..
            } => correlated.iter().chain(predicate.iter()).collect(),
            LogicalOperatorKind::Order { orders } | LogicalOperatorKind::TopN { orders, .. } => {
                orders.iter().map(|o| &o.expr).collect()
            }
            LogicalOperatorKind::Aggregate { groups, aggregates, .. } => groups
                .iter()
                .chain(aggregates.iter().flat_map(|a| {
                    a.children
                        .iter()
                        .chain(a.filter.iter())
                        .chain(a.order_by.iter().map(|(expr, _)| expr))
                        .chain(a.distinct_key.iter())
                }))
                .collect(),
            LogicalOperatorKind::Window { windows, .. } => windows.iter().flat_map(BoundWindow::expressions).collect(),
            LogicalOperatorKind::ExpressionGet { expressions, .. } if expressions.is_constant() => Vec::new(),
            LogicalOperatorKind::ExpressionGet { expressions, .. } => expressions.iter().flatten().collect(),
            // the join conditions read one child each, see `resolve_column_bindings`
            LogicalOperatorKind::Join { predicate, .. } | LogicalOperatorKind::DelimJoin { predicate, .. } => {
                predicate.iter().collect()
            }
            _ => Vec::new(),
        }
    }
}

/// The rows of an `ExpressionGet`. Copies of a plan share them, and rows known to be constants, as those of the system
/// tables are, are no expressions a pass has to look at: there can be a row per column of every table.
#[derive(Clone, Default)]
pub struct Rows {
    rows: Arc<Vec<Vec<BoundExpr>>>,
    constant: bool,
}

impl Rows {
    /// Rows of constants.
    pub fn of_constants(rows: Vec<Vec<Value>>) -> Self {
        Self {
            rows: Arc::new(
                rows.into_iter()
                    .map(|row| row.into_iter().map(BoundExpr::constant).collect())
                    .collect(),
            ),
            constant: true,
        }
    }

    /// Whether the rows were made as constants ([`Self::of_constants`]) and not changed since.
    pub fn is_constant(&self) -> bool {
        self.constant
    }

    /// The rows with only the columns `read`.
    pub fn with_columns(&self, read: &[usize]) -> Self {
        Self {
            rows: Arc::new(
                self.rows
                    .iter()
                    .map(|row| read.iter().map(|&column| row[column].clone()).collect())
                    .collect(),
            ),
            constant: self.constant,
        }
    }

    /// Whether both are the same constants, as their texts would be the same; false where that is not known.
    pub fn same_constants(&self, other: &Self) -> bool {
        use crate::planner::expression::BoundExprKind;
        use pintaildb_common::value::ValueData as D;
        let same = |a: &BoundExpr, b: &BoundExpr| {
            let (BoundExprKind::Constant(x), BoundExprKind::Constant(y)) = (&a.kind, &b.kind) else {
                return false;
            };
            a.return_type == b.return_type
                && a.alias == b.alias
                && x.logical_type() == y.logical_type()
                && match (x.data(), y.data()) {
                    // 0.0 and -0.0 are equal, and NaN is not equal to itself
                    (D::Float(x), D::Float(y)) => x.to_bits() == y.to_bits(),
                    (D::Double(x), D::Double(y)) => x.to_bits() == y.to_bits(),
                    (D::List(_) | D::Struct(_), D::List(_) | D::Struct(_)) => format!("{x:?}") == format!("{y:?}"),
                    (x, y) => x == y,
                }
        };
        self.constant
            && other.constant
            && (Arc::ptr_eq(&self.rows, &other.rows)
                || self.rows.len() == other.rows.len()
                    && self
                        .rows
                        .iter()
                        .zip(other.rows.iter())
                        .all(|(a, b)| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same(a, b))))
    }
}

impl From<Vec<Vec<BoundExpr>>> for Rows {
    fn from(rows: Vec<Vec<BoundExpr>>) -> Self {
        Self {
            rows: Arc::new(rows),
            constant: false,
        }
    }
}

impl std::ops::Deref for Rows {
    type Target = Vec<Vec<BoundExpr>>;
    fn deref(&self) -> &Self::Target {
        &self.rows
    }
}

/// Rows that are written to may no longer be constants.
impl std::ops::DerefMut for Rows {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.constant = false;
        Arc::make_mut(&mut self.rows)
    }
}

impl std::fmt::Debug for Rows {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.rows.fmt(f)
    }
}

impl serde::Serialize for Rows {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.rows.serialize(serializer)
    }
}

impl<'de> serde::Deserialize<'de> for Rows {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Vec::<Vec<BoundExpr>>::deserialize(deserializer).map(Self::from)
    }
}

/// The rows of an `ExpressionGet` before unread columns were dropped, and the columns kept of them.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct PrunedRows {
    pub types: Vec<LogicalType>,
    pub expressions: Rows,
    pub kept: Vec<usize>,
}

/// A table function by name and its named arguments, as SQL export spells a call of it.
pub type TableFunctionCall = (String, Vec<(String, pintaildb_common::value::Value)>);

/// The columns of a `SystemCatalogScanner` function's rows that name the database, schema and entry of each row
/// (`SystemCatalogScannerData`): by position, each `None` where the function lacks it.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CatalogScanColumns {
    pub database_name: Option<usize>,
    pub database_oid: Option<usize>,
    pub schema_name: Option<usize>,
    pub schema_oid: Option<usize>,
    pub entry_name: Option<usize>,
    pub entry_oid: Option<usize>,
}

impl CatalogScanColumns {
    /// `SystemCatalogScannerData::IsIdentityColumn`.
    pub fn is_identity(&self, column: usize) -> bool {
        [
            self.database_name,
            self.database_oid,
            self.schema_name,
            self.schema_oid,
            self.entry_name,
            self.entry_oid,
        ]
        .contains(&Some(column))
    }
}

/// A schema a `SystemCatalogScanner` function can list, with the tables and views in it.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct CatalogScanSchema {
    pub database: String,
    pub database_oid: i64,
    pub schema: String,
    pub schema_oid: i64,
    /// the name and oid of each table and view
    pub entries: Vec<(String, i64)>,
}

/// What a scan of `pintaildb_tables()` and its kin knows of the catalog besides its rows, and the filters on its
/// identity columns it was given (`TableFilterSet` of a `SystemCatalogScanner` function).
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct CatalogScan {
    pub columns: CatalogScanColumns,
    /// every schema of every database, as `Catalog::GetAllSchemas` orders them
    pub schemas: Arc<Vec<CatalogScanSchema>>,
    /// conditions on one identity column each, on the bindings of the scan's columns
    pub filters: Vec<BoundExpr>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rows(values: &[&[Value]]) -> Rows {
        Rows::of_constants(values.iter().map(|row| row.to_vec()).collect())
    }

    #[test]
    fn rows_of_constants_compare_by_value() {
        let of = |value: Value| rows(&[&[Value::integer(1), value]]);
        for value in [
            Value::varchar("a"),
            Value::null(LogicalType::VARCHAR),
            Value::double(f64::NAN),
            Value::double(0.0),
            Value::list(LogicalType::DOUBLE, vec![Value::double(f64::NAN)]).unwrap(),
        ] {
            assert!(of(value.clone()).same_constants(&of(value.clone())), "{value:?}");
        }
        for (a, b) in [
            (Value::varchar("a"), Value::varchar("b")),
            (Value::double(0.0), Value::double(-0.0)),
            (Value::integer(1), Value::bigint(1)),
            (Value::null(LogicalType::VARCHAR), Value::null(LogicalType::INTEGER)),
            (
                Value::list(LogicalType::DOUBLE, vec![Value::double(0.0)]).unwrap(),
                Value::list(LogicalType::DOUBLE, vec![Value::double(-0.0)]).unwrap(),
            ),
        ] {
            assert!(!of(a.clone()).same_constants(&of(b.clone())), "{a:?} {b:?}");
        }
        assert!(!rows(&[&[Value::integer(1)]]).same_constants(&rows(&[])));
    }

    #[test]
    fn rows_stay_constants_until_they_are_written_to() {
        let all = rows(&[&[Value::integer(1), Value::integer(2)]]);
        let some = all.with_columns(&[1]);
        assert!(some.is_constant() && some.same_constants(&rows(&[&[Value::integer(2)]])));
        let mut changed = all.clone();
        changed[0].pop();
        assert!(!changed.is_constant() && !changed.same_constants(&all));
        assert_eq!((all.is_constant(), all[0].len(), changed[0].len()), (true, 2, 1));
    }
}
