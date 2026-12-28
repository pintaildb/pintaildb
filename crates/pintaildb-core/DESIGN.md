# pintaildb-core: design

For people working on the crate. To use it, see [`README.md`](README.md).

The PintailDB engine. Everything between a parsed statement and its result happens here: name resolution
and typing, planning, optimization, parallel execution, memory management, transactions and the database
file. The client (`pintaildb-database`) owns databases and connections and calls in; `pintaildb-common` supplies the
vectors, types and row format the engine computes on, and `pintaildb-parser` the syntax tree it starts from.

## How a statement runs

```
AST (pintaildb-parser)
  │  planner::binder        resolve names against the catalog, type every expression
  ▼
LogicalOperator tree
  │  optimizer              rewrite into a cheaper plan with the same result
  ▼
LogicalOperator tree
  │  planner::column_binding_resolver   column references become input positions
  │  execution::create_plan             pick physical operators
  ▼
PhysicalOperator tree ──► pipelines ──► worker threads ──► ColumnDataCollection / stream
```

Every stage after binding works on whole vectors of 2048 rows (`DataChunk`), never on one row at a time.

## Design

**Plans are enums.** Bound expressions (`BoundExprKind`) and logical operators (`LogicalOperatorKind`) are
plain enums that the binder builds and the optimizer pattern-matches and rebuilds. Each operator reports its
output types and column bindings, so a rewrite can check what it changes. Types are settled while binding:
literals keep their literal type until they meet a column, implicit casts are chosen by a cost table
(`function::cast_rules`), and the function binder picks the cheapest overload.

**A lambda's parameters come before columns and tables.** In `lambda m: m.a`, `m.a` is always a field of the
parameter, in every clause, also where the query has a column or a table called `m`. The C++ baseline (2.0.1)
reads the column there: a pass over the SELECT list compares only the last part of a dotted name with the
parameters. We don't follow it. Its documentation puts parameters before columns, its own WHERE, JOIN conditions
and UPDATE read the parameter in the same expression, and a proposed fix of its developers calls the result
wrong. For a parameter named like a table (`lambda t: t.x`) the baseline reads the table in every clause; here
the parameter wins too, so that a table's alias can't change what a lambda means. The test is
`a_field_of_a_lambda_parameter_named_like_a_column_or_table` in `crates/pintaildb/tests/query_meaning.rs`.

**The optimizer is a list of passes.** `optimizer::optimize` runs about forty rewrites in a fixed order:
filter pushdown and pullup, join ordering by estimated cardinality, statistics propagation, common
subexpressions and subplans, Top-N, late materialization, unused columns, and more. Each pass has a name, so
`disabled_optimizers` can turn one off and `EXPLAIN` / the profiler can time it. A pass may only rewrite
the plan into one with the same result; the sqllogictest runner can rerun every statement with the optimizer off and compare the results.

**Execution is push-based pipelines.** A physical operator can play three roles: a *source* that produces
chunks, an *operator* that transforms chunks as they stream through, and a *sink* that consumes all its
input (a hash table build, an aggregate, a sort). A plan is cut into pipelines at every sink, and pipelines
run in dependency order. Inside a pipeline the source is split into *morsels* (a row group of a file, a
range of rows); worker threads claim morsels, push them through the operators, and sink into a local state
of their own, which the sink combines once the pipeline ends. The threads are started once per process
(`execution::workers`) and shared by all queries; a thread that waits for its own tasks runs other tasks.

**Memory has one budget.** A database instance has one `BufferPool`, which `memory_limit` bounds. The
blocks cached from database files and the memory that operators reserve through `QueryMemory` both come out
of it, for all connections. When a reservation is refused, an operator that can spill writes part of what
it holds to a temporary file and carries on: ORDER BY writes sorted runs and merges them
(`execution::external_sort`), aggregates and hash joins write partitions by hash, and cached file blocks are
evicted least recently used first.

**A transaction is a fork of the catalog.** Tables are columnar and shared through reference counts, so a
transaction starts with its own copy of the catalog (`catalog::fork::Fork`) whose tables share their
buffers with the database's. Everything that binds and runs a statement is handed that catalog, so a
transaction sees a stable snapshot; rolling back is dropping the fork, and committing applies what changed.
Write conflicts are found at the time they happen, by the row ids each transaction touched
(`RowVersions`).

**The database is one file.** A file is three 4 KiB headers followed by fixed-size blocks, each with a
checksum (`storage::block_manager`). Tables are stored as row groups of compressed column segments
(constant, RLE, bit-packing, dictionary, FSST, ALP and the other codecs in `storage::compression`). A commit
appends the difference to a write-ahead log (`storage::log_writer`); a checkpoint writes the whole database
into blocks the previous checkpoint doesn't use and then switches the header, so a crash at any point leaves
a readable file. Files can be encrypted with AES-256 (`storage::encryption`). Scans read only the columns
and row groups a query needs, skip row groups whose zone maps rule them out, and cache blocks in the buffer
pool.

**Functions are typed kernels.** Scalar functions take whole `DataChunk`s and write a result `Vector`,
using the typed executors of `pintaildb-common` rather than per-row values. Aggregates keep a state per group;
holistic aggregates (median, quantiles, mode) keep their inputs. Built-in functions are registered once per
process; functions a client or an extension adds at run time go into the per-database `UserFunctions`
registry (`function::udf`), which the binder consults after the built-ins.

## Where to add things

| To add | Start in |
|---|---|
| a scalar function | the matching file in `function/` (`strings.rs`, `math.rs`, `lists.rs`, ...) and its entry in the built-in registry in `function/mod.rs` |
| an aggregate | `function/aggregates.rs`, or `function/holistic.rs` if it needs all its inputs |
| a cast | `function/cast.rs`, its cost in `function/cast_rules.rs` |
| a statement | its binder in `planner/binder/`, a logical operator in `planner/logical.rs`, and the physical operator in `execution/` |
| an optimizer pass | a new file in `optimizer/`, run from `optimizer/mod.rs` under a name `disabled_optimizers` accepts |
| a file reader or writer | `execution/` (see `csv.rs`, `json_scan.rs`, `parquet.rs`); readers usually go through `execution/multi_file.rs` |
| a storage codec | `storage/compression.rs` to read it, `storage/writer.rs` (with `encode.rs` and the `dict_fsst_*` files) to write it |

Two rules hold everywhere: code in a lower module never imports a higher one (`storage` doesn't use
`optimizer`, nothing here uses `pintaildb-database`), and per-row work goes through typed vectors, not
`Value`, which is for constants, binding and error messages.

## Modules

| Module | What it holds |
|---|---|
| `catalog/` | schemas, tables, views, sequences, types, macros and triggers; the transaction fork |
| `function/` | built-in scalar, aggregate, window and table functions; casts and overload resolution; user-defined functions |
| `planner/` | the binder, bound expressions, logical operators, subquery flattening, column binding resolution |
| `optimizer/` | the rewrite passes and the cardinality and statistics estimates they use |
| `execution/` | physical operators, pipelines and worker threads, joins, sorts, windows, readers and writers for CSV, JSON and Parquet, query memory and spilling |
| `storage/` | the database file: blocks, buffer pool, compression, checkpoints, write-ahead log, encryption |
| `logging.rs` | the per-database log and its loggers |

## Files

Every source file, by module.

### Root

| File | What it does |
| --- | --- |
| `lib.rs` | Declares the top-level modules `catalog`, `execution`, `function`, `logging`, `optimizer`, `planner` and `storage`. |
| `logging.rs` | Per-database log manager: `LogLevel`, `LogMode`, `LogConfig`, loggers per context (database, connection, thread) and the in-memory log storage that scans read. |

### catalog/

| File | What it does |
| --- | --- |
| `catalog/mod.rs` | The in-memory catalog: `Catalog`, `SchemaCatalogEntry`, `TableCatalogEntry`, `ViewCatalogEntry`, `MacroCatalogEntry`, `SequenceCatalogEntry`, `IndexCatalogEntry`, `SearchPath`, column definitions, constraints and table statistics. |
| `catalog/default_types.rs` | `BUILTIN_TYPES` and their modifier `Constructor` signatures, as `pintaildb_types()` lists them. |
| `catalog/defaults.rs` | System views and macros of `information_schema`, `pg_catalog` and `main` (`default_view`, `default_macro`, `system_schemas`), found when no other entry has the name. |
| `catalog/defaults_table.rs` | Generated tables of the default views, macros and table macros (schema, name, SQL text). |
| `catalog/fork.rs` | Transactions: `Fork` (a transaction's own copy of the catalog sharing table buffers), `CatalogVersions`, `RowVersions` and commit handling. |
| `catalog/row_ids.rs` | `RowIds` and `IdSet`: a table's row ids as runs, kept stable across deletes and never reused. |
| `catalog/trigger.rs` | `TriggerCatalogEntry` with `TriggerTiming`, `TriggerEvent` and `TriggerForEach`, stored in the schema of its table. |

### execution/

| File | What it does |
| --- | --- |
| `execution/mod.rs` | Turns logical plans into physical operators and pipelines and runs them: `create_plan`, `check_plan`, `run_plan`, `run_plan_on_threads`, `execute_plan`. |
| `execution/physical.rs` | `PhysicalOperator` with source, operator and sink roles, `OperatorResult`, and most physical operators (`PhysicalTableScan`, `PhysicalCsvScan`, projections, filters, aggregates, sorts, limits, unnest, inserts, ...). |
| `execution/expression_executor.rs` | Evaluates bound expressions over a chunk a vector at a time: `execute`, `select` for filters, `evaluate_scalar`, `try_evaluate_scalar`. |
| `execution/alter.rs` | `execute_alter` and `execute_create_index`: apply an ALTER by building the replacement entry, keeping the old one for rollback. |
| `execution/art/mod.rs` | The Adaptive Radix Tree behind keys and indexes, with nodes in fixed-size buffers stored in the file as they are. |
| `execution/art/allocator.rs` | `FixedSizeAllocator` and `StoredBuffer`: block-sized buffers of a bitmask plus equal-size segments. |
| `execution/art/key.rs` | `ArtKey` and `Radix`: values encoded as byte strings that compare as the values do; `chunk_keys`. |
| `execution/art/pointer.rs` | `IndexPointer`, `NodePtr` and `NodeType`: the 8-byte node pointer layout. |
| `execution/art/tree.rs` | `Art`: insert, delete and lookup, `Slot` addressing inside node buffers, nested trees for duplicate keys, `UniqueKeys` and `Conflict`. |
| `execution/asof_loop_join.rs` | `AsOfPlan`, `choose`, `rewrite`: plans an ASOF join with a small left side or an extra predicate as a nested loop join plus an aggregate picking the best match. |
| `execution/catalog_scan.rs` | Applies identity-column filters to the rows of `pintaildb_tables()`, `pintaildb_views()` and `pintaildb_columns()`; `CatalogScanStats`. |
| `execution/constraints.rs` | Constraint checks on writes: `verify_not_null`, `verify_checks`, `verify_append`, `verify_delete`, `verify_key_update`, `check_deferred_keys`, using ARTs for keys. |
| `execution/copy_batch.rs` | `plan_batches`, `BatchLimits`, `PlannedBatch`, `RowSizer`, `FlushReason`: splits COPY TO output into batches and files by row and byte limits. |
| `execution/csv.rs` | CSV reading and writing: `CsvReadOptions`, `CsvFile`, `read_csv_file`, streamed and parallel scans, hive partition values, external encodings. |
| `execution/csv_sniffer.rs` | `sniff`: detects a CSV file's dialect, column types and header (`Sniffed`). |
| `execution/csv_state_machine.rs` | The CSV `Machine` with its `State`s, `Transitions`, `Dialect` and `Sink`, and `detect_new_line`. |
| `execution/csv_writer.rs` | The lines of a CSV file, from the typed data of their columns. |
| `execution/cte_fanout.rs` | `Schedule`: how a materialized CTE hands rows to scans, streaming to direct consumers and storing for the rest. |
| `execution/exchange/mod.rs` | Exchanges between plan fragments (`docs/DISTRIBUTED.md` §5): `ExchangeTransport` with sequence-numbered, acknowledged frames and a byte cap, `ExchangeSpec`, `Partitioning`, `run_fragments` (fragments on threads of their own). |
| `execution/exchange/memory.rs` | `InMemoryTransport`: exchanges inside one process. |
| `execution/exchange/operators.rs` | `PhysicalExchangeSink` (hash, broadcast, gather; pauses parallel workers at morsel ends when full) and `PhysicalExchangeSource`. |
| `execution/exchange/forced.rs` | Forced exchanges, a test mode (`PINTAILDB_FORCE_EXCHANGE=N`): the frame encoding and byte cap of their exchanges. |
| `execution/exchange/plan.rs` | The physical plan of logical exchanges: each gather and the regions below it as fragments that each write one exchange, placeholder exchanges bound to the in-memory transport, run by `PhysicalFragmentGather`; `PhysicalScanSplit`, one partition's share of a split scan. |
| `execution/exchange/workers.rs` | Workers that run the fragments of a query from envelope bytes: `Workers` (what a coordinator sends to), `with_workers`, `Worker::run_envelope` (check, read against its own catalog, run with its own context), `LocalWorkers` (workers in this process; `PINTAILDB_WORKERS`). |
| `execution/exchange/tests.rs` | Unit tests of the exchange protocol and operators. |
| `execution/external_sort.rs` | `SortRows`: the rows of an ORDER BY, gathered on several threads, sorted in memory or, beyond `memory_limit`, in runs that go to temporary files and are merged stably. |
| `execution/file_system.rs` | Globbing and whole or ranged file reads through the statement's virtual file system: `FileReader`, `StatementFiles`, `file_stats`, `~`/`file:` paths, `file_search_path`, compressed files. |
| `execution/group_table.rs` | `GroupTable`: the hash table of an aggregate's groups over row-format rows, with salted entries and states kept by group id. |
| `execution/group_table/tests.rs` | Unit tests of `GroupTable`. |
| `execution/gzip_writer.rs` | `GzipWriter` and `compress`: gzip output for COPY to `.gz` files and GZIP Parquet pages. |
| `execution/interrupt.rs` | Re-exports the per-thread interrupt flag and deadline of `pintaildb_common::interrupt`. |
| `execution/join.rs` | `PhysicalJoin` (hash join with partitioned build side, all join types) and `PhysicalCrossProduct`; `JoinBuild`. |
| `execution/join_filter.rs` | `JoinFilter` and `TopNFilter`: key ranges and Bloom filters pushed from a hash join's build side, or a Top-N bound, into the probe-side scan. |
| `execution/json_inference.rs` | `infer` with `InferOptions`: the schema `read_json` derives from a sample of records. |
| `execution/json_scan.rs` | `read_json` and related scans: `JsonFormat`, `JsonScanData`, `read_records`, `read_sample_records`, error handling. |
| `execution/json_writer.rs` | The text of rows in a JSON file, from the typed data of their columns. |
| `execution/match_recognize.rs` | The MATCH_RECOGNIZE operator: `PatternNode`, `Slot`, `Navigation`, `MatchExpression`; sorts by partition, walks the pattern and emits ONE ROW or ALL ROWS PER MATCH. |
| `execution/merge.rs` | `PhysicalMergeInto`: routes each joined row to its first matching MERGE action and rewrites the table once. |
| `execution/morsel_order.rs` | `MorselOrder`: puts what threads make of the morsels of a pipeline in the order of the morsels. |
| `execution/kept_rows.rs` | `KeptRows`: rows of DOUBLEs that an aggregate reads many times, in memory or in a temporary file, on several threads. |
| `execution/metric_catalog.rs` | The profiler metrics listed by `pintaildb_available_metrics()`. |
| `execution/multi_file.rs` | Virtual columns of multi-file scans (`filename`, `file_row_number`, ...): `VirtualColumn`, `append_virtual_columns`, `bind_virtual_columns`; the lazily listed `FileList` of a scan, which a plan fragment writes as the files found and the patterns left. |
| `execution/ordered_rows.rs` | `OrderedRows`: the rows threads gather from the morsels of a pipeline, in the order one thread would have gathered them. |
| `execution/parquet.rs` | Parquet reading and writing through the `parquet` crate: `ParquetScanData`, schemas, page pruning, UTF-8 validation, INT96 handling, conversions between Arrow and vectors. |
| `execution/parquet_int96.rs` | `Int96Columns`: rereads INT96 timestamp columns from their raw day and nanoseconds, detecting out-of-range values. |
| `execution/parquet_page_index.rs` | `page_ranges`, `RowRange`: uses a file's ColumnIndex and OffsetIndex to skip pages a filter rules out. |
| `execution/parquet_pages.rs` | Inspects the pages of a Parquet file the reader failed on, to give a precise error. |
| `execution/parquet_prefetch.rs` | `ReadAhead`, `PrefetchOptions`, `CostModel`, `ThroughputEstimator`: merges a row group's byte ranges into fetches and serves the page reader from them. |
| `execution/parquet_schema.rs` | The `schema` option of `read_parquet`: `SchemaParser`, `SchemaColumn`, `SchemaKey`, mapping columns by field id or name with defaults. |
| `execution/parquet_typed.rs` | `typed_vector`, `dictionary_vector`: copies whole Arrow arrays of simple types (numbers, BOOLEAN, DATE, TIMESTAMP, DECIMAL, VARCHAR) into vectors. |
| `execution/parquet_variant.rs` | Decodes and encodes the Parquet VARIANT encoding (metadata dictionary, binary values, shredded `typed_value`). |
| `execution/parquet_copy.rs` | `PhysicalCopyToParquet`: `COPY ... TO` Parquet files, whose row groups are encoded on several threads and written in order. |
| `execution/parquet_writer/mod.rs` | `Layout`, `ParquetFileWriter`, `WriterOptions`, `Codec`, `FinishedFile`: the Parquet writer with its encodings, dictionaries, pages, statistics, bloom filters and footer. |
| `execution/parquet_writer/columns.rs` | `Input`, `Dictionary`: the values of a row group as typed columns, and a column's dictionary. |
| `execution/parquet_writer/encoding.rs` | Thrift compact protocol, `RleBpEncoder`, `DbpEncoder`, `DlbaEncoder` and other value/level encodings, split-block bloom filters. |
| `execution/parquet_writer/geoparquet.rs` | `GeoParquetVersion`: GeoParquet `geo` metadata, GEOMETRY logical type CRS and geospatial statistics. |
| `execution/parquet_writer/snappy.rs` | `compress`: Snappy compression of Parquet pages. |
| `execution/parquet_writer/written_stats.rs` | `WrittenFileStats`: per-column statistics of a written file for `RETURN_STATS`. |
| `execution/pivot.rs` | `PhysicalPivot`: spreads per-group lists of aggregate values into one column per pivot key and aggregate. |
| `execution/profiler.rs` | The query profiler: `OperatorProfiler`, `OperatorMetrics`, counters and timings per operator and per query. |
| `execution/random_engine.rs` | `RandomEngine`: the `pcg32` generator behind seeded sampling. |
| `execution/result_collection.rs` | `ResultCollection`, `ResultChunks`, `Gatherer`: a materialized result kept in memory or spilled to a temporary file. |
| `execution/result_stream.rs` | `result_stream`, `ResultSender`, `StreamItem`: streams result chunks to the reader through a bounded channel. |
| `execution/scan_read_ahead.rs` | `ReadAhead` of scans: `TaskExecutor`, `MemoryGovernor`, `IoTask`, `Job`; reads row groups ahead on async threads within memory and file-descriptor budgets. |
| `execution/asof_join.rs` | `PhysicalAsOfJoin`: the build rows sorted by key and order, which threads look the closest row up in. |
| `execution/special_joins.rs` | `PhysicalPositionalJoin`, `PhysicalMarkJoin`, `PhysicalDelimJoin`: joins that are not equi-joins on key pairs. |
| `execution/streaming_window.rs` | `PhysicalStreamingWindow` and `is_streaming`: windows over all rows in arrival order, computed as rows pass. |
| `execution/text_copy.rs` | `PhysicalCopyToFile`: `COPY ... TO` CSV, JSON and BLOB files, whose text is made on several threads and written in order. |
| `execution/temporary.rs` | `QueryMemory`, `OperatorMemory`, `SpillFile`: per-query memory reservations from the instance's `BufferPool` and spilling to temporary files. |
| `execution/tpc_generate.rs` | `scan`: `dbgen(...)` and `dsdgen(...)` in FROM, creating and filling the benchmark tables. |
| `execution/upsert.rs` | `upsert`: INSERT ... ON CONFLICT, deduplicating input keys and updating or inserting rows. |
| `execution/user_copy.rs` | `PhysicalUserCopyTo`: COPY TO through a copy function a client registered. |
| `execution/window.rs` | `PhysicalWindow`: gathers input, sorts per window and evaluates frames, incrementally for frames with a fixed start; each step on all threads for enough rows. |
| `execution/workers.rs` | The shared worker threads for parallel query work: `install`, `run_all`, `scoped`, `parts`. |
| `execution/zone_map.rs` | Zone maps: `groups_to_scan`, `never_true`, `group_never_true`: skip row groups whose min/max rule out a filter. |

### function/

| File | What it does |
| --- | --- |
| `function/mod.rs` | `ScalarFunction` and `ScalarFunctionSet`, registration of the built-in functions, statistics propagation helpers. |
| `function/aggregates.rs` | `AggregateFunction`, `AggregateFunctionSet`, `AggregateState`, `AggregateKind`: `count`, `sum`, `avg`, `min`, `max`, `first`, `last`, `any_value` and the state layout and combine logic. |
| `function/binder.rs` | Overload resolution: `bind_scalar_function`, `bind_aggregate_function`, `select_function`, `expression_return_type`. |
| `function/binning.rs` | `equi_width_bins`: bin boundaries of equal width, optionally rounded. |
| `function/bit_casts.rs` | Casts of BIT and BIGNUM. |
| `function/bit_functions.rs` | Functions and operators on BIT values and BIGNUM arithmetic. |
| `function/cast.rs` | Vector casts between numeric types, BOOLEAN and VARCHAR: `CastMode`, `try_cast_string_to_integer`, `try_cast_string_to_double`, ... |
| `function/cast_rules.rs` | `implicit_cast`: the cost of implicit casts between types, and registered casts. |
| `function/combine_types.rs` | `try_max_logical_type`, `force_max_logical_type`, `normalize_type`: the common type of two types for comparisons, CASE, set operations and VALUES. |
| `function/dates.rs` | Date and time functions: `bind_date_function`, `date_functions`, `date_part` and friends. |
| `function/exact_sum.rs` | `ExactSum`: a sum of DOUBLEs that does not depend on their order or on how they are split, for `sum` and `avg`. |
| `function/extras.rs` | Scalar functions bound by name whose argument types decide their result: `is_extra_function`, `bind_function`. |
| `function/generic.rs` | Generic helpers such as `unnest` and type-inspection functions: `bind_generic_function`, `bind_unnest`. |
| `function/geojson_copy.rs` | `FeatureLayout`, `feature`: rows as GeoJSON Features for `COPY ... (FORMAT GEOJSON)`. |
| `function/geometry.rs` | Casts to and from GEOMETRY and the core `ST_` functions: `geometry_cast`, `geometry_functions`. |
| `function/holistic.rs` | `Holistic`: aggregates that keep their rows (`string_agg`, `mode`, `median`, quantiles, `mad`, variance and moments, `entropy`, bit and bool aggregates, ...) and compute the result at the end. |
| `function/holistic_states.rs` | Builds, validates, combines and finalizes the serialized states of holistic aggregates: `from_rows`, `combine`, `finalize`. |
| `function/hyperloglog.rs` | `HyperLogLog`: the sketch of `approx_count_distinct`. |
| `function/icu/mod.rs` | The ICU extension's TIMESTAMPTZ functions and casts in the session's time zone. |
| `function/icu/calendared.rs` | TIMESTAMPTZ functions under a non-Gregorian `SET Calendar`: `extract`, `truncate_fields`, interval arithmetic. |
| `function/icu/casts.rs` | `icu_cast`, `local_cast`: casts between TIMESTAMPTZ and zone-less types through the session's local time. |
| `function/icu/functions.rs` | Typed kernels for TIMESTAMPTZ: `date_part`, `date_trunc`, `add`, `subtract`, with `Clock`. |
| `function/icu/calendar/mod.rs` | `Calendar` and `Field`: a calendar system plus time zone converting instants to fields; `create`, `available_types`. |
| `function/icu/calendar/field.rs` | `FieldCalendar` and the `System` trait: lazily computed fields and field resolution shared by all calendar systems. |
| `function/icu/calendar/{astronomy,grego}.rs` | Shared helpers: sun and moon positions (`Astronomer`) and proleptic Gregorian arithmetic (`Grego`). |
| `function/icu/calendar/{gregorian,japanese,chinese,coptic,hebrew,islamic,persian}.rs` | The calendar systems: Gregorian (with Buddhist, ROC, ISO 8601), Japanese, Chinese and Dangi, Coptic and Ethiopic, Hebrew, the Islamic variants, Persian and Indian. |
| `function/icu/calendar/baseline.rs` | Generated reference values for the calendar tests. |
| `function/icu/calendar/tests.rs` | Tests of the calendar systems against the reference values. |
| `function/icu/collation/mod.rs` | The ICU collations: a Unicode Collation Algorithm with CLDR tailorings for 140 locales, carried as data. |
| `function/icu/collation/collator.rs` | `Collator`, `Settings`, `Strength`, `CaseFirst`: builds the sort key of a string under a collation. |
| `function/icu/collation/data.rs` | Loads the zstd-compressed units of `collation_data.bin` into collation tables on first use. |
| `function/icu/collation/functions.rs` | `collation_functions`: `collate_<name>`, `icu_collate_<name>` and `icu_sort_key`. |
| `function/icu/collation/index.rs` | Where each unit of `collation_data.bin` lies, and the collations by name. |
| `function/icu/collation/normalizer.rs` | `Normalizer`: UTF-8 decoding and canonical decomposition for collation. |
| `function/json.rs` | The JSON type and functions: `Json` parsing, `Path`, `value_to_json`, `transform`, `json_type`. |
| `function/json_serialize.rs` | `json_serialize_sql`, `json_deserialize_sql`, `json_execute_serialized_sql`: statements as JSON and back. |
| `function/lists.rs` | List functions: `is_list_function`, `bind_list_function`. |
| `function/math.rs` | Math functions: `math_functions`, `bind_decimal_round`. |
| `function/nested.rs` | Functions that build and take apart nested values: `bind_nested_function`, `bind_struct_pack`. |
| `function/nested_casts.rs` | Casts of LIST, STRUCT, MAP, ARRAY and UNION values: `nested_cast`, `cast_value`. |
| `function/operators.rs` | Arithmetic operators `+ - * / // %` over numeric and DECIMAL types with overflow checks: `arithmetic_operators`. |
| `function/printf.rs` | `format` and `printf` (`format_callback`). |
| `function/regexp.rs` | Regular expression functions over the `regex` crate, byte-matching: `regexp_functions`. |
| `function/remap_struct.rs` | `remap_struct`: moves, renames and fills fields of a nested value to make a value of another type. |
| `function/std_heap.rs` | `push_heap`, `pop_heap`, `sort_heap`: the heap the top-N aggregates (`min(x, n)`, `arg_max(x, by, n)`) keep rows in. |
| `function/string_nested.rs` | Splits the VARCHAR text of a LIST, MAP or STRUCT into its parts. |
| `function/strings.rs` | String functions: `string_functions`; lengths count characters, `_grapheme` variants count graphemes. |
| `function/strptime.rs` | `StrpFormat`: parsing dates and times by a strftime format. |
| `function/tdigest.rs` | `TDigest` and `Centroid`: the merging t-digest behind `approx_quantile`. |
| `function/test_all_types.rs` | `test_all_types()`: the columns and values of the type-system test table (`TestColumn`). |
| `function/test_vector_types.rs` | `test_vector_types(...)`: test values as flat, constant, dictionary and sequence vectors (`test_vector_chunks`). |
| `function/time_casts.rs` | Casts between temporal types and from VARCHAR to temporal types, INTERVAL, UUID and BLOB: `temporal_cast`, `parse_date`. |
| `function/udf.rs` | Client-registered functions: `ScalarUdf`, `AggregateUdf`, `UserAggregate`, the `UserFunctions` registry and the copy-function trait `UserCopyTo`. |
| `function/variant.rs` | Casts from VARIANT and functions on it: `bind_variant_function`. |

### optimizer/

| File | What it does |
| --- | --- |
| `optimizer/mod.rs` | `optimize` and `OptimizerOptions`: runs the passes in order, each switchable with `disabled_optimizers`. |
| `optimizer/aggregate_reuse.rs` | `reuse`: an aggregate joined to a SEMI join over the same grouped aggregate takes that aggregate's states instead of rescanning. |
| `optimizer/aggregate_rewriter.rs` | `rewrite`: `avg` as `sum / count`, `sum(x + C)` as `sum(x) + C * count(x)`, ordered `list` as `list_sort(list(x))`. |
| `optimizer/build_side.rs` | `choose_build_sides`: swaps SEMI and ANTI joins so the smaller side is built. |
| `optimizer/common_aggregate.rs` | `optimize`: computes duplicate aggregates of one aggregate operator once. |
| `optimizer/common_subplan.rs` | `optimize`: runs repeated subplans once as a materialized CTE. |
| `optimizer/compressed_materialization.rs` | `compress`: narrows values before sorts and aggregates when statistics allow, restoring them above. |
| `optimizer/cse.rs` | `optimize`: common subexpressions of a projection or aggregate computed once in a projection below. |
| `optimizer/cte_filter_pusher.rs` | `push`: the OR of the filters on every scan of a CTE goes onto its definition. |
| `optimizer/cte_inlining.rs` | `inline`: inlines materialized CTEs read once or cheap to recompute. |
| `optimizer/deliminator.rs` | `deliminate`: removes the redundant join with `DelimGet` from flattened subqueries. |
| `optimizer/distribute.rs` | The distributed planner's pass: a distribution property on every operator and exchanges placed where an input lacks what its operator needs (split scans, two-phase aggregates, partitioned or broadcast joins, Top-N and LIMIT in each partition, gathers); for now in forced-exchange mode only, which chooses how each join runs at random (`PINTAILDB_FORCE_JOIN`). |
| `optimizer/distribute_cost.rs` | The distributed planner's cost model: the time and price of a plan on 1..N nodes from its estimates and the exchanges the pass places, and whether to distribute and on how many (`PINTAILDB_COST_MODEL`); its rates are unmeasured until a cluster runs |
| `optimizer/disjunctive_join.rs` | `rewrite`: a join on an OR of equalities as one hash join per equality over CTEs. |
| `optimizer/distinct_statistics.rs` | `DistinctState`, `table_column_distinct`: HyperLogLog distinct-count estimates of table columns for join ordering. |
| `optimizer/duplicate_groups.rs` | `remove`: drops duplicate or derivable GROUP BY expressions. |
| `optimizer/eager_aggregate.rs` | `try_execute`: answers ungrouped `count_star`/`min`/`max` from exact row-group statistics. |
| `optimizer/empty_result_pullup.rs` | `pull_up`: operators over empty inputs become empty results. |
| `optimizer/extract_pushdown.rs` | `push_down`: scans output only the STRUCT or VARIANT fields a query reads. |
| `optimizer/filter_combiner.rs` | `FilterCombiner`: equivalence sets and constant bounds that simplify and derive filters. |
| `optimizer/filter_pullup.rs` | `pull_up`: lifts filters above inner joins and cross products so pushdown can copy them to both sides. |
| `optimizer/filter_pushdown.rs` | `push_down`: moves filters as far down as possible and turns filtered cross products into joins. |
| `optimizer/grouping_sets.rs` | `optimize`: ROLLUP, CUBE and GROUPING SETS as a UNION ALL of per-set aggregates, cascading states where possible. |
| `optimizer/in_clause_rewriter.rs` | `rewrite`: large `IN (constants)` lists as a MARK join with the constants. |
| `optimizer/index_scan.rs` | `plan_index_scans`: uses an ART to fetch the rows matching a scan's filter when that is worth it. |
| `optimizer/join_elimination.rs` | `eliminate`: removes outer joins whose inner side is unread and cannot duplicate rows. |
| `optimizer/join_order.rs` | `reorder_joins`, `estimate_plan`: join ordering with DPhyp and a greedy fallback over cardinality estimates. |
| `optimizer/late_materialization.rs` | `optimize`: Top-N, LIMIT and SAMPLE read few columns plus `rowid`, then fetch the rest by a `rowid` SEMI join. |
| `optimizer/materialized_aggregate_reuse.rs` | Reads a grouped aggregate from a materialized CTE that already joins the same tables on the key. |
| `optimizer/monotone_preimage.rs` | `monotone_preimage`: `f(col) OP c` for monotone `f` as a range on `col`. |
| `optimizer/multi_stage_aggregate.rs` | `rewrite_distinct_aggregates`, `lower_mandatory_rewrites`: splits aggregates that need several stages (DISTINCT, frequency aggregates) into joined branches. |
| `optimizer/nested_statistics.rs` | `column_stats`: the statistics of LIST, ARRAY, MAP and STRUCT columns of a table and of what is in them, from typed vectors; `appended_stats`: those of every column of rows that were appended. |
| `optimizer/or_range_merge.rs` | `or_range_merge`: merges overlapping or adjacent ranges joined by OR. |
| `optimizer/outer_join_simplification.rs` | `simplify`: outer joins whose NULL rows are filtered become inner joins; `IS NULL` anti patterns become ANTI joins. |
| `optimizer/partial_aggregate_pushdown.rs` | `push_down`: pre-aggregates one or both sides of a join below it. |
| `optimizer/partitioned_execution.rs` | `optimize`: runs large aggregates, sorts and windows once per range of a column as a UNION ALL. |
| `optimizer/projection_placement.rs` | `place`, `expression_cost`: moves computed expressions above or below inner joins by cost. |
| `optimizer/projection_pullup.rs` | `pull_up`: lifts projections out of join runs so join ordering sees the joins together. |
| `optimizer/range_joins.rs` | `plan_range_joins`: moves non-equality comparisons into join conditions and picks hash, IE, piecewise merge or nested loop joins. |
| `optimizer/redundant_order_keys.rs` | `remove`: drops sort and partition keys determined by earlier keys or unique keys. |
| `optimizer/relation_statistics.rs` | `RelationStats`, `ColumnStats`, `DistinctCount`: row counts and column domains used for cardinality estimates. |
| `optimizer/remove_redundant_order.rs` | `remove`: drops ORDER BY whose order nothing above uses. |
| `optimizer/reorder_filter.rs` | `reorder_filters`: runs the cheapest filter expressions first. |
| `optimizer/rewriter.rs` | `rewrite_plan`: rules that simplify expressions without changing the plan's shape, plus `can_throw`. |
| `optimizer/row_number_rewriter.rs` | `rewrite`: `row_number() OVER ()` over an unfiltered table scan as the scan's `row_number` column. |
| `optimizer/sampling_pushdown.rs` | `push_down`: SYSTEM samples taken by the table scan. |
| `optimizer/scalar_aggregate_merger.rs` | `merge`: sibling ungrouped aggregates over the same table become one aggregate with FILTERs over one scan. |
| `optimizer/scalar_fn_pushdown.rs` | `push_down_scalar_functions`: `strlen`/`octet_length` of a Parquet column computed by the scan. |
| `optimizer/scan_filters.rs` | `push_into_scans`: single-column filters become scan table filters. |
| `optimizer/self_join_aggregate.rs` | `optimize`: a self-join on keys with `a.x <> b.x` as `GROUP BY K HAVING min(x) <> max(x)`. |
| `optimizer/statistics.rs` | `propagate_statistics`, `StatisticsMap`: column statistics through the plan, deciding comparisons and pruning filters ahead of time. |
| `optimizer/top_n.rs` | `push_limits`, `top_n`: LIMIT below projections and LIMIT over ORDER BY as Top-N. |
| `optimizer/topn_window_elimination.rs` | `optimize`: `row_number() <= k` per partition as a grouped `arg_min`/`arg_max` of `k` values plus UNNEST. |
| `optimizer/type_pushdown.rs` | `push_down_types`: casts of CSV columns done by the CSV scan. |
| `optimizer/unnest_rewriter.rs` | `rewrite`: a LATERAL subquery that only unnests outer columns as an UNNEST over the outer table. |
| `optimizer/unused_columns.rs` | `remove_unused_columns`: stops computing and scanning columns nothing reads. |
| `optimizer/variant_statistics.rs` | Statistics of VARIANT columns: shredding and typed-part statistics. |
| `optimizer/window_join_pushdown.rs` | `optimize`: moves a join below a window when it keeps partitions intact. |
| `optimizer/window_self_join.rs` | `optimize`: whole-partition window aggregates as a join with a grouped aggregate. |

### planner/

| File | What it does |
| --- | --- |
| `planner/mod.rs` | Declares the binder, bound expressions and logical plan modules. |
| `planner/expression.rs` | Bound expressions: `BoundExprKind`, `ColumnBinding`, `BoundOperator`, `BoundSubquery`, with resolved types, functions and casts. |
| `planner/logical.rs` | Logical operators: `LogicalOperatorKind`, `JoinAlgorithm`, `CteKey`, output types and column bindings of each operator. |
| `planner/collation.rs` | Collations (`nocase`, `noaccent`, `nfc`, ICU): `push_collation`, `apply_collations`, `CollationType`. |
| `planner/column_binding_resolver.rs` | `resolve_column_bindings`: column bindings into positions in each operator's input chunk. |
| `planner/delim_join_cte.rs` | `rewrite_delim_joins`: a flattened subquery's duplicate-eliminated join as materialized CTEs. |
| `planner/envelope.rs` | Envelopes of plan fragments: `cut` cuts the plan below a gather at its exchanges into copies of fragments, each with the contract of the exchange it writes and the build that wrote it; `Capabilities::check` refuses one of another build; `verify_cut` round-trips a cut. |
| `planner/fragment.rs` | Plan fragments in their native format: `write_fragment` and `read_fragment` (serde, postcard), with tables found by name, scalar functions by their overload or bound again from their children, and shared rows by id; `round_trip` checks a plan against its fragment (`PINTAILDB_VERIFY_FRAGMENTS`). |
| `planner/sql_export.rs` | `export_plan`, `export_query`: `EXPLAIN (SQL)`, SQL that computes what an optimized plan computes. |
| `planner/statement_names.rs` | `for_each_table_name`, `referenced_names`, `body_dependencies`: the table names a parsed statement refers to. |
| `planner/subquery.rs` | `flatten_subqueries`: correlated subqueries as duplicate-eliminated joins with `DelimGet`. |
| `planner/trigger_scope.rs` | `TriggerScope`, `TransitionTable`, `RowScope`: the transition tables and row a trigger body sees while it runs. |
| `planner/binder/mod.rs` | The binder: `BindContext`, `Binding`, `BoundStatement`, `SessionValues`; resolves names against the catalog and plans statements. |
| `planner/binder/statements.rs` | Binds SELECT (FROM, WHERE, select list, ORDER BY, LIMIT, DISTINCT), INSERT, CREATE TABLE and other statements. |
| `planner/binder/expression.rs` | Binds parsed expressions into bound expressions. |
| `planner/binder/alter.rs` | `BoundAlter`, `BoundTableAlter`: ALTER as a replacement entry with per-column row expressions. |
| `planner/binder/alter_fields.rs` | ALTER of STRUCT fields (also inside LIST and MAP), rewriting rows with `remap_struct`. |
| `planner/binder/autocomplete.rs` | Table functions `check_peg_parser`, `sql_tokenize` and `sql_auto_complete`. |
| `planner/binder/copy.rs` | `read_csv` and COPY (FROM as INSERT from a scan, TO a file); `reader_hive_columns`. |
| `planner/binder/create_index.rs` | Binds CREATE INDEX. |
| `planner/binder/external_resources.rs` | `ExternalResourceTables`, `ExternalResourceRows`: binds the external resource table functions. |
| `planner/binder/extract_names.rs` | `ExtractNames`: binds a statement only to collect the table names it reads, tolerating missing tables. |
| `planner/binder/generated.rs` | Generated columns: a reference binds the column's expression. |
| `planner/binder/index_key.rs` | `index_key(path, keys...)`: the ART key an index makes of key values. |
| `planner/binder/join.rs` | Binds JOIN, including USING and NATURAL via `UsingColumnSet`. |
| `planner/binder/json.rs` | Binds `read_json`, `read_ndjson`, `read_json_objects` and their `_auto` forms. |
| `planner/binder/json_plan.rs` | `json_serialize_plan`: plans a constant SQL text while binding and folds to the JSON document. |
| `planner/binder/lambda.rs` | `list_transform`, `list_filter`, `list_reduce`: binds lambda bodies and their captures. |
| `planner/binder/macros.rs` | Macro expansion: substitutes arguments into the macro body and binds the result. |
| `planner/binder/match_recognize.rs` | Binds MATCH_RECOGNIZE into slots and an input projection for the operator. |
| `planner/binder/merge.rs` | Binds MERGE INTO and its actions. |
| `planner/binder/on_conflict.rs` | Binds ON CONFLICT and INSERT OR REPLACE. |
| `planner/binder/parquet.rs` | Binds `read_parquet` and COPY with FORMAT PARQUET. |
| `planner/binder/pivot.rs` | PIVOT and UNPIVOT as filtered aggregates or a pivot operator over `list()` aggregates. |
| `planner/binder/read_pintaildb.rs` | `read_pintaildb`: attaches matching database files read-only and scans their union (`ForeignDatabase`). |
| `planner/binder/show.rs` | SHOW, DESCRIBE, SUMMARIZE and the `pintaildb_*` catalog listings as rows computed while binding. |
| `planner/binder/star.rs` | `*`, `COLUMNS(...)` and `*COLUMNS(...)` expansion in select lists. |
| `planner/binder/table_constraints.rs` | Binds the constraints of CREATE TABLE. |
| `planner/binder/table_functions.rs` | Table functions that bind as subqueries; `named_argument`. |
| `planner/binder/tpc.rs` | `tpch_queries`, `tpch_answers`, `tpcds_queries`, `tpcds_answers`; `TpcBenchmark`, `TpcGenerator`. |
| `planner/binder/user_functions.rs` | Binds calls of client-registered functions. |
| `planner/binder/window.rs` | Binds window expressions into a window operator after grouping. |

### storage/

| File | What it does |
| --- | --- |
| `storage/mod.rs` | The storage engine entry points: `load_database`, `create_database`, `is_database_file`, `has_log`, `takes_checkpoints`. |
| `storage/appended.rs` | `AppendedTable`, `AppendedPart`: a table made of a source, row groups written ahead of a checkpoint, and in-memory rows. |
| `storage/bitpacking.rs` | Bit-packing analysis and segmentation in groups of 2048 values (`Mode`, `Kind`, `Group`, `analyzed_size`, `segments`). |
| `storage/block_manager.rs` | `SingleFileBlockManager`, `MainHeader`, `DatabaseHeader`: the file's headers and checksummed blocks. |
| `storage/buffer_manager.rs` | `BufferManager`: caches file blocks in memory within the `BufferPool`, evicting unpinned blocks LRU. |
| `storage/buffer_pool.rs` | `BufferPool`, `BufferPoolReservation`, `EvictableCache`: the instance memory bounded by `memory_limit`, by `MemoryTag`. |
| `storage/checkpoint.rs` | `read_catalog`, `StoredCatalog`, `StoredTable`, `RowGroupPointer`: reads the catalog and row group locations of the last checkpoint. |
| `storage/checksum.rs` | `checksum` of blocks and headers. |
| `storage/column_scan.rs` | `ColumnReader`, `GroupReader`: reads a row group's columns a vector at a time from their segments. |
| `storage/compression.rs` | Segment decoders for each compression method, and the compression names and availability (`compression_of_name`, `compression_supports`). |
| `storage/dict_fsst_analyze.rs` | `final_analyze`: the size DICT_FSST estimates for a string column. |
| `storage/dict_fsst_compress.rs` | `compress`: writes DICT_FSST segments, FSST-encoding the dictionary when it pays. |
| `storage/encode.rs` | Segment encoders: `encode_rle`, `encode_roaring`, `encode_alp`, `encode_alprd`, `encode_old_dictionary`, `encode_old_fsst`, ... |
| `storage/encryption.rs` | Encrypted database files: `derive_key`, `Cipher`, `Version`, AES-256 GCM/CTR of blocks with nonce and tag. |
| `storage/external_file_cache.rs` | `CachedFile`, `CacheConfig`: caches byte ranges of read files (Parquet, remote files) in pool-managed blocks. |
| `storage/file_limits.rs` | `file_descriptor_limit`, `file_descriptor_share`: how many files the process may hold open. |
| `storage/file_lock.rs` | `FileLock`, `lock`: read or write locks on an open database file. |
| `storage/float_codecs.rs` | `scan_chimp`, `scan_patas`: decoders of Chimp and Patas FLOAT/DOUBLE segments in older files. |
| `storage/fsst.rs` | `SymbolTable`: FSST symbol table training and string compression. |
| `storage/index_data.rs` | `TableIndex`: builds the ARTs of a table's indexes from its rows when writing a checkpoint. |
| `storage/layered.rs` | `LayeredTable`, `Layer`: a file table whose columns are read from the source or held in memory after UPDATE, ALTER and DELETE. |
| `storage/log_writer.rs` | `WriteAheadLog`, `log_size`: makes commits durable by writing the catalog's differences as WAL records. |
| `storage/metadata.rs` | `MetaBlockPointer`, `MetadataChains`, `load_free_list`: chains of metadata sub-blocks. |
| `storage/old_string_analyze.rs` | `dictionary_final_analyze`, `fsst_final_analyze`: scores of the DICTIONARY and FSST string compressions of older files. |
| `storage/roaring.rs` | `final_analyze`: the size Roaring compression estimates for a validity or boolean column. |
| `storage/statistics.rs` | `read_statistics`, `BaseStatistics`, `StringBounds`: reads segment and column statistics from the file. |
| `storage/table_data.rs` | `DiskTable`: turns a stored table's row groups into chunks. |
| `storage/temporary_memory_manager.rs` | `TemporaryMemoryManager`, `TemporaryMemoryState`: divides `memory_limit` among operators that can spill. |
| `storage/unverified.rs` | `Unverified`, `check`: what `ATTACH ... (READ_ONLY, IGNORE_METADATA_CHECKSUMS)` read although its checksum was wrong, and the checks that stand in for it. |
| `storage/wal.rs` | `ReplayedLog`: reads the write-ahead log and applies committed changes. |
| `storage/writer.rs` | Writes checkpoints: `CheckpointOptions`, `write_ahead`, `encode_ahead`, catalog and table data into free blocks, then a new header. |
| `storage/serialization/mod.rs` | Reads the serialized objects of the file format: parsed expressions, query nodes, table references, constraints and `CreateInfo`. |
| `storage/serialization/generated.rs` | Generated readers of the serialization specs: `CreateInfo`, `ParseInfo`, `BlockPointer`, WAL records and more. |
| `storage/serialization/custom.rs` | Hand-written readers: `QualifiedName`, `CastExpression`, `FunctionExpression`, `LambdaExpression`, `WindowExpression`. |
| `storage/serialization/convert.rs` | Converts read objects into the parser's AST (`expression`, `query_node`, `select_statement`, `table_ref`, `constraint`). |
| `storage/serialization/to_stored.rs` | Converts the AST back into storable objects (`expression`, `query_node`, `create_info`, ...). |
| `storage/serialization/plan.rs` | `serialize_plan`, `PlanJsonOptions`: logical plans and bound expressions as JSON for `json_serialize_plan`. |
| `storage/serialization/verify.rs` | `select_statement`: checks a deserialized statement for missing children and impossible values. |
