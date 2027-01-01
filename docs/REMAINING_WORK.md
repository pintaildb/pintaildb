# Remaining work

What is still missing from the roadmap in [`RUST_PORT_PLAN.md`](../../RUST_PORT_PLAN.md) §6.
The test numbers come from [`STATUS.md`](STATUS.md): the corpus run of 2026-12-11 on main `0ed22f01`, at baseline
`d4eea3f208d`.

- Overall: 5942 of 6367 test files pass, 383 fail, 42 are skipped (**93.9%** of the 6325 that run), on 2026-12-11.
  The v1 target is ≥ 90%.
- Phases 0–11 have code, and their gates are met: all of `test/parquet` is at 88.4% (99 of 112, gate 80%).
  `sql/cte` is at 85.4% (88 of 103), over its 85% gate (before, it counted as met at 84%; see item 23).
  The failing-file counts in the items below are from the 2026-12-11 run unless an item gives another date.
- Phase 12 is partly done. Phase 13 is under way: item 45 is done, items 46–48 are in progress.
  Phase 14 has 49a–49c done.
- In git, the branches named "Phase 13"–"Phase 21" are rounds of fixes against the test suite.
  They are not the plan's Phase 13 (Performance) or Phase 14 (Extensions).

Each item gives the number of failing files in `test/` that it should fix, where known.

## Phase 11: File formats and I/O

- [ ] 1. COPY TO/FROM failures (`sql/copy`: 30 failing, 95.4% pass; target ≥ 85%)
  - [x] `PARTITION_BY` for CSV and JSON (Parquet had it), `PARTITION_BY *`, `PARTITIONED_BY` alias
  - [x] the `ORDER BY` option of COPY TO, and its checks against `USE_TMP_FILE` / `PER_THREAD_OUTPUT`
  - [x] `ORDER_BY` as C++ writes it: each run of buffered rows sorted (with its terms' collations) into a file of its
    own, with or without `PARTITION_BY`; `PRESERVE_ORDER` and `WRITE_EMPTY_FILE false` refused with it
  - [x] COPY as the body of a CTE, and a COPY of a query with one (see item 23)
  - [x] COPY over the file (or a WAL file) of an attached database refused; a prepared parameter as the file name,
    and parameters in COPY options, bound when the statement is executed
  - [x] `read_text` / `read_blob`, with hive partition columns
  - [x] the `filename`, `file_index`, `file_row_number` virtual columns of `read_csv`, `read_json`, `read_parquet`
  - [ ] `file_row_group_number` and the other Parquet-only virtual columns; `filename=1` name conflicts
  - [ ] `read_text` reads content even when only `filename`/`size` is selected, so binary files fail
  - [x] `APPEND`, `HIVE_FILE_PATTERN`, `PARTITION_PATH` (with `hive_partition_component`), `RETURN_STATS`
  - [x] `partitioned_write_max_open_files` and `partitioned_write_flush_threshold`: rows buffered by partition
  - [x] COPY `FORMAT BLOB`; a file extension no COPY function has (`.tbl`) is CSV; reading and writing zstd
  - [x] `read_single_csv_file` / `read_single_parquet_file`
  - [x] hive partitions as C++ finds them: keys as a set and sorted, values unescaped, `hive_types`,
    `hive_types_autocast`, a partition that is also a column of a Parquet file overrides it
  - [ ] `RETURN_STATS` of VARIANT columns, and with `SHREDDING`
  - [x] gzip output: miniz writes a stored block for tiny inputs, so a 3-byte file is 26 bytes (`stored_if_expanded`
    in `execution/gzip_writer.rs`). C++ main writes 23 with its own encoder: item 68
  - [ ] streamed reads of compressed CSV (`compressed_read_size`); `read_csv`'s `schema` option
  - [x] schema discovery over up to `files_to_sniff` files (`MergeSchemas`), empty files and one-row files in a glob,
    the column mapper's error with hive partitions or `filename`, `dtypes` with `union_by_name`, `filename=1`,
    deduplicated header names in COPY TO, C++'s maximum line size (2,000,000, or the buffer size) and its errors
  - [x] `TypePushdown` of casts into the CSV scan, with the projection `ResolveInputProjection` puts over an INSERT's query
  - [ ] `TypePushdown` into Parquet scans; trivial projections C++ removes (`optimizer/pushdown/csv_type_pushdown`)
  - [x] `enable_external_access`, `allowed_paths` and `allowed_directories`: checked where the binder takes a path
    (readers, table functions of extensions, `glob`, COPY, ATTACH), EXPORT / IMPORT, the profiler's output, LOAD and
    INSTALL, `temp_directory`; and again where a statement opens, lists or looks up a file to read it
  - [ ] the checks C++'s opener file system makes elsewhere: secrets, `home_directory`
  - [x] a name that says the file is compressed in a way nothing here reads (`.bz2`, `.xz`, `.zip`, ...) is an error;
    `glob` of a list of patterns, `\` as a separator, a file whose name has glob characters in it
  - [x] the agreement of `columns` with `types`, unnamed after named arguments, subqueries, aggregates and windows
    in table function arguments; rejects-table lines made valid UTF-8 as `Utf8Proc::MakeValid` does
  - [x] `table_function_identifier_conversion` (warning, error or silent), COPY column lists exempt; `{uuidv7}` in
    `filename_pattern`; typed COPY options refused without a value; the `query_tree` profile written to
    `profiling_output` (phase 525)
  - [ ] the other CSV sniffer, rejects-table and error-message differences (`sql/copy/csv`, 2026-12-12):
    - `test_comment_midline`: the sniffer picks no quote for `mid_line_quote.csv` where C++ picks `"`; candidate
      ranking (`AnalyzeDialectCandidate`, `AreCommentsAcceptable`) matches C++ line for line, the difference is
      still to find
    - errors that come from C++'s parallel buffer boundaries, which this reader does not have (it reads each file in
      order): `test_validator`, `test_parallel_nullpadding`, `test_parallel_error_messages`, `afl/test_fuzz_4329`
      (a line over `buffer_size`), `code_cov/csv_exact_buffer_size` (a line exactly at the end of a buffer)
  - [ ] Parquet: encryption (`PRAGMA add_parquet_key`, `encryption_config`, `debug_use_openssl`: 6 files);
    bloom filters of INTERVAL columns and coalesced reads; DECIMAL wider than 76 digits read as DOUBLE
    (`bigdecimal`); deep VARIANT values written without recursing; `row_group_size_bytes` of wide rows; the
    estimate from file sizes with a given `schema`; the batch exchange of COPY in EXPLAIN; min/max from the footer
    statistics instead of a scan (`parquet_stats`); `test_aws_files`; the adaptive filter carried across files
  - [x] COPY: `PER_THREAD_OUTPUT` writes a file per thread (the chunks go to them in turn); `USE_TMP_FILE false`
    opens and empties the file before the query runs (`begin_sink`, C++'s `GetGlobalSinkState`) (phase 525)
  - [ ] `return_stats:180`: `ROW_GROUP_SIZE 1` over a UNION of three one-row SELECTs gives C++ three row groups, as
    each branch is a pipeline of its own with its own chunks; our UNION gathers small inputs into full chunks
    (`ordered_rows.rs`, on purpose, for what reads them), so the copy sees one chunk and writes one row group
- [ ] 2. JSON: `read_json`/`read_json_auto`, the JSON type, JSON functions (`sql/json`: 5 failing, phase 546)
  - [x] VALUES lists of serialized statements checked as C++ binds them (lengths, incomplete expected types);
    UNION constants of serialized statements; MAP entries and STRUCT children checked; a `dateformat` or
    `timestampformat` that does not parse refused when `read_json` is bound; TIMESTAMPTZ_NS and MAP keys formatted
    in COPY TO JSON; a list given to `write_partition_columns` refused (phase 546)
  - [ ] what the 5 still need: `json_geometry_format` (the setting has to reach `to_json`), nested UNNEST of
    `json_each` with ordinality, the external file cache of remote JSON, the memory limit of `read_json`
  - [x] `json_normalize`, `json_deep_merge`, `json_merge_patch_diff`
  - [x] `json_each` / `json_tree`, with columns as arguments (LATERAL) and the hidden `json`, `root`, `rowid`
  - [x] escaped quotes and backslashes in quoted JSON path keys; no wildcards in `json_set`/`json_remove`/...
  - [x] documents nested to any depth: parsing, writing, copying, comparing and dropping a `Json` take no stack per
    level, nor do `json_merge_patch`, `json_deep_merge`, `json_merge_patch_diff`, `json_normalize`, `json_strip_nulls`
  - [x] `json_set`/`json_insert`/`json_replace` as `ModifyDocumentElements`: positions up to the end of an array, the
    missing containers on the way made only if the value goes in; malformed values are errors
  - [x] `read_json_objects` gives each record's bytes as they are; strings are UUIDs only in the strict form
  - [x] numbers as yyjson reads them: integers beyond 64 bits and overflowing reals kept as text (`BIGNUM_AS_RAW`),
    every number as text where a DECIMAL reads them (`NUMBER_AS_RAW`), read again for the other columns
  - [x] JSON to UNION and BLOB; `JSON[]` written as its documents; empty objects are `MAP(VARCHAR, JSON)` (or JSON
    with `map_inference_threshold = -1`)
  - [x] `read_json` errors as C++'s reader: transform errors with file, record and hint; the array format's errors of
    the file; with `ignore_errors` a broken line is a row of NULLs, elsewhere it is still an error
  - [x] COPY (FORMAT JSON) options checked as `GetSingleJSONCopyValue` does; column types that don't parse suggest some
  - [x] `json_serialize_sql` / `json_deserialize_sql` / `json_execute_serialized_sql` (and its PRAGMA): the serializer of the
    file format has a JSON mode (`JsonSerializer`/`JsonDeserializer`: properties by name, enums by their `EnumUtil`
    names, nulls/empties/defaults left out as asked); C++'s `VerifyDeserialized` checks, the type and value checks of
    `LogicalType::Deserialize`/`Value::Deserialize`, no POINTERs, a nesting limit of 256
  - [x] each conjunct of a filter's AND sees only the rows the ones before it kept (`SelectAnd`)
  - [ ] `json_serialize_plan`: needs a serializer of logical plans
  - [ ] VALUES lists with expected types (`ExpressionListRef.expected_types`), UNION constants from serialized values
  - [ ] GeoJSON (`read_json` geojson, `ST_AsGeoJSON`, `json_geometry_format`): needs the GEOMETRY type
  - [x] `json_group_object`/`json_group_array` as window functions (`UnfoldWindowMacroExpression`)
  - [x] `case_insensitive_keys`, duplicate keys as errors, `RemoveDuplicateStructKeys`, keys that differ in case made
    unique column names; `read_single_json_file`; the format detected from the first line (`DetectFormatAndRecordType`)
  - [ ] map inference (`map_inference_threshold`, `field_appearance_threshold`): objects with many or inconsistent keys
- [ ] 3. Parquet reader/writer: missing types, filter pushdown, delta encoding (all of `test/parquet`: 13 of 112 failing, 88.4%; gate 80%)
  - [x] `utf8_validation` (`strict`, `replace`, `ignore`): strings read as bytes and repaired, their bounds not used;
    exact VARCHAR bounds that are not UTF-8 ignored; `decode(BLOB, error_option)`
  - [x] TIME values outside a day are errors, TIMETZ wraps into the day; INT96 timestamps read as microseconds (no
    overflow before 1677); INTERVALs read with their months; UNKNOWN-annotated columns are `"NULL"`
  - [x] `parquet_metadata`: encodings in file order, deprecated and current bounds apart, TIME(NANOS) bounds;
    `parquet_schema`'s `pintaildb_type`; `parquet_full_metadata`; invalid DECIMAL precision/scale errors as C++
  - [x] COPY ... FROM passes reader options on and reads into the table's types, with C++'s count and cast
    errors; multi-file cast errors as C++; VARCHAR read as BLOB by its bytes (`union_by_name`)
  - [x] `allow_empty`; `schema` turns off hive detection; hive columns that are file columns aren't cast from it;
    unknown COPY options of Parquet and CSV with C++'s suggestions; signed zeros apart in dictionaries
  - [ ] INT96 out of range (the crate wraps), `timestamp_ns` saturation, legacy `ConvertedType` 24, recursive
    `UNNEST` of structs (`metadata_full`), `WITH ORDINALITY`
  - [x] `stats()` of Parquet VARCHAR / BLOB columns: string statistics from the footers (exact bounds, a constant's
    lengths), unknown ones where none; JSON the file marks as such keeps them under a repairing `utf8_validation`
  - [ ] float statistics of Parquet columns by `nan_count` and `can_have_nan` (`parquet_stats_function`,
    `parquet_nan_setting`)
  - [x] `parquet_metadata` stats in the column's C++ baseline type (decimals, UUID, TIMETZ, INT96, blobs; NULL for infinities and out-of-range values)
  - [x] `int96_as` (`timestamp` by default, `timestamp_ns`, `struct`)
  - [x] the native Parquet writer (`execution/parquet_writer`): the C++ baseline's encodings, dictionaries, pages, statistics, bloom filters and footer, written with our own Thrift; TIMETZ as TIME in UTC
  - [x] NOT NULL columns (by the optimizer's statistics) written REQUIRED; uncompressed sizes now match C++ byte for byte
  - [x] fallback bloom filters (sortedness, distinct estimate, 64 MiB budget, folding), interval bloom hashes, `parquet_bloom_probe`
  - [x] the page index (`write_page_index`), and `parquet_page_index` / the index columns of `parquet_metadata`
  - [x] `FILE_SIZE_BYTES`, `ROW_GROUPS_PER_FILE`, `PER_THREAD_OUTPUT`, `RETURN_FILES`, `WRITE_EMPTY_FILE`, `FIELD_IDS`, TUPLE columns
  - [x] `RETURN_STATS`: the stats unifiers of the writer, nested and NaN counts, a VARIANT `extra_info`
  - [x] `read_parquet(..., schema)`: by field id or name, defaults, nested STRUCT/LIST/MAP children
  - [x] only the columns a query reads are decoded (projection pushdown into the scan)
  - [x] statistics of Parquet scans from the footers (bounds where exact; not floats, INT96, deprecated bounds)
  - [x] C++'s errors for corrupt files (footer length, short decompression, RLE widths, DBP miniblocks, ...)
  - [x] `TIME(NANOS)` reads as `TIME_NS`; Thrift texts of logical types in `parquet_schema`
  - [x] VARIANT columns: reading the binary encoding and shredded `typed_value`s, writing with auto-shredding and
    `SHREDDING`, `variant_to_parquet_variant` / `variant_bytes_to_variant`
  - [ ] encryption, UNION and GEOMETRY columns
  - [ ] rotation inside partitions groups rows into files differently from C++ (`partitioned_file_rotation`)
  - [x] reading a directory path, as `FALLBACK_GLOB` globs `dir/**/*.ext` (also for CSV and JSON)
  - [x] filters pushed into the scan (`table_filters`), run as each batch is read; row groups their statistics
    or bloom filters rule out are skipped (the zone map checks of tables), shown as `Row Groups Scanned` in EXPLAIN
    ANALYZE; the scan shown as C++'s `PhysicalTableScan` (`Function`, `Projections`, `Filters`); its estimate
    from the footers (`GetCardinality`)
  - [x] hive partitions and file names pruned before the scan (`ApplyFiltersToFileList`): `File Filters`,
    `Scanning Files`
  - [ ] reader side: pruning by page indexes and by bloom filters of nested values, filters through functions with
    statistics of their own (`list_contains`, `map_extract`, ...), `bound_schema` (needs struct field
    projection and `EXPLAIN (SQL)`), `maximum_files_for_stats`; the same pushdown into CSV and JSON scans
  - [ ] corrupt files C++ rejects that the crate reads (INT96 out of range, WKB types, page index row counts)
  - [ ] prefetch / read-ahead metrics and EXPLAIN shapes of Parquet scans (~20 files)
  - [x] duplicate column names (`_1`, `_2`, ... when read, deduplicated when written) and nameless columns (`C0`, ...)
  - [ ] `write_timestamp_as_int96`, `parquet_metadata` logical type names (`Float16Type()`)
- [ ] 4. Parquet VARIANT, including shredding (`parquet/variant`: 2 failing, 95.7%)
  - [x] reading, writing, auto-shredding, the `SHREDDING` option, VARIANT to JSON
  - [ ] the key dictionary in insertion order (`VariantNode` keeps keys sorted, so bytes differ from C++)
  - [x] `vector_type`, VARIANT ordering and comparison (`variant_comparator`)
  - [x] `debug_delta_only_variant_encoding_enabled` reads false and can't be set; the `PARQUET_VARIANT` type
    (phase 546)
  - [ ] `stats()` of VARIANT, `vector_type` of shredded and unnested vectors as C++ has them, case-sensitive shredded
    extraction
- [ ] 5. `EXPORT DATABASE` / `IMPORT DATABASE` (`sql/export`: all 28 pass, phase 544)
  - [x] a COPY of each table, `schema.sql` and `load.sql` as C++ writes them, IMPORT of the two, an attached source database
  - [x] macro dependencies: a table whose generated column calls a macro keeps DROP MACRO from dropping it, and goes
    with it under CASCADE (`export_generated_columns`, phase 544)
  - [x] HUGEINT and UHUGEINT written as VARCHAR to Parquet, as `ParquetWriteSelect` does for an EXPORT
  - [ ] UNION columns in Parquet
- [ ] 6. `COPY FROM DATABASE` (`sql/copy_database`: 11 of 12 pass)
  - [x] `(SCHEMA)`, `(DATA)` and `PRAGMA copy_database`, read in one database and appended in the other
  - [x] `(SCHEMA)` copies the state of each sequence; DROP SEQUENCE finds tables of other schemas whose DEFAULT
    uses it; a name that is both a schema of this database and another database is ambiguous (phase 544)
  - [ ] a DEFAULT on a sequence of another database refused at commit (`copy_table_with_sequence`:94), which needs
    dependencies across catalogs
- [x] 7. MultiFileReader: hive partitioning, `union_by_name`, filename column (`sql/multi_file`: all 4 pass)
  - [x] the `schema` option for `read_csv` and `read_json`: each file mapped onto the schema by its own column names
    (phase 519); files given as STRUCTs (or VARIANTs) taken as they are, not globbed, by every reader and `glob`,
    with their known options checked as C++ reads them back; `footer_size` checked against the file's footer, and
    `encryption_key` refused for a file that is not encrypted; `file_row_number` refused by CSV and JSON
- [x] 8. GeoParquet (`geoparquet`: all 8 pass)

## Phase 9: Storage engine

- [ ] 9. Remaining storage failures (`sql/storage`: 30 failing, 95.1%; target ≥ 85%)
  - [x] files in older storage versions: `ATTACH (STORAGE_VERSION ...)`, `storage_compatibility_version`, the
    header numbers, C++'s version gates in the generated and hand-written serializers, compressions by version
  - [x] DICTIONARY and FSST segments for files before v1.3.0; reading and writing ZSTD segments
  - [x] compression chosen as `DetectBestCompressionMethod` does, by the `final_analyze` score of each method in
    C++'s order (UNCOMPRESSED, RLE, BITPACKING, ROARING for validity and booleans), logged as C++ logs it;
    bitpacking with all of C++'s modes (CONSTANT_DELTA, DELTA_FOR) and types (BOOL, HUGEINT, UHUGEINT)
  - [x] strings from v1.3.0 on: UNCOMPRESSED, ZSTD and DICT_FSST by their scores (a port of DictFSSTAnalyzeState),
    and EMPTY validity where DICT_FSST covers the NULLs
  - [x] DICT_FSST segments as C++ fills them (`DictFSSTCompressionState`: a plain dictionary until the block is
    full, then FSST encoded if that saves enough, without indices where all strings are unique), with libfsst
    ported exactly (the sample, `buildSymbolTable` with its counters, `finalize`, `compressBulk`): segments are
    those of C++ byte for byte, but for a padding byte C++ leaves as it was
  - [x] before v1.3.0, UNCOMPRESSED, DICTIONARY, FSST and (from v1.2.0) ZSTD by their `final_analyze` scores:
    DICTIONARY's as C++ simulates its segments, FSST's as its random sampling of a quarter of the vectors gives
    it on average (C++ itself differs from run to run there)
  - [ ] the analyze of ALP and ALPRD (scored by their encoded size)
  - [x] blocks as C++ hands them out at a checkpoint: metadata sub-blocks the lowest free first, in the file's
    metadata blocks before new ones (`MetadataManager::AllocateHandle`), those the last checkpoint took freed
    unless kept (`MarkBlocksAsModified`, `ClearModifiedBlocks`), the free list's room taken as
    `GetFreeListBlocks` does; an unchanged table keeps its metadata whole (`WriteUnchangedTable`); deletes in
    a writer of their own and kept when they didn't change, as `ValidityMask::Write` packs them; segments into
    the fullest partly filled block they fit (`PartialBlockManager`)
  - [x] large appends written ahead of a checkpoint (`OptimisticDataWriter`): an INSERT, COPY or CREATE TABLE AS
    writes its row groups to blocks as they fill, five at a time a column at a time, into blocks that get their
    ids as they fill and stay open between those writes until the commit (`APPEND_TO_TABLE`), and keeps only
    the rest in memory; the commit writes the rest of a bulk append the same way and logs where its row groups
    are (`ROW_GROUP_DATA`). A table is then its rows in the file, those row groups and rows in memory, one after
    another (`AppendedTable`), read where they are; an append to a table in a file doesn't read its rows. A
    checkpoint keeps the row groups' blocks, under a DELETE too, and a replay keeps those of a log of C++ in
    theirs (`MarkBlockAsUsed`). An append of 80M rows takes 90MB rather than refusing to keep more than 2 GiB.
    `enable_optimistic_write` turns it off. Not for tables with a key or an index, nor in an explicit
    transaction, whose appends go in at the commit
  - [x] a one-row VARCHAR column is UNCOMPRESSED, as the baseline scores it (DICT_FSST's analyze charges a segment
    as the partial block manager stores it, 48 bytes against 9 for one 5-byte string). The 2.0.0 release
    (`d54cbbe3df`) stores it as DICT_FSST: its analyze predates that change (`1ed7c0e2b03`, `9cd38959030`)
  - [x] the ART layouts of files before v2.0.0, in checkpoints and the WAL: from v1.2.0 the current nodes with
    the 264-byte `Node256Leaf` (`GetNode256LeafSegmentSize`), before it `ART::TransformToDeprecated` (chains of
    `Leaf` of 4 row ids, 15-byte prefixes, 6 allocators); the `storage_version` option is the file's
  - [x] dense row id rewriting of files before v2.0.0: row groups without rows go and the ids after them move
    up, unless indexes keep the ids (`KEEP_ROW_IDS`: then only the trailing ones go)
  - [x] GEOMETRY in files and logs before v1.5.0: the spatial extension's BLOB format and type, the keys of
    an index of one (`ART::ConvertKeyInput`), the `storage_version` each index keeps, and no vacuum remap of an
    index with such keys (`KEEP_ROW_IDS`)
  - [x] ATTACH's and the setting `vacuum_rebuild_indexes`: indexes of tables up to that many rows are built
    again after a vacuum that moves their rows (`VacuumIndexStrategy::REBUILD`)
  - [x] `storage.total_vacuum_time` of the checkpoint profiling; under `KEEP_ROW_IDS` row groups without deletes
    whose ids follow each other still come together
  - [x] unshredded VARIANT columns, in the file and the WAL
  - [x] shredded VARIANT columns: read from files C++ writes, and written at a checkpoint by
    `variant_minimum_shredding_size` and `force_variant_shredding`, with the type inferred as C++ does (object fields
    in name order where C++ has its hash order) and the statistics of the typed part
  - [x] `stats()` of a VARIANT: its shredding state and the statistics of the typed part, from files, through
    casts to and from VARIANT and `variant_extract`; row groups merge their typed parts (`MergeShredding`), and
    one a checkpoint leaves as it is keeps how it was shredded
  - [x] pushdown extract into table and parquet scans: fields of STRUCT and VARIANT columns read only through
    extracts (and casts of them) are columns of the scan (`s.y.z` in EXPLAIN), also in SQL export
  - [x] reading a pushed field of a VARIANT by keys from the typed part of the row groups that have it there,
    in parallel, serial and filtered scans of a file (7-10x faster over 1M rows)
  - [x] the statistics of the pushed fields, those of their extracts, for compressed materialization
  - [x] `SHREDDED_VECTOR`: what a scan reads of a shredded VARIANT row group or Parquet column
  - [x] the statistics of the unshredded part, a row group the checkpoint does not shred as `UNINITIALIZED`
    (which merges into what the others are), and the row groups a delete emptied dropped in files before
    v2.0.0, the rows after them taking new ids where no index keeps them
  - [x] Patas and Chimp segments of the files before v0.9, with C++'s checks of damaged ones
  - [ ] shredded GEOMETRY columns, `read_pintaildb` (8)
  - [x] list-length statistics: the shortest, longest and total length of a table's lists, kept through appends,
    checkpoints (v2.1.0, with the lists' `ListPersistentColumnData`) and WAL replay; checkpoints write v2.1.0 when
    asked; a table's statistics keep those of what is in its nested columns
  - [ ] string statistics for `stats()` from database files, per-column `USING COMPRESSION`
  - [x] phase 531: the file truncated after a checkpoint to the blocks before its trailing free ones
    (`SingleFileBlockManager::Truncate`); whole vectors of one RLE run scanned as constant vectors
    (`CanEmitConstantVector`); `force_compression='roaring'` on BOOLEAN before v1.5.0 leaves UNCOMPRESSED; VARIANT
    refused as an index key; overflow string and ZSTD page blocks counted as `OVERFLOW_STRINGS`, and their ids in
    `segment_info`; `storage.wal_replay_entry_count` counts every entry, as C++ does
  - [ ] the rest of `sql/storage` (23 failing, 2026-12-12), by cause:
    - the buffer manager and temporary files: `buffer_manager_temp_dir`, `evict_unpinned_without_temp_directory`,
      `temp_directory/*` (5), `encryption/temp_files/*` (2), `commit_out_of_memory_reverts_append`,
      `update_out_of_memory_statistics`, `attach_autocheckpoint_in_memory`: C++'s errors when the memory limit is
      reached without a place to spill, and its encrypted temporary files
    - prefetching through a pool of its own (`prefetch/*`, 4): `async_native_scan_*`, `prefetch_run_size_cap`
    - blocks a checkpoint writes stay in memory, tagged `BASE_TABLE`, and an index read after a restart tagged
      `ART_INDEX` (`test_persistent_block_memory_tags`): here a checkpoint drops what it wrote from the cache
    - segment and row group layout: `adaptive_segment_allocation` (`initial_column_segment_size`),
      `compact_block_size/insertion_order_odd_batches` (segments of 16 KiB blocks),
      `indexed_table_delete_insert_fragmentation` (appends into row groups a delete thinned),
      `partial_blocks/in_memory_checkpoint_publication` (row ids remapped in compressed in-memory databases)
    - `legacy_named_arguments_upgrade`: a view of v1.x with names its functions don't declare (`sum(x := c)`) is
      bound by position, but COPY FROM DATABASE makes views again from their SQL, which loses that they are legacy
      calls; C++ copies the parsed views
    - `variant_comparator_stats`: statistics of `variant_comparator` over shredded VARIANTs
  - [x] shredded VARIANT columns in the file: read and written as C++ does (`variant_minimum_shredding_size`,
    `force_variant_shredding`, the type the values suggest), with their statistics
  - [x] GEOMETRY in a VARIANT; `vector_type` of a shredded scan (SHREDDED_VECTOR); `stats()` of a VARIANT column:
    its validity and `shredding_state`
  - [x] the statistics of the shredded part in `stats()` (`fully_shredded`, `partially_shredded`), merged across
    row groups as `MergeShredding` does, also of casts to VARIANT, of casts of a VARIANT, and through extracts;
    nested (STRUCT, LIST, ARRAY) child statistics in the file; the empty bounds of an all-NULL numeric segment,
    which C++ scans a constant segment with
  - [ ] of shredded VARIANTs: pushdown of extracts into the shredded part; C++'s order of the fields of a shredded
    object (that of an `unordered_map`); shredded GEOMETRY
  - [x] of shredded VARIANTs: pushdown of extracts into the shredded part; shredded GEOMETRY (typed, with its
    extent; written to Parquet it errors, as in C++)
  - [ ] the key order of VARIANT objects (`parquet/variant/variant_object_key_order`): a C++ VARIANT row keeps one
    key slot per field of an object, in the order the objects are opened (`json_to_variant.hpp`: an object
    reserves its slots, its keys in document order, when it is converted; `{"z":[{"c":..,"b":..}],"a":{"y":..,
    "x":..},"empty":{}}` has `z, a, empty, c, b, y, x`). `variant_to_parquet_variant` writes those slots as the
    dictionary and sorts only the field ids of each object by name (`parquet_variant_encoding.cpp`). pintail sorts
    the keys of an object as it builds it (`VariantNode::Object`) and stores them sorted and once each, so the
    order is gone: a format change, where each object keeps the order of its keys, set by the conversions from
    JSON and STRUCT and by the readers of database files and Parquet, and used by their writers
  - [x] extracts of fields (`struct_extract`) and VARIANT keys (`variant_extract`), cast or not, pushed into table
    and Parquet scans (`ColumnIndex::IsPushdownExtract`), through the projections that pass a column on; EXPLAIN
    shows `s.a`. Not under TRY for a CAST, nor below a window
  - [x] a pushed down path of keys of a shredded VARIANT in a database file is read from its shredded part alone,
    where every value of a row group is there or the key is missing (otherwise the column, then the extracts)
  - [x] filters on a path of a VARIANT in a scan read the path's column (`PushdownExtract` of table filters), and
    row groups are left out by the statistics of a path that is fully shredded all the way, cast to the filter's
    type (`VariantStats::PushdownExtract`)
  - [x] a path whose values are partly in the unshredded part (`VariantStats::PushdownExtract` in the scan); late
    materialization (`LateMaterialization`: a TopN, LIMIT or SAMPLE over a table scan becomes a SEMI join on the
    row ID, with optional filters on the copy); pushed paths of a Parquet scan in SQL export
  - [ ] late materialization of a scan whose paths are pushed (`pushdown_extract_reapplied`): main runs the
    pushdown extract after `LATE_MATERIALIZATION`, where C++ runs it before, so a scan that only needs a path of a
    column looks to need all of it. Running it first needs main's late materialization to take the pushed paths
    (their types, and those of the copy of the scan)
  - [x] Parquet's shredded paths: a pushed down path that a file has all of in its `typed_value`, of the type it is
    cast to, is read from there alone (`CreateVariantTypedValuePushdown`); row groups are left out by the
    statistics of a path of a VARIANT, by key or by index, cast to the filter's type (`ExpressionFilter::
    CheckStatistics` through `VariantExtractPropagateStats`)
  - [x] late materialization of Parquet scans, on `file_index` and `file_row_number` (`ParquetGetRowIdColumns`)
  - [x] a crash between the end of a checkpoint and the removal of its log: a log that its marker says is in the
    file goes on open (`IsCheckpointClean`), and the checkpoint of a replayed log marks it where what it committed
    ends, before the new header goes in
  - [x] a checkpoint keeps the row groups whose rows are as the last one left them
    (`REUSE_EXISTING_ROW_GROUP_METADATA`): their column metadata, blocks and statistics stay, and only the row group
    and its deletes are written again. Whether rows changed is found by comparing them with the file's.
  - [x] columns load when something reads them (`RowGroup::is_loaded`, `LoadColumn`), and `pragma_storage_info`'s
    `loaded_segments_only` lists only those; a checkpoint leaves loaded what it wrote and what a kept row group had
  - [x] `PARTIALLY_REUSE_COLUMN_METADATA` (from v2.0.0, or v1.4.0 with `force_column_metadata_reuse`): a row group
    says which metadata blocks each column takes (`PerColumnMetadataBlocks`), and a checkpoint writes again only
    the columns whose values changed; an ALTER keeps the columns it leaves as they were (ADD, DROP, ALTER TYPE).
    Before v2.0.0 a row group lists the blocks of all its columns together (`extra_metadata_blocks`).
  - [x] ALTER TABLE in the WAL (`ALTER_INFO`, `WriteAlter` and `ReplayAlter`): ADD, DROP and RENAME COLUMN, ALTER
    TYPE, SET and DROP DEFAULT and NOT NULL, RENAME TO are read, and an ALTER of a column is logged as such unless
    the transaction changed the rows first, the table has indexes, or an ALTER TYPE gives the rows new ids; a replay
    keeps the ids the log has the rows under. SET DEFAULT keeps the text of the default too.
  - [x] columns that stay in the file through UPDATE and ALTER (`LayeredTable`): an UPDATE in place of a table in a
    file reads and changes only its columns in the row groups it updates, and ADD, DROP and ALTER TYPE COLUMN only
    compute the column they make; a commit takes the table's columns as they are, the log reads only the updated
    columns, and a checkpoint writes the columns in memory and keeps the others unread. An UPDATE with RETURNING,
    of a table with a CHECK or that a foreign key references, and an ALTER that checks the rows read the table.
  - [x] DELETE of a table in a file (`DataTable::Delete`): the rows go from which rows of each row group are left,
    and nothing but the columns of the WHERE is read; a later UPDATE or ALTER keeps that, a commit and the log
    take the ids, a replay of deletes leaves the rows in the file too, and a checkpoint keeps the columns and
    writes the deletes. A DELETE with RETURNING, of a table with a key or an index, or that a foreign key
    references reads the table.
    columns, `read_pintaildb` (8)
  - [x] string statistics for `stats()`: a minimum length too long to keep is left out, a checkpoint leaves a table the
    statistics it computed until the file is opened again (a file before v2.0.0 keeps 8 bytes of a string bound),
    and Parquet strings have the bounds of the file
  - [x] list-length statistics (`ListStatsData`): the shortest, longest and total of a column's lists, in a row
    group's column (`ListPersistentColumnData`) and the table's statistics from v2.1.0, which checkpoints now write;
    `length` of lists all as long is a `constant_or_null`, `list_concat`, `flatten`, list constants and ARRAY to
    LIST casts give their lengths, and joins, cross products and UNNEST drop the totals of strings and lists
    (`ResetAdditiveStatistics`)
  - [x] per-column `USING COMPRESSION`: CREATE TABLE refuses methods the file's storage version has no more or not
    yet and those that can't store the column's type (`VerifyCompressionType`), ADD COLUMN keeps one unchecked,
    the catalog, the log and `sql` keep it, and a checkpoint stores the column, its validity and children with
    only that method and UNCOMPRESSED in place of `force_compression` (`ColumnCheckpointInfo::GetCompressionType`)
  - [x] `disabled_compression_methods`: a checkpoint leaves the methods out of what it chooses from, for every type,
    before `force_compression` is looked up (`CompressionFunctionSet::GetCompressionFunctions`); the setting reads
    back in the order of `CompressionType` (`RLE,Dictionary`)
  - [x] `read_pintaildb` and the replacement scan of `.db` files; `enable_view_dependencies` (DROP ... CASCADE,
    refused DROP and ALTER, CREATE OR REPLACE of a view that reads itself)
  - [ ] `vector_type` (~20 files) reports engine internals pintail does not model
  - [x] `pintaildb_memory()`: C++'s columns and a row per `MemoryTag`, volatile so common subplans do not share it;
    pintail does not account memory by tag, so every row reports 0 bytes in memory and in temporary storage
  - [ ] memory accounting by `MemoryTag`: until it exists, the tests that check `memory_usage_bytes` stays below a
    bound pass without measuring anything, so they are left out of `known_passing.txt`
    (`bulk_delete_version_info_memory`, `partial_delete_version_info_memory`, `test_art_mem_limit`,
    `partial_delete_checkpoint_mask`, `partial_delete_pending_compress`, `noop_string_update_memory`,
    `pintaildb_memory_convert_to_persistent`, `compact_update_allocation`, `test_update_string_heap_compaction`,
    `materialized_cte_prepared`)
- [ ] 10. `ATTACH`/`DETACH` and multi-database features (`sql/attach`: 6 failing, phase 544)
  - [x] `checkpoint_on_detach`; a file whose database was detached while a transaction holds it can't be attached
    until that ends; `NO_WAL_WRITES` keeps a replayed log until a checkpoint; httpfs autoloads only where
    `autoload_known_extensions` is on (phase 544)
  - [ ] what the 6 still need: DETACH that takes effect at commit (`attach_filepath_roundtrip`), row groups smaller
    than the ones already written (`attach_row_group_size_decreasing`), a view binding its own catalog's macros
    before the search path (`searchpath_fallback`), ducklake, fsspec, remote HTTP logging
  - [x] the search path (`CatalogSearchPath`): `SET schema`, `SET search_path`, `USE`, RESET; unqualified names
    looked up along it and created in its default schema; `current_schema(s)`, `current_query()`, SHOW SCHEMAS
  - [x] COPY, casts to a database's types and `PRAGMA table_info('db.t')` run in the database they name
  - [x] ATTACH options as expressions, unknown options and TYPEs refused, `OR REPLACE`, access-mode conflicts,
    a rollback detaches what the transaction attached; one database written per transaction
  - [x] statements that read one database and write another (`CREATE TABLE db2.t AS SELECT ... FROM db1.t`): they
    run in the database they write, and bind the tables of the others by name; unqualified names that database
    lacks are looked up in the default one, as are those of the views of an attached database
  - [x] the catalog in table bindings (`BindingAlias`): `db1.t.c`, `db1.s1.t.c`, `EXCLUDE (db1.s1.t.c)`, the struct
    pack `db1.s1.t`, and `MinimumUniqueAlias` in the errors of ambiguous tables and columns
  - [x] temp tables created in the transaction in a statement routed to another database: the forks of a
    transaction share the temporary schema of its first one, which alone commits it
  - [x] sequences of other databases: `nextval('db.seq')`, unqualified ones of the default database in a statement
    routed to another, and `nextval`/`setval` writing the database of the sequence (`NextValModifiedDatabases`), so
    that a DEFAULT or a statement that advances a sequence of another database than it writes is refused
  - [x] DETACH of the default database: it is gone by name and keeps what is attached; RESET of the search path
    then goes to a database that remains; SHOW DATABASES lists them all (`PragmaShowDatabases`)
  - [x] `RECOVERY_MODE` (`NO_WAL_WRITES` keeps commits out of the log until a checkpoint)
  - [x] `ENCRYPTION_KEY`, `COMPRESS`, `IO_MODE` and the other ATTACH options: `DEFAULT_TABLE`, `HIDDEN`, `COMPRESS`,
    `IO_MODE` and `MMAP_RESERVE_SIZE` (part 74); encrypted files, GCM and CTR, readable and writable both ways with
    The C++ baseline 1.4 and 2.0, their logs and temporary files (part 75). Writing them needs httpfs loaded, or
    autoloading on (httpfs is compiled in), or `force_mbedtls_unsafe`, as in C++'s `GetEncryptionUtil` (phase 375)
- [x] 11. Files that C++ baseline v69 can read and write (`sql/storage_version`: all pass)
- [x] 12. `VACUUM` (`sql/vacuum`: both pass)
  - [x] `VACUUM t` and `ANALYZE t` count the distinct values of all rows of the columns, kept with the table's
    statistics and merged with what is appended later (phase 519)
- [x] 13. Crash-recovery fuzzing: kill the process during writes, then reopen and verify. `random_crashes` in
  `crates/pintaildb/tests` runs statements that come from a seed in a process that it kills at random moments, and compares
  the file with a database in memory that ran the same ones. Three files in every test run; for 20 minutes each week
  (`crashes.yml`). Left out: sequences, several connections at once, and power cuts (`interrupted_checkpoint` has those)

## Phase 7: Optimizer

- [ ] 14. Filter pushdown and pullup (`optimizer/pushdown`: 2 of 44 failing)
  - [x] `PushdownOuterJoin`: a filter of `coalesce(l, r)` over the keys of a FULL join's `l = r` goes to both
    sides as a filter of `l` and of `r`; `GenerateEquivalentFilters`: `expr = constant` again for the other
    columns of its equivalence set; an inner join's conditions go through the filter combiner with the filters
    above it (`PushdownInnerJoin`'s `GenerateFilters`)
  - [x] `PushdownGet`: a scan that has table filters takes no more, so the ranges the joins' statistics derive
    stay above it (`zonemaps`); a filter on a field of a STRUCT column the scan reads only fields of is shown by
    the field's path (`s.a = 3`), otherwise with the field's name as key (`struct_extract(s, 'a')`)
  - [ ] `struct_extract(i, 'A')` keeps the key as written; the segments of nested validity as C++ sizes them
    (`nested_null_segment_pruning`); bytes read of late materialization's prefetch (`test_rowid_vector_pruning_prefetch`)
  - [x] table filters go only into the scans the filter pushdown left filters on (C++ sets them in `PushdownGet`): a
    filter that can throw, kept above a projection, stays above the scan once the projection is pulled up
    (`tuple_cast_pushdown`, `pushdown_safe_decimal_cast`)
  - [ ] `RegexRangeFilter` (needs RE2's `PossibleMatchRange`); `invoke` of a lambda kept as a call
    (`or_range_merge`)
  - [x] `JoinDependentFilterRule` derives the conjuncts of a table that can throw too, as C++ does: only volatile
    ones are left out (`join_dependent_filter`)
  - [x] OR range merge, monotone preimage, filter reordering (`ExpressionHeuristics`), BETWEEN of a column as two comparisons
  - [x] a filter that can throw stays above the projection of an inlined CTE: `position`/`instr`/`strpos` and a
    string `a[i]` with a constant index cannot throw, as in C++ (`test_no_pushdown_cast_into_cte`)
  - [x] LIKE/ILIKE prefixes as ranges in the scan (`TryPushdownLikeFilter`), dense IN ranges and optional OR filters
    in Parquet scans too; `now()` and its kin are `CONSISTENT_WITHIN_QUERY`, not volatile, so they move into scans;
    statistics compare strings by the 12-byte bounds C++ keeps; a comparison of both sides of a join is kept unless
    it is always true (`JoinCondition`); `nextval('s')` shown as C++ shows it
  - [x] `ScalarFnPushdown`: `strlen`/`octet_length` of a Parquet column, when it is the only use of the column, is
    read by the scan as the byte lengths of the values (one file, no filter on the column, no
    `DELTA_LENGTH_BYTE_ARRAY`); a projection that only forwards the columns a Parquet scan reads, directly or
    through a LIMIT, is omitted, as the scan outputs just those (`projection_ids`)
  - [x] filters into table scans before statistics, as C++ does, so the scan keeps the filter as it was and
    statistics rewrite only the one above; statistics check the scan's table filters, optional ones too
    (`PropagateStatistics(LogicalGet)`); `constant_or_null` folds only of columns and constants
    (`NotNullExpressionAnalyzer`)
  - [x] the same for Parquet scans: their filters go in before statistics, which check them; count/min/max
    from a single file's row groups take the filters in its scan into account
  - [x] EXPLAIN ANALYZE row counts: the plan it renders is the one that ran, under the profiler, with each
    operator's rows and scans as `TABLE_SCAN`; under an OR, what is never true but can be NULL stays
    `constant_or_null(false, ...)` (`table_or_pushdown`, `parquet_or_pushdown`)
  - [x] the `QUERY` / `EXPLAIN_ANALYZE` nodes and the `Summary` box with `Total Time` of C++'s analyzed plan
  - [ ] operator timings in the text of EXPLAIN ANALYZE
  - [x] the order of a join's conditions where an inequality comes before IS DISTINCT FROM (`issue_17042`)
  - [x] filters through the row numbers of EXCEPT ALL / INTERSECT ALL on a collation key: filters on the
    partitions of ranking windows pulled up through them (`PullupWindow`; `pushdown_window_partition_expression`)
  - [x] join filters into `read_parquet` scans, through inner blockwise NL joins too, and their
    `Dynamic Filters` (`join_filter_pushdown_any_join` up to its Top-N checks)
  - [x] Top-N dynamic filters pushed into scans of tables and Parquet files, through order-keeping casts
    that cannot fail (`TopN::PushdownDynamicFilters`; `join_filter_pushdown_any_join`, `topn_dynamic_filter_cast`)
  - [ ] the operator log and profiler output a few tests read (`join_filter_pushdown_integer_chain`,
    `cte_domain_join_filter`); a filter on the right of a SEMI join through a subquery's projection
  - [x] `read_csv`'s `schema`, mapped by name with a projection over the scan, so casts above it are not pushed
    into the reader (`csv_type_pushdown_schema`); `COLUMNS(expr)` evaluated with the client's variables
    (`issue_16671`); `in_search_path`, consistent within a query, for zone-map pruning on constant inputs
    (`constant_function_zonemap_pruning`); common subplans refuse scans with a pushed-down sample, which C++
    pushes only after that optimizer (`test_common_subplan_repeatability`)
  - [x] `can_throw` as C++ has it: only the functions C++ marks `SetFallible` can fail, by overload where C++ decides
    it at bind time (extracts, substring, unary `+`/`-`, `list_value`, ICU date parts of TIMESTAMPTZ)
  - [x] `CanThrow` of aggregates and window functions: `sum`/`avg` of HUGEINT and wide DECIMAL, `string_agg`, the
    `n` variants of min/max/arg_min/arg_max, `ntile`, ... (common subplans, window pushdown)
- [ ] 15. Statistics propagation (`optimizer/statistics`: 1 of 52 failing)
  - [x] a physical FILTER keeps its parentheses outside the text renderer (`PhysicalFilter::ParamsToString`), so JSON
    shows `(k <= 999)` (`statistics_early_join_range`)
  - [x] `PlanExtremumRewrite`: an uncorrelated `x < ANY (subquery)` (`>`, `<=`, `>=`, and ALL through them) of one
    column is a cross product with min or max, `count_star()` and `count` of the subquery and a CASE, which filter
    pushdown makes a join; logical EXPLAIN names a join on a predicate alone `ANY_JOIN` (`statistics_join`,
    `comparison_operand_extraction`)
  - [ ] the same rewrite of strings and nested values, with the extreme taken under the comparison's collation
  - [ ] `current_domain_semi_anti` (line 224): estimates match C++'s formula (left 1,000, right 2,000 through a generic
    join), yet C++ keeps the SEMI join where pintail's build side flips it to RIGHT_SEMI; C++'s plan comes from its
    delim-join-as-CTE rewrite (shelved, see item 17); compare with the C++ reference CLI
  - [x] `json_serialize_plan` writes a table scan as `RemoveUnusedColumns` leaves it: `column_ids` only what it outputs
    or filters on, with the bindings above renumbered, and without the zone filters of filters statistics removed
    (`statistics_removed_filter_column_pruning`)
  - [x] `PropagateInputValueStats`: first, last, any_value, arg_min/arg_max and their kin, mode, median and
    the quantiles have the range of their input (cast to their type), as min and max had; the column of an
    aggregate is named by its alias (`BindAggregate`)
  - [x] `SimplifyDistinctComparison`: IS [NOT] DISTINCT FROM of two sides without NULLs is `=` / `!=`, in a
    join with one side for NOT DISTINCT, not in a MARK join, in the predicate of a join too; IS [NOT] NULL is
    not folded over a cast of variable-size values to VARIANT (`CanFoldNullCheck`)
  - [x] multi-column filters skip row groups only if they can't throw (`CanPropagateExpressionStatistics`), and
    through a TRY_CAST between numbers
  - [ ] filters derived from joins have no selectivity in the estimate of the scan (`current_domain_semi_anti`);
    JSON of table filters without the parentheses of `ExpressionFilter::ToString` (`statistics_early_join_range`);
    `< ANY` planned as a filter on the scan, not an ANY join (`statistics_join`)
  - [x] row groups of the database's `ROW_GROUP_SIZE`; zone maps through CASE, COALESCE, greatest/least,
    arithmetic with constants, month/quarter, prefix, left, sign, two-column comparisons
  - [x] statistics of least/greatest, of sum (rows times the bounds), min and max; `constant_or_null` keeps both
    sides as C++
  - [x] `__internal_barrier` and its pushdown rules; statistics of abs, `//` and `%`;
    `error_on_division_by_zero` and `ieee_floating_point_ops` for division and modulo
  - [x] `ieee_floating_point_ops` for sqrt, log, pow and the trigonometric functions; `summary()`;
    `make_timestamp_ns`
  - [x] zone maps through the functions C++ declares monotone (`ArgProperties`: atan, sqrt, ln, round,
    date_trunc, date_diff, epoch_*, normalized_interval, ...), power of what is never negative, dayofyear and day
    within a year or month, casts between timestamp units, bare BOOLEAN columns, `NOT`, `(cmp) = false` /
    `IS FALSE`, `IS DISTINCT FROM`, `IS NOT DISTINCT FROM NULL`; a filter that can fail goes into the scan when it
    is the only one (`PushdownGet`)
  - [x] zone maps of filters on several columns of a table (`a != b`, `x < 1 OR y > 5`): a copy in the scan
    that only skips row groups (`PushMultiColumnFilter`); NULLs of a row group in a file from its validity
    statistics
  - [x] VARCHAR bounds of tables in a file: string statistics read (legacy 8-byte and current 12-byte forms) and
    written as `StatsWriter<string_t>` and `StringStats::Serialize` do, with unicode, lengths and totals
  - [ ] string comparisons that C++'s prefixes can't decide but exact bounds do (`a = b` prunes more here), an
    OR of columns proven false is an empty result here where C++ scans no row groups, TIMESTAMPTZ_NS bounds, week,
    division by a column
  - [x] the scalar aggregate merger (`scalar_aggregate_merge_threshold`), over tables, `read_parquet`, `read_csv`
    and `read_json`; predicate factoring of ORs in filters
  - [ ] `json_serialize_plan`, gamma's errors without IEEE
  - [x] secure views as C++ has them: a `SECURE_VIEW` operator at the boundary that EXPLAIN and EXPLAIN ANALYZE show
    with the view's name and the filters pushed into it, and nothing below; statistics and distinct counts leave a
    view only if it emits every row it reads (`EmitsAllRows`); its estimate is frozen before filters go into it
  - [x] of secure views in the profile: the view's node keeps the time of what is below it, which is left out
    (`CollapseSecureViews`); EXPLAIN ANALYZE in the profiler's JSON (`secure_view_explain`)
  - [x] the prefix-range join filter of keys close together is exact: a bit per value between the smallest and the
    largest key, so only keys pass where the Bloom filter let others through
  - [x] dynamic filters of the build side's bounds through inequality joins (`CreateDynamicMinMaxFilters`): `>=` the
    smallest key for `>`/`>=`, `<=` the largest for `<`/`<=`, set once the build side is done, through nested loop,
    piecewise merge and IE joins; the prefix-range filter of VARCHAR keys, by their first four bytes (`table_filters`)
  - [ ] join filters through an ANY join inside a secure view, on a key whose cast can fail
    (`secure_view_join_filter_pushdown`)
  - [x] temporal casts of a column compared with a constant give the scan an optional filter on the column, by
    the cast's margin (`TryPushdownTemporalCastFilter`, also of filters that can throw); TIMESTAMPTZ_NS columns have
    zone maps and `stats()` (`temporal_cast_zonemap`, `timestamp_unit_cast_zonemap_pruning`)
  - [x] segment zone maps (`RowGroup::CheckZonemapSegments`): a scan skips the vectors that no row of can pass
    its filters, by zones per vector of tables in memory, the segments' statistics of tables in files, the fields
    of STRUCT columns, the row ids, and join filters on the row ids; `query.total_rows_scanned` counts the rows of
    the vectors scans read, before their filters, as C++ does (`test_rowid_vector_pruning`)
  - [ ] the segments of tables in memory as C++ sizes them: pintail zones them per vector, finer than C++, so
    `nested_null_segment_pruning` scans fewer rows than its exact count; the bytes late materialization reads
    (`test_rowid_vector_pruning_prefetch`)
  - [x] INTERVAL bounds of row groups in database files: written from v2.0.0 by the normalized intervals and
    read into zone maps (`interval_row_group_pruning`, `interval_column_stats_pruning`)
  - [x] statistics and zone maps of `%` (`PropagateModuloStats`: signed and unsigned, DECIMAL, FLOAT/DOUBLE, a
    column divisor, and bounds with a NULL where `error_on_division_by_zero` is off), of `//` on UHUGEINT past the
    range of an i128, and of `power` (`PropagatePowStats`)
  - [x] string statistics in `stats()`: bounds, unicode, lengths and totals of tables and constants; `approx_unique`
  - [x] string statistics through functions (contains, suffix, upper/lower, length)
  - [x] list lengths through `length` / `array_length` (a `constant_or_null` where all lists are as long),
    `list_value`, `list_concat`, `flatten` and ARRAY to LIST casts
  - [x] struct/list/map extracts: MAP columns have statistics (`stats(m)`, their keys' and values'), which
    `m[k]` / `map_extract_value` and `map_values` carry; `struct_concat`, `struct_insert` and `struct_update` keep
    their fields'; `list_position` of a value no element can be is NULL (`ListPositionPropagateStats`); Parquet row
    groups skipped by the elements of a LIST and the values of a MAP (`list_contains`, `m[k]`), and by the bloom
    filter of those leaves (`TryGetNestedBloomFilterLeaf`)
  - [ ] EXPLAIN ANALYZE metrics of other operators (EXPLAIN-shape files under `test/optimizer`, `sql/optimizer`)
- [ ] 16. Join order and cardinality estimation (`optimizer/joins`: 1 of 43 failing)
  - [x] NOT LIKE of a column without NULLs keeps 80% of the rows (`test_negated_filter_cardinality`)
  - [x] the filter statistics pass runs only for filters across tables, not for the conditions of inner joins
    (`HasMultiBindingFilter`); a filter across both sides with an IN the rewriter makes a join stays above the
    join (`join_condition_verification_stats`, `statistics_filter_context`)
  - [x] a rewritable IN (6 or more foldable values) never goes into a scan, also not as an expression filter such
    as `substring(c_phone, 1, 2) IN (...)` (`pushdown_get.cpp:186`): the rewriter makes it a MARK join, so Q22 is
    planned as in C++ again
  - [x] recursive CTEs: a read of the CTE is reordered only right under an equality join
    (`RecursiveCTERefCanReorder`; `test_recursive_join_order_guard`); a join that reads the CTE on one side
    probes with it, so the other side's hash table can be kept (`GetRecursiveProbeSidePreference`;
    `test_recursive_build_side_probe_side`); logical EXPLAIN shows the recursive part
  - [x] `TryPruneRecursiveCTE`: of a UNION ALL recursive CTE, the columns nothing reads and that its recursive part
    needs only to compute themselves go (the fixed point of `ComputeRecursiveRequiredColumns`), from the anchor, the
    recursive part (pruned in its binding form, then resolved again) and the working table
    (`recursive_cte_column_pruning`)
  - [ ] the build of a recursive CTE's invariant side kept across its iterations, and the `RuntimeMetrics` log of
    `PhysicalRecursiveCTE` (`test_common_subplan_repeatability_logging`)
  - [ ] LEFT joins reordered in the join graph
    (`left_join_cardinality_estimation`); join enumeration of a CTE under a cross product
    (`recursive_cte_projection_join_order`); semi joins' estimates (`current_domain_semi_anti`)
  - [x] LEFT join equality groups, `debug_force_no_cross_product`, `approximate_join_order_threshold`
  - [ ] shelved (2026-12-02): LEFT joins reordered inside the join graph (`left_join_cardinality_estimation`). For
    `large LEFT JOIN medium ON l_id = m_id LEFT JOIN small ON l_id = s_id` C++ puts the join with `small` below the
    one with `medium`; pintail keeps every LEFT join a fixed relation, so no estimate gets there. C++ needs its
    conflict detector (`JoinOrderConflictDetector`, CD-C, `join_order_operator.cpp`, about 300 lines) wired into
    `query_graph_manager.cpp` and `plan_enumerator.cpp`, and a LEFT join's cost counts its right input
    (`CostModel::ComputeCost`); it moves the order of many LEFT join queries for one failing file
- [ ] 17. Column lifetime, unused columns, TopN, expression rewriter (small dirs under `test/optimizer`)
  - [x] `DUPLICATE_GROUPS` (`RemoveDuplicateGroups`): a group of the same column as an earlier one goes, and so does
    one computed of a single column that is a group (not of floats or intervals), computed again in a projection
    above the aggregate
  - [x] a BETWEEN with exclusive bounds (`BoundBetweenExpression`'s `lower_inclusive` / `upper_inclusive`): the
    filter combiner folds `x > 1 AND x < 8` into one, printed as its two comparisons (`BetweenToString`), and the
    logical EXPLAIN keeps a filter's outer parentheses for JSON (`test_between_tostring`)
  - [ ] `RECURSIVE_KEY_JOIN` (`test_row_comparison_simplification`); LATERAL with grouping sets is not decorrelated
    (`common_aggregate_positional_consumers`)
  - [x] `CastCanThrow` of nested, DECIMAL and timestamp casts; `x * 0` and `x // 0` (`ArithmeticSimplificationRule`);
    `prefix` decided by statistics only in a one-column filter on a scan; empty statistics fold no `constant_or_null`
  - [x] count/min/max from row group statistics (`TryExecuteAggregates`), of tables and single Parquet files, with
    the row groups a scan filter is never or always true for; counts not exact with uncommitted changes or deletes
    the file had at open, bounds not with any delete (partial precomputation is off at the baseline too)
  - [x] windows and aggregates whose outputs nothing reads are removed, volatile projections too
    (`ClearUnusedExpressions`); a LIMIT above fewer rows than it lets through (`PropagateStatistics(LogicalLimit)`,
    with the row bounds of `range` and Parquet row groups); `ArrayGenericFoldStats`; large INs of an inner
    join's predicate become MARK joins; `EXPLAIN (FORMAT yaml)`; scan filters of a column as one conjunction
  - [x] struct fields pushed into a scan through a view's projection (`unused_columns/deliver_child_columns`)
  - [x] the ORDER BY of DISTINCT ON inside the DISTINCT (`LogicalDistinct::order_by`), so its keys can be dropped (`remove_redundant_order_keys`)
  - [x] the values aggregates keep for their rows count toward `memory_limit` with the bytes of their strings,
    BLOBs and BITs (`bitagg_memory_limit`)
  - [x] the optimized logical plan of EXPLAIN shows a column of a projection or aggregate without a name by its
    position (`#0`), as C++ renders `logical_opt` after `ColumnBindingResolver`; the plan before optimization keeps
    the binding (`#[0.0]`) (`projection_placement` line 252)
  - [ ] `projection_placement` line 272: `d.i = f.i OR d.i = f.i + 1000000` stays an ANY_JOIN in C++ (the OR is
    simplified to `i = i` by statistics after the join is planned), pintail makes it a comparison join, and passes
    one more column below it (`#0, #1, s` against `#0, s`)
  - [x] with `filter_pullup` disabled the join order adds no equalities of columns equal to the same column and
    keeps every equality that applies to a join as a condition, as C++'s does (`pullup_filters`)
  - [ ] the join order makes those equalities itself (`add_implied_equalities`) and keeps one condition per set of
    equal columns at a join, which C++'s doesn't: there `FilterPullup` and the pushdown's `FilterCombiner` make
    every pair, and each one that applies is a condition. Dropping it needs the one-per-set rule made sound
    first (after a cross product of `b` and `c`, a join to `a` needs both `a = b` and `a = c`)
  - [ ] EXPLAIN shapes: projection placement (`projection_placement`), both keys of Q20's DELIM join restricting lineitem
    (`deliminator`, shelved 2026-12-02, see below), recursive CTE join order, grouping sets of the common aggregate
  - [ ] shelved (2026-12-02): `delim_join_as_cte`. C++ (setting on by default, deprecated) rewrites every DELIM_JOIN
    into a materialized CTE `__pintaildb_delim_N` while flattening dependent joins
    (`planner/subquery/delim_join_cte_rewriter.cpp`, about 2,900 lines, called from
    `FlattenDependentJoins::DecorrelateIndependent`), and its `GeneratedDedupRefEliminator::PreserveJoinAsSemi`
    turns an INNER join against the generated domain under an aggregate into the SEMI join `deliminator` (Q20)
    expects. With `SET delim_join_as_cte=false` C++'s Q20 plan matches pintail's (INNER join on DELIM_GET), so the
    test fails there too. Only `deliminator` and `current_domain_semi_anti` of the failing files depend on it.
    One gap in either mode: C++ groups the correlated columns `ps_suppkey, ps_partkey`, pintail
    `ps_partkey, ps_suppkey`
  - C++ reference CLI for plan comparisons: `../cpp-baseline-build/release/pintaildb`, built from `../cpp-baseline` (d4eea3f208)
    with CMake and Ninja from a scratch venv (`cmake -G Ninja -DBUILD_EXTENSIONS="parquet;json;tpch"`, then
    `ninja pintaildb tpch_loadable_extension`). Run it with `-unsigned` and
    `LOAD '../cpp-baseline-build/release/extension/tpch/tpch.pintaildb_extension'`. The sqllogictest `reference` feature
    bundles the C++ baseline v2.0.0, whose `flatten_dependent_join.cpp` differs from the baseline, so it is not a substitute
  - [x] `pintaildb_extensions()`: the default extensions with their aliases, and parquet, json and core_functions as
    statically linked and loaded; an ungrouped aggregate none of whose aggregates are read computes a
    COUNT(*) of its own (`catalog_function_binding`)
  - [x] a materialized CTE stores only the columns its readers read (`RemoveUnusedColumns` of
    `LOGICAL_MATERIALIZED_CTE`): a projection of them goes on top of the definition and the readers are renumbered
    (`CTERefPruner`, `ColumnBindingReplacer` of the RHS only), so `column_count` follows
    (`materialized_cte_column_count`; column counts and results checked against the C++ reference CLI). Not with a
    subquery plan or a recursive CTE in the plan, nor when the CTE's output is a reader's (`readers_visible_in_output`)
  - [x] table indexes stay unique after the CTE filter pushdown: the filter pushdown it runs on a CTE's definition
    numbers the projections it adds from the whole plan (`binder.GenerateTableIndex()`), not from the highest index
    of the definition, which a reader of the CTE could have; checked by `crates/pintaildb/tests/table_indexes.rs`. A
    survey of the optimizer, CTE, subquery, join, TPC-H, aggregate and window tests, checking after every pass, found
    no other pass that makes a duplicate
  - [ ] the binder gives a recursive CTE with a nested `WITH` in its recursive part (`recursive_cte_limit`, issue
    #20838; `recursive_cte_key_finalize_reads`, `recursive_cte_large_payload`) a table index a projection or a CTE
    scan of it also has
- [ ] 18. Optimizer-dependent SQL tests (`sql/optimizer`: 11 failing of 185, 94.1% pass)
  - [ ] what the 9 still need (2026-12-02): `invoke` kept as a call, not inlined at bind time (`or_range_merge`);
    volatile aggregate filters computed in a projection below the ungrouped aggregate, which EXPLAIN shows from
    the physical plan (`cse_volatile_aggregate_filter`); RE2's `PossibleMatchRange` (`regex_range_filter`);
    `RECURSIVE_KEY_JOIN` (`test_row_comparison_simplification`); the recursive CTE build and its log
    (`test_common_subplan_repeatability_logging`); storage pruning and I/O metrics (`nested_null_segment_pruning`,
    `pushdown_extract_reapplied`, `test_rowid_vector_pruning_prefetch`); join filters through a secure view
    (`secure_view_join_filter_pushdown`)
  - [x] a row group whose cut string minimum equals a constant of 12 bytes, where every string is longer, is
    skipped for `=`, `<` and `<=` (`StringStats::CheckZonemap`, `string_stats_merge`)
  - [x] column statistics of strings kept when a database file is opened again: the bounds read back are the
    prefixes the file keeps, a cut minimum followed by a 0 byte and a cut maximum by 0xFF, so `v < 'aaa'` below the
    minimum is still an Empty Result after a reopen
  - [x] a filter of a string column against a constant on a scan is decided as `ExpressionFilter::CheckStatistics`
    does when the ranges don't settle it (`StringStats::CheckZonemap`): a cut bound compares by the bytes it keeps,
    a constant equal to a cut minimum where all strings are longer is below them; `l >= 'bbbbbbbbbbbc'` and
    `l <= repeat('b', 12)` of strings of 13 bytes and more are an Empty Result, in memory and after a reopen
    (checked against the C++ reference CLI, 20 predicates)
  - [x] common subplans: a `sum` statistics made a `sum_no_overflow` can't throw, and combines with other
    aggregates as C++, which shares subplans before statistics, has it (`test_common_subplan_matching_plan`);
    `pragma_table_info` / `pragma_show` of a view or of what isn't a table of the catalog is volatile and not
    shared (`test_common_subplan_repeatability_system`)
  - [ ] the hash build of a recursive CTE's invariant side kept across its iterations, and its log
    (`test_common_subplan_repeatability_logging`)
  - [x] uncorrelated scalar subqueries planned as cross products (`PlanUncorrelatedSubquery`), with first() and
    the multiple-rows check where they may not return one row
  - [x] window self-join, window join pushdown (with `GetUniqueColumnCombinations`), filter pushdown through
    windows on their partitions; `EMPTY_RESULT_PULLUP` runs where C++ runs it
  - [x] late materialization of Top-N, LIMIT and SAMPLE over tables (a SEMI join on the rowid; the second
    scan's filters are `optional:`)
  - [x] late materialization over `read_parquet`, on `file_index` and `file_row_number`
  - [x] the second parquet scan's filters as filters that only skip row groups (`CreateLHSGet`); a Parquet
    scan applies its optional filters only to skip row groups, as table scans do
  - [x] TopN window elimination: `row_number() <= k` per partition as a grouped `arg_min`/`arg_max` of `k`,
    unnested back into rows
  - [x] its late-materialization variant: a payload of several columns of one table fetched by rowid, through
    projections, filters and joins on equal columns
  - [x] projections between the filter and the window that compute something: not ported. C++'s
    `TraverseProjectionBindings` follows each expression to its one column and drops what it computes
    (1.5.6 gives 256 for `x + 100` of 0 with `filter_pushdown` disabled); pintail keeps the window there
  - [x] self-join aggregate (TPC-DS q95's `ws_wh` as `GROUP BY keys HAVING min(x) <> max(x)`); volatile
    uncorrelated IN subqueries are MARK joins too
  - [x] `pintaildb_types()` and the other system functions as scans of the function in EXPLAIN (`self_join_aggregate`)
  - [x] compressed materialization, stages 1-3: integral and VARCHAR columns of ORDER BY, DISTINCT, aggregate
    groups and the build side and single key pair of comparison joins (casts, `__internal_compress_integral_*`,
    `__internal_compress_string_*`); calling them is the binder error C++ gives
  - [x] compressed materialization of POINT-XY GEOMETRY columns (`__internal_compress_geometry_point`)
  - [x] compressed materialization of VARIANT columns fully shredded on a primitive type: cast to it and
    compressed further, also as grouped by (`variant_comparator`); joins of them compare the integers
  - [x] `stats()` of a VARCHAR read from several parquet files with `union_by_name`: the statistics and row
    counts of several files only when the bind opens them all (`union_by_name`, `maximum_files_for_stats`), empty
    files skipped; with a `schema`, of a column it names that the file stores as the same type
  - [x] partitioned execution: a large aggregate, ORDER BY or window over a table as a UNION ALL of parts by
    ranges of a column, cut where the row groups' zones overlap little
  - [x] list comprehension rewrite: a list comprehension whose result reads no field of the filter's struct
    becomes `list_transform(list_filter(l, f), r)`
  - [x] enum IN simplification (`InEnumSimplificationRule`, `EnumCompareSimplificationRule`), of the IN lists
    the binder spells out as comparisons too; `constant_or_null` is not folded by statistics in a statement with
    side effects, side-effecting CTEs included
  - [x] IN lists kept as IN through filter pushdown (dense ranges, optional IN and OR filters on scans, index
    scans and zone maps of them); the auxiliary `e(b) op e(c)` filters of window pushdown
  - [x] uncorrelated EXISTS as a cross product with `count_star() = 1` of its `LIMIT 1`
- [ ] 19. TPC-H 22/22 and TPC-DS 99/99 correct
  - [x] with dbgen and dsdgen built from the C++ checkout, the examples get
    TPC-H 22/22 at SF 0.01 and 0.1, TPC-DS 99/99 at SF 0.01
  - [x] `dbgen` / `dsdgen` in pintail: the crates `pintaildb-tpch` and `pintaildb-tpcds` port the generators (their
    output matches C++'s byte for byte: TPC-H at SF 0.01 and 0.1, TPC-DS at SF 0.01), with `CALL dbgen` /
    `CALL dsdgen`, `PRAGMA tpch` / `tpcds`, `tpch_queries` / `tpch_answers` / `tpcds_queries` / `tpcds_answers`;
    C++'s parallel generation is not ported, and `dbgen` / `dsdgen` in a FROM clause are not
- [x] 20. Verification mode: run each query with the optimizer on and off and compare the results
  (`sqllogictest --diff-against unoptimized --diff-out <file>`); over `optimizer`, `join`, `subquery` and
  `aggregate` it found `complex_top_n` (105 rows against 102) and `test_no_pushdown_cast_into_cte`, both fixed

## Phase 6: SQL surface

- [ ] 21. `MATCH_RECOGNIZE` (`sql/match_recognize`: 26 of 29 pass)
  - [x] its own operator (`execution/match_recognize.rs`): C++'s pattern program and memoised matcher, PARTITION BY /
    ORDER BY, MEASURES with RUNNING / FINAL, navigation, CLASSIFIER(), MATCH_NUMBER(), aggregates over the match
    (DISTINCT, FILTER, ORDER BY, through macros), ONE ROW / ALL ROWS (WITH UNMATCHED ROWS, OMIT EMPTY MATCHES),
    AFTER MATCH SKIP, SUBSET, exclusion, anchors, PERMUTE, DEFINE AUTO; the binder's errors; the memo counts
    against `memory_limit`
  - [ ] `max_execution_time` (not in pintail at all; `limits` runs into the timeout), window functions in
    `pintaildb_functions()` (`clauses`, `scope`), UNNEST in a measure, `->` resolved as a JSON operator in a measure
- [ ] 22. Triggers (`sql/trigger`: 26 of 28 pass, 2 skipped)
  - [x] CREATE / DROP TRIGGER with the checks of `BindCreateTriggerInfo`, `pintaildb_triggers()`, BEFORE and
    AFTER statement triggers, AFTER row triggers with NEW / OLD, REFERENCING transition tables,
    UPDATE OF, COPY FROM, RETURNING, dependencies (DROP, ALTER, CASCADE), the WAL and checkpoints
  - [ ] the write-write conflict of a concurrent rename; a trigger body in a data-modifying CTE
- [ ] 23. CTEs: recursive, materialized, `USING KEY` (`sql/cte`: 15 failing, 88 of 103 pass)
  - For v1 the gate counts as met at 84%, decided on 2026-11-26. Every failing file gets the right rows in its result
    queries before it fails; what fails are EXPLAIN and log checks of execution internals that C++ added from June
    to October 2026, after the gate was set: the streaming CTE exchange (7 files), `PhysicalRecursiveCTE`
    `RuntimeMetrics` / `EpochSummary` logs (4), recursive key joins (2), CTE runtime filters (2). They need item 55.
  - [x] data-modifying CTEs (INSERT, UPDATE, DELETE, MERGE, COPY): each runs to completion before the query, in its
    transaction, whether the query reads it or not; RETURNING rows as a table; WITH before INSERT/UPDATE/DELETE;
    prepared; EXPLAIN as C++'s `PIPELINE_DEPENDENT` CTE; refused below the top level and in views
  - [ ] the EXPLAIN shapes of materialized CTEs, and their runtime filters
- [ ] 24. Subquery flattening edge cases (`sql/subquery`: 4 of 115 failing)
  - [x] `row(a, b) IN (SELECT x, y ...)` is a hash MARK join with a condition per column, not a nested loop join on
    a row predicate: a row without a match is NULL only where some build row compares to it as unknown, neither
    equal nor unequal in a column (`InitializeUncorrelatedMarkJoin`, `MarkJoinChunkHasUnknown`); a row that is not
    equal to itself (a NULL key, a UNION of NULL) is one that can, and only those rows are compared one by one
    (`test_multi_column_mark_join_nulls`, which timed out; 60 random IN / NOT IN queries match the C++ reference)
  - [x] `UnnestRewriter` through projections: a LATERAL subquery that is a chain of projections over an UNNEST of
    the left row's columns is an UNNEST over the left side, each projection below the top one passing the left
    side's columns on after its own (`ResolveDelimSlots` through multi-projection paths,
    `lateral_unnest_intermediate_projection`)
  - [ ] what the 3 still need: EXPLAIN of lateral domain filters (`lateral_domain_filter_shapes`),
    the correlation key plan of a correlated aggregate
    (`test_correlated_aggregate_correlation_key_plan`), `TRY` of a subquery planned with HAS_ERROR
    (`test_try_subquery`)
- [ ] 25. Joins: ASOF, positional, lateral (`sql/join`: 10 failing; phase 537)
  - [x] `JOIN BY (TYPE single)`: bound as a SINGLE join, NULL-extending its right side, refusing more than one match
    under `scalar_subquery_error_on_multiple_rows` and exported as `JOIN BY (TYPE SINGLE)`; a SINGLE join that does
    not refuse keeps the last match built, as the baseline's chains give it (`antijoin`, `test_join_by`)
  - [x] a hash join whose build side is empty gives nothing for INNER, RIGHT, SEMI, RIGHT SEMI and RIGHT ANTI without
    evaluating the probe keys (`EmptyResultIfRHSIsEmpty`, `natural_join`)
  - [x] a NEAREST join in a view or macro of a file before v2.0.0 is refused when it is created
    (`JoinRef::SerializedRefType`, `nearest_storage`); a hash join logs `PhysicalHashJoin` `Finalize` with `external`
  - [ ] what the 10 still need: `debug_force_external`, which no operator honours yet
    (`null_safe_runtime_filter_external`); the rest compare plans: residual predicates of a hash join, the order of
    join filters, prefix range filters (4 files), inferred MARK join groups, a FULL join of a pair-dependent CTE, the
    runtime filter scheduling profile
- [ ] 26. Set operations, `SAMPLE`, `RETURNING`, `WITH ORDINALITY`, `UNNEST` (`setops` 8, `sample` 7, `returning` 2, `ordinality` 0, `unnest` 2)
- [x] 27. SQL variables: `SET VARIABLE`, `getvariable` (`sql/variables`: all 3 pass)
- [x] 28. `EXPLAIN` / `EXPLAIN ANALYZE` and profiling (`explain` 9 of 9 pass, phase 523)
  - [x] the `graphviz`, `mermaid`, `html` (the viewer page, `html_template.html`) and `compact` formats; EXPLAIN
    ANALYZE in any format but text renders the profile (`QUERY`, `RESULT_COLLECTOR`, `EXPLAIN_ANALYZE` above the
    plan, with estimates), in text with the `Summary` box of its total time; without a FORMAT it follows
    `enable_profiling`, and leaves `profiling_output` alone; `no_output` renders nothing; unknown formats, the
    values of `profiling_renderer_settings` and a `profiling_output` of another file type are errors
  - [x] profile files in `html`, `compact`, `graphviz`, `mermaid` and `yaml`, and the bytes read and written of a
    query, COPY TO's writes counted (`tree_renderer_branches`); EXPLAIN of statements that have no plan
    (`ALTER`, `SET`, `ATTACH`, `PREPARE`, `CHECKPOINT`, ...) as one operator of their name; the percentage of a
    `LIMIT x%` among its parameters (phase 523)
- [ ] 29. Query progress bar (`sql/progress`: 1 of 1 failing)
  - [ ] `test_verify_progress` needs `pintaildb_functions()` to list each overload as a row, as C++ does (1779
    rows against C++'s 3342; aggregates are 138 against 1185)
- [ ] 29a. The parser and errors (`sql/parser`: 2 failing, 97.0%; `sql/error`: 0 failing, 1 skipped)
  - [x] `has_error` as the HAS_ERROR operator (a macro of its name shadows it, exported as `system.main.has_error`);
    TRY and HAS_ERROR refuse volatile arguments, aggregates and windows; ORDER BY `*` and `COLUMNS(..)`, of a set
    operation too; one `_` between digits in DOUBLE and FLOAT casts (not when sniffing a CSV), and in the test
    runner's typed comparison; `invoke`'s errors and `alias()` of its parameters; `cast_to_type` keeping the target
    collation; a call folded to NULL keeping its arguments' collation
  - [x] syntax error hints (`PEGSyntaxError`): "Did you mean", "Missing", "Unexpected" and "Expected", found by
    re-parsing with one token changed; table names quoted in transaction conflicts; candidate tables named as far
    as a catalog-qualified reference; PARTITIONED BY and SORTED BY refused before WITH; AT clauses checked as
    constants and refused ("Catalog type does not support time travel"); `@` as abs; the COLUMNS lambda error and
    a non-VARCHAR list; UNPACK of an expression per column, its checks, and in a function's ORDER BY; an unknown
    COPY format is a Catalog error (phase 521)
  - [ ] `invalid_utf8_parser_location`: "Invalid UTF-8 in query" needs the query as bytes; the runner and the API
    take `&str`, so the invalid byte is replaced before the parser sees it
  - [ ] `parsed_data_statement_roundtrip`: stops at `CREATE EXTENSION REPOSITORY` (the C++ repositories, item 49e)

## Phase 5: Functions

- [ ] 30. Scalar and table functions (`sql/function`: 7 failing, 98.5%; `sql/table_function`: 7 failing, 89.4%)
  - [x] `remap_struct`, `struct_values`, `parse_formatted_bytes`, `equi_width_bins`, `is_histogram_other_bin`;
    `date_part` of a list of parts, the time zone parts of TIMESTAMP and TIME, `date_trunc` of an INTERVAL by
    ISO year, week and day parts; `list_where` past the end of the list; `map_concat`'s type from its non-empty
    maps; the distance functions' overloads, messages, `<->` and `<=>`, and the rescaled cosine
  - [x] `get_type` and `make_type`, whose TYPE values keep the type serialized
  - [x] `variant_exists`, `variant_extract_string`, `variant_array_length` at a path; `binom`, `replace_type`,
    `invoke`; `timezone(INTERVAL, TIMETZ)`; fmod floored and refusing a zero divisor as C++ does; the decade
    truncated; `last_day` of the last month; a `date_part` of an infinity is NULL whatever the part
  - [x] window functions in `pintaildb_functions()`; GROUP BY ALL refuses a window; a string slice with a step is
    refused when bound, and slice bounds are cast to BIGINT
  - [x] `pintaildb_keywords()` from the grammar's keyword lists, `pintaildb_dialects()` (none) and `current_dialect`'s
    check, `pragma_version()`, `pragma_platform()`; `standard_vector_size` in `pintaildb_settings()`; every catalog's
    `main` schema internal; `pragma_table_info` names parsed as `QualifiedName::TryParse` does
  - [x] the Postgres setof aliasing of `range`, `generate_series` and `unnest` (the one column takes the table
    alias, the original name stays bindable and joins USING); `WITH ORDINALITY`, numbered per input row when
    lateral; a NULL bound of a timestamp range; infinite bounds refused
  - [x] C++'s errors for: struct_insert/struct_update (no arguments, not a STRUCT, nothing to add, duplicate
    named arguments), struct_concat (positions, duplicates, named and unnamed mixed; unnamed ones make a
    TUPLE), MAP and struct_extract of the wrong types (no overload matches), cot of zero, url_decode, `__between`,
    a SET value with a column or a subquery, a DEFAULT in WHERE/GROUP BY, DISTINCT ON a literal, ORDER BY an UNNEST
    of a struct, QUALIFY of an unknown column, DROP of a built-in type or system view, make_type's name parsed
    as a qualified name; INTERVAL / 0; a timestamp out of range after adding an interval; acosh below 1 is NaN;
    struct functions with prepared parameters bind when executed
  - [x] `regexp_extract`'s group as C++ binds it (a constant 0–9, its options in its place, a NULL or missing
    group is no match) and `regexp_extract_all`'s (negative is nothing, an unmatched group is NULL);
    `parse_dirname`/`parse_dirpath` as `TrimPathFunction` and `ParseDirpathFunction`, unknown and NULL separators
    as both slashes, `parse_filename`'s trim argument of any type; `reservoir_quantile` with its sample size and
    default quantile; `struct_extract_at` of named structs; gamma and lgamma of zero, and their IEEE variants;
    the difference of timestamps across the whole range; GEOMETRY in VARIANTs; extra column aliases of a table
    function are ignored
  - [x] VARIANTs nested tens of thousands deep: decoded, encoded and dropped without recursion, a child moved
    out rather than cloned, and a deep JSON document cast on a thread with the stack it needs; `overlay`,
    `md5_number`, `make_timestamp_ms`, `char_length` and `character_length`, `unlist`; `to_timestamp`'s range as
    `EpochSecOperator` checks it; the time parts of TIME_NS (`nanosecond` exactly); `SELECT * AS x` names every
    column x; `struct_keys(NULL)`
  - [x] `strptime` and `try_strptime` as `StrpTimeFormat` parses (`function/strptime.rs`): week numbers (`%U`, `%W`),
    ISO years, weeks and weekdays (`%G`, `%V`, `%u`), `infinity`/`epoch` specials, TIMESTAMP_NS and TIMESTAMPTZ
    results for `%n` and `%z`, C++'s error text; `strftime` of TIMESTAMP_NS; TIMESTAMP_NS ± INTERVAL keeping its
    nanoseconds, and TIMESTAMP_S/MS ± INTERVAL as TIMESTAMP; `time_bucket` as the `TimeBucket` operators (month
    offsets, overflow checks); `epoch_ms` rounding and the epoch functions' range errors; `round` of every integer
    type; `create_sort_key` (BIGINT or BLOB, intervals as stored); `variant_type`, `variant_contains`,
    `variant_normalize`, `variant_keys` as a path function; `normalized_interval` as `interval_t::Normalize`;
    `ilike_escape`'s escape lowercased; `map_concat` of NULLs; `list_resize` to a NULL size; a NULL `string_agg`
    separator in `list_aggr`; `atan(inf)`
  - [x] `decimal_division` and `decimal_average`; `variant_group_object` and `variant_comparator`; a macro used as
    a window function (`variant_group_array() OVER`, any scalar macro of one aggregate); UNION comparisons as
    `UnionComparator` (a NULL member is NULL; join conditions still match whole values), UNION to UNION TRY_CAST
    losing the row when a member fails, STRUCT to UNION by case-insensitive names, a prepared `union_extract` key;
    `arg_min_nulls_last` / `arg_max_nulls_last` with n; `avg` of TIMESTAMP_NS and of TIMESTAMP_S/MS/DATE as
    TIMESTAMP; the list `range` with a step of 0; EXPORT DATABASE of UNION columns past the tag
  - [x] map subscripts and `list_has_any`/`list_has_all` deducing their template types (and failing as C++ does);
    `map_keys`/`map_values`/`map_entries`/`map_extract` of an untyped NULL typed as C++ folds them; BLOB
    `array_slice`; `array_to_string` of NULL, with a NULL separator, refusing a column separator; `bit_length` of a
    string; `make_date` of a STRUCT; `make_time` taking a leap second; `make_timestamp` and `make_timestamp_ns`
    refusing an infinity; `date_trunc` before the first timestamp; `epoch_ms/us/ns` of TIME_NS and TIMETZ; the date
    parts of a date taking no TIME, and `date_part`'s unit checked against its type when bound; `list_resize` past
    the largest vector; `list_reduce` typed as `ListReduceBind` (the accumulator from the initial value, widened to
    the lambda's type); the lambda functions' arity and NULL-argument errors, UNNEST refused in a lambda;
    `enum_code` and friends of a prepared parameter; `variant_extract` of a folded key and its overloads' types;
    `regexp_extract`'s ambiguous string group; RE2 octal escapes; OR filters short-circuiting as `SelectOr`
  - [x] `switch` as `SwitchBindExpression` (a constant MAP of cases made a CASE, its key template deduced);
    comparison operators called as functions (`"="(a, b)`); `struct_extract` refusing a VARIANT while `.key`
    of one is its variant_extract; `list_sort`/`list_grade_up` refusing a VARIANT; `list_concat` of NULLs;
    a folded tuple index; UNNEST of an empty struct refused; `fill` of HUGEINT as `InterpolateOperator`
  - [ ] `stats()` of nested types and VARIANT, Parquet UNION columns, state export of `variant_group_object`;
    `list_max`/`list_min` under a collation, regex `\C`, lambdas in a subquery that see a column of their
    parameter's name
  - [ ] TYPE columns and casts, `index_key`, JSON date-format detection, `list_contains` and the other templated list functions' type deduction,
    the external-resource and profiling table functions; `pintaildb_constraints()` lists a primary key's implied
    NOT NULL after the declared constraints (the catalog keeps NOT NULL per column, not in order); a view's
    columns as bound when it was created
- [ ] 31. Aggregates (`sql/aggregate`: 14 failing, 93.6%; target ≥ 90%)
  - [x] `histogram(x, bins)` and `histogram_exact`, with the "other values" bucket; stddev and variance are
    infinite rather than out of range; the moments, covariances, regressions and Kahan sums computed with C++'s
    update and finalize, so their results are C++'s to the bit
  - [x] `approx_count_distinct` with C++'s HyperLogLog (`HyperLogLogP<10>` and Ertl's estimator), its exported
    sketch and the checks on importing one
  - [x] `approx_quantile` with C++'s t-digest (compression 100, `function/tdigest.rs`): the overloads' types, the
    values encoded as doubles and decoded with clamping as `ApproxQuantileCoding` does, FLOAT fractions, its exported
    state of centroids and the checks on importing one; `string_agg` casts its input to VARCHAR
  - [x] `count(t.*)` as `TryRewriteQualifiedCountStar` in every clause and in windows and macros, with the
    relations outer and positional joins NULL-extend tracked, `AnyColumnNotNull` where there is no row id;
    `median` of non-interpolatable types discrete; quantile interpolation of HUGEINTs and of DECIMALs stored as
    integers as C++ does it; `quantile_cont`'s overloads (no INTERVAL or VARCHAR, no single argument);
    list_aggr's "No matching aggregate function"; `list_contains` deducing its template type
  - [ ] the memory limits of quantiles and of window builds (7 files)
  - [x] `EXPORT_STATE` in C++'s layouts for the aggregates pintail computes from their rows
    (`function/holistic_states.rs`): bool_and/or, product, string_agg, the stddev/variance family, covar, corr,
    skewness, kurtosis, fsum/favg, the regr_* family, arg_min/arg_max, the TIMESTAMP/TIME/TIMETZ/INTERVAL averages
    and the quantiles; constants the arguments were bound to (separator, fraction) kept in the state type and
    checked on COMBINE; `to_aggregate_state` with constant parameters and TYPE signatures; states in database
    files keep their `extension_info` and are bound again when read; aggregates C++ cannot export refuse to
  - [x] ordered aggregate states (`list(x ORDER BY y) EXPORT_STATE`): the rows buffered with their keys, the ORDER
    BY in the state type and its `order_bys` in files, sorted and aggregated when finalized, buffers appended by
    COMBINE; `to_aggregate_state` with an ORDER BY spec and its checks
  - [x] the sketches of approx_count_distinct, approx_quantile and approx_top_k, and `lttb` (`function/lttb.rs`)
  - [ ] the states of files before v1.5 (`LEGACY_AGGREGATE_STATE`)
- [ ] 32. Window functions (`sql/window`: 7 failing, 92.4%; target ≥ 85%)
  - [x] `fill` as `WindowFillExecutor`: only finite values count and the search stops at an order value that
    does not, interpolated integers clamped to their endpoints, values a type cannot hold (past a DECIMAL's
    width, an integer's range, a coarse timestamp's) NULL; FILTER refused on window functions
- [ ] 33. `pragma_*` functions and PRAGMA statements (`sql/pragma`: 10 failing, 82.8%, 5 of them in `pragma/profiling`)
  - [x] SHOW TABLES over the search path, SHOW TABLES FROM a database, a schema or both
  - [x] PRAGMA version, platform, functions, database_size, storage_info and metadata_info as the queries C++
    rewrites them to; a pragma no function has is a Catalog Error, and one called with the wrong arguments a
    Binder Error

## Phase 4: Types and casts

- [ ] 34a. GEOMETRY (`sql/types/geo`: 37 of 42 pass)
  - [x] WKB as stored, WKT in and out (with EWKT's SRID), BLOB and VARCHAR casts, `ST_GeomFromWKB`, `ST_AsWKB`,
    `ST_AsText`, `ST_Intersects_Extent` / `&&`, `vertex_extract` and the `.x`/`.y`/`.z`/`.m` syntax
  - [x] CRS type parameters (AUTH:CODE, PROJJSON, WKT2:2019, the OGC:CRS84/CRS83 defaults), `ST_CRS`, `ST_SetCRS`
  - [ ] `CREATE COORDINATE SYSTEM`, `pintaildb_coordinate_systems()`, `ignore_unknown_crs`
  - [x] GEOMETRY columns in database files (v1.5.0 and later, as WKB) and the WAL
  - [ ] shredded GEOMETRY columns
  - [x] `GeometryStats`: in `stats()`, in database files (extent, types, flags), and `vertex_extract`'s bounds
  - [ ] `ST_GeomFromWKB`'s types from BLOB min/max (pintail keeps no string statistics), GeoParquet, the spatial extension's blob format
- [ ] 34. Remaining type and cast failures (`sql/types`: 10 failing, 98.2%, 5 of them in `types/geo`; `sql/cast`: all 51 pass)
  - [x] UNNEST with `recursive`, `max_depth` and `keep_parent_names`, of structs at the root of a select list,
    refused nested; a cast to NULL of anything that is NULL
  - [x] DOUBLE to VARCHAR of powers of two from 2^53 (fmt's fallback shifts its denominator by the boundary bits);
    VARCHAR to MAP with NULL keys; VARIANT casts as `CastVariant` (UNION targets refused, a nested value of
    another shape cast from the value it holds, NULL map entries, JSON leaves parsed, the depth limit, FLOAT and
    DECIMAL leaves in JSON); `FLOAT(precision)`; type parameters described as C++ does (DECIMAL and BOOLEAN
    literals, NULL refused by name, VARCHAR with two, a user type with any); built-in types qualified by `main`, a
    missing schema of a type as a missing type
- [x] 35. The VARIANT type (`sql/variant`: both pass)

## Phase 12: Catalog, settings, APIs and shell

- [ ] 36. Catalog failures (`sql/catalog`: 175 of 180 pass, 1 skipped)
  - [x] `SystemCatalogScanner` (phase 285): `pintaildb_tables()`, `pintaildb_views()` and `pintaildb_columns()` take the
    filters on their identity columns that can't throw, show them as `Filters`, and EXPLAIN ANALYZE shows the
    catalogs, schemas and entries scanned. Their rows are still computed while binding, so the filters prune rows,
    not a walk of the catalog; schemas list in `Identifier` order (case-insensitive)
  - [x] a table's oid is its own and an ALTER keeps it (its lineage, from 20000 as `DatabaseManager::NextOid`)
  - [x] the columns of a view in an attached database in `pintaildb_columns()`; a qualified `nextval` of another
    database in autocommit is logged there; a sequence in a file before v2.0.0 stops before its last value
    (`GetExhaustedCounter`); `COLUMNS(lambda ...)` sees the select list aliases of enclosing queries; a missing
    schema of a nested path is named as the statement wrote it
  - [ ] views, schemas, sequences and indexes have no oid of their own yet (made up where they are listed)
  - [ ] `test_temporary`: a schema named `temp` next to the temporary one; the session's temporary schema has the
    key `temp` in the schema map (71 uses of `TEMP_SCHEMA`)
  - [ ] `sequence_wal_last_value_concurrent`: the WAL logs a sequence's shared state at commit, not the
    transaction's own snapshot (`PushSequenceUsage`), so an open transaction's `nextval` leaks into it
  - [ ] `test_extension_suggestion`: expects json not loaded; pintail links json in
- [ ] 37. Settings, generated in full from `settings.json` (`sql/settings`: 1 failing)
  - [x] `SET GLOBAL` / `RESET GLOBAL` of `schema` and `search_path` refused, as they are settings of the session;
    the test runner renames the product name in a user-agent pattern (phase 519)
  - [ ] `reset_memory_limit`: `memory_limit` does not cover the rows of tables held in memory, only operators
    (goes with P14, row groups in memory)
- [ ] 38. Secrets manager: `CREATE SECRET` and related statements (`sql/secrets`: 1 failing, 14 of 17 pass, 2 skipped)
  - [x] `secret_autoloading_errors` does not apply: it expects the S3 and Azure secret types to be missing
  - [ ] `create_secret_persistence_no_client_context` needs `INSTALL x FROM '<url>'` (item 49d)
- [ ] 39. SQL export and DDL rendering (`sql/sql_export`: 92 of 101 pass; phases 533, 537)
  - [x] `EXPLAIN (SQL)` of SELECT, INSERT (with ON CONFLICT), UPDATE, DELETE, MERGE INTO, RETURNING,
    CREATE TABLE AS and COPY TO from the optimized plan; the `explain_sql` and `explain_sql_strict`
    statement verification
  - [x] scans, filters, projections, aggregates and grouping sets, windows (RANGE offsets too),
    ORDER BY / LIMIT / TopN, DISTINCT (ON), USING SAMPLE, UNNEST, set operations, recursive CTEs,
    joins (inner, outer, SEMI/ANTI, ASOF, positional, lateral), MARK joins with exact NULL results,
    decorrelated joins as correlated subqueries, subqueries, lambdas, `read_parquet` scans, USING KEY
    and `recurring` in recursive CTEs
  - [x] the pivot operator of a PIVOT past `pivot_filter_threshold` values (`LogicalPivot`, `PhysicalPivot`), and
    its SQL (`LogicalPivot::ToSQL`): the aggregates of no rows from a materialized CTE, refused where one is
    volatile or can fail, and the row packed (`ExportRow`) so that all of it runs (phase 274)
  - [x] `date_part` of a constant part named after its unary function for every type (`main.epoch(...)`); the call of
    `test_all_types(...)` in place of its rows; unread columns of DESCRIBE and SHOW rows pruned (`VALUES (NULL)`);
    a Parquet scan that took in `strlen` refused; a recursive CTE MATERIALIZED (or with `cte_inlining` off) runs to
    the end under a LIMIT; a USING KEY recursion runs its recursive part after an empty anchor (phase 533)
  - [ ] the rest of `sql/sql_export` (9 failing, 2026-12-12): secure views (`secure_view_predicates`,
    `secure_view_sql_export`), correlated subqueries (`correlated_metadata`),
    collated aggregate states (`collated_aggregate_state`), `PARQUET_VARIANT` (`parquet_variant_type`), USING KEY
    aggregates over an expression (`recursive_payload_results`), COPY in a CTE (`write_statements`), MERGE planned
    as C++ does, a RIGHT JOIN of only the columns read (`dml_statements`), MARK join plans (`mark_strategies`)
  - [ ] WHEN NOT MATCHED BY SOURCE and CSV/JSON scans stay unsupported, as in C++; data-modifying CTEs
  - [ ] the text of C++ where tests match it (`AS r(column0, ...)` table aliases, its formatter,
    result-type casts); the `*_plan` tests compare C++ plans
- [ ] 40. Logging and error messages (`sql/logging`: 3 failing, `test/logging` passes; phase 523)
  - [x] `warnings_as_errors` refused without a logger; the warning for OFFSET on rows with no order; a failed
    LOAD logged (`Failed to load extension`); FileSystem trace entries of the database file (open, writes,
    close); file log storage's `pintaildb_log_entries.csv` (the runner renames the baseline's file name); the
    runner opens a database per `database:connection` label, as C++ does
  - [ ] `http_url_log_redaction`, `http_response_log_redaction`: need `INSTALL` from a URL (item 49d) and the network
  - [ ] `file_system_logging_attach_deadlock`: the in-memory log storage is not counted against `memory_limit`
- [ ] 40a. The query profiler (`sql/pragma/profiling`: 1 failing, phase 523)
  - [x] `enable_profiling = 'json'`, `profiling_output`, `tracked_metrics` (globs), `profiling_coverage`,
    `legacy_metrics_format`; the grouped JSON of `ToResultTree` with the operator tree
  - [x] measured: query time, CPU time, intermediate rows and size bytes, rows scanned, planner, optimizer
    (per pass) and physical planner times, I/O bytes and operations (WAL writes left out, as in C++),
    checkpoint, attach, WAL write, commit and replay latencies, WAL replay entry count
  - [x] `wal_autocheckpoint_entries`; `disable_checkpoint_on_shutdown` also covers attached databases
  - [x] `operator.bytes_scanned` and `query.total_bytes_scanned`: the compressed column chunks of the Parquet row
    groups read, the CSV buffers read (of `buffer_size`), JSON files; the total is left out when a scan doesn't
    count them, and leaves out what is inside secure views; COPY TO `x.json.gz` writes JSON (`ExtractFormat`)
  - [x] the `query_tree` text output, `pintaildb_available_metrics()`, `enable_profiling()` / `disable_profiling()`
    as table functions; the `Metrics` log entries with the wall-clock bounds of the timing metrics;
    `parser.total_time`, `planner.binding_time` and the physical planner's steps; RESULT_COLLECTOR at the root of
    the operator tree (phase 523)
  - [ ] row groups of local storage (`test_custom_profiling_row_group_metrics_local_storage`): a transaction's
    appended rows share the table's row groups here, where C++ keeps them in a row group of their own; memory
    metrics, secure views
- [ ] 41. **C API** (`pintaildb-capi`): implement `pintaildb.h`, then pass `test/api/capi/*`
  - [x] v1 core (2026-11-26): 319 of the 548 functions of `pintaildb.h` (database, connection, config, query results and
    `pintaildb_value_*`, data chunks and vectors, logical types, prepared statements and binding, extracted statements,
    appender, `pintaildb_value`, date/time helpers, pending results, error data); `unsafe` only at the FFI boundary
    (`src/ffi.rs`), struct layouts checked against `pintaildb.h` (`tests/layout.rs`)
  - [x] a runner (no longer in the repository since phase 505) built the C++ baseline's Catch2 C API tests against `libpintaildb_capi` (missing functions are
    weak stubs that fail only the cases calling them): 101 of 115 test cases of the 11 core files pass; 6 cases that
    read C++ internals were excluded
  - [x] parameter types before binding: while preparing, a parameter is a `BoundExprKind::Parameter` that the first
    implicit cast types (`AddCastToType`), a root left UNKNOWN is ParameterNotResolved; `pintaildb_param_type` reads them
  - [ ] the engine gaps the prepared
    tests reach (preparing EXECUTE, EXPLAIN, CHECKPOINT, PIVOT), real streaming and pending results (pintail
    finishes a query first), `pintaildb_interrupt`, `pintaildb_vector_reference_vector` sharing its buffer
  - [x] user-defined scalar, aggregate and table functions (2026-11-26, phase 92): `pintaildb_create_scalar_function`
    and its setters (varargs, special handling, volatile, extra info, bind with argument expressions, init with a
    local state per thread, errors), function sets, `pintaildb_*_aggregate_function*` (state size / init / update /
    combine / finalize / destructor, sets, extra info, errors), `pintaildb_*_table_function*` with the bind, init and
    function interfaces (parameters, named parameters cast to their types, result columns, cardinality, bind /
    init / local init data, errors), plus `pintaildb_client_context` (connection id) and `pintaildb_expression`
    (return type, foldable, fold). The engine side is `pintaildb_core::function::udf`: the traits `ScalarUdf`,
    `AggregateUdf` and `TableUdf` that the C API implements, and the `UserFunctions` registry of a database
    instance, which the binder reads through `SessionValues::user_functions` (not the catalog, as C++'s system
    catalog has them). The capi_scalar/aggregate/table_functions.cpp files: 18 of 18 cases
  - [ ] user-defined functions: projection pushdown (a table function is always given every column), more than one
    thread for a table function (`max_threads`), the copy callback of scalar bind data (bind data is shared),
    functions in `pintaildb_functions()`, calls qualified with a schema
  - [x] replacement scans and table descriptions (2026-11-26, phase 94): `pintaildb_add_replacement_scan` registers the
    C callback on the database (`DBConfig::replacement_scans`, so every connection sees it, after its own scans;
    the extra data is freed with the database), and the function name, parameters and error it sets become a
    table function call under the table's name, as `TableFunctionRef` (`Error in replacement scan: ...` as a
    Binder Error). The engine's `ReplacementScan` gives a `Replacement`: rows, or a table function with constant
    parameters (`Binder::bind_replacement_function`); `Database::add_replacement_scan` in the Rust API.
    `pintaildb_table_description_create(_ext)`, `_destroy`, `_error`, `_get_column_count/_name/_type` and
    `pintaildb_column_has_default` read `ClientContext::table_info` (a view is no table). The
    test_capi_replacement_scan.cpp and test_capi_table_description.cpp files: 4 of 5 cases (the default harness
    set: 123 of 138)
  - [x] `pintaildb_get_table_names` (2026-11-27, phase 98): `ClientContext::get_table_names` binds the statement in
    `BindingMode::EXTRACT_NAMES` / `EXTRACT_QUALIFIED_NAMES` (`planner/binder/extract_names.rs`): a base table, or a
    name the catalog lacks, is noted (as written when qualified) and bound as a dummy scan, columns and scalar
    functions bind as NULL; views bind as usual, CTEs are not tables. Not ported: PRAGMA expansion first, the names
    of CREATE TABLE, clearing a star's EXCLUDE/REPLACE lists
  - [x] Arrow (2026-11-26, phase 95, `src/arrow_c/`): the deprecated `pintaildb_query_arrow*` / `pintaildb_arrow_*` /
    prepared-statement functions, `pintaildb_result_arrow_array`, `pintaildb_to_arrow_schema`,
    `pintaildb_data_chunk_to_arrow`, `pintaildb_schema_from_arrow`, `pintaildb_data_chunk_from_arrow`, the arrow options,
    `pintaildb_arrow_scan` / `pintaildb_arrow_array_scan` (a temporary view over a user table function) and
    `pintaildb_destroy_arrow_stream`. Export goes through arrow-rs (`arrow::ffi`, a vector at a time, with C++'s
    types and the options `arrow_lossless_conversion`, `produce_arrow_string_view`, `arrow_large_buffer_size`,
    `arrow_output_list_view`, `arrow_output_version`); import reads the C structs directly (unaligned buffers,
    views, dictionaries, decimals of 32/64/128 bits, nested types), copying the values, with the array kept alive
    by its vectors (`Vector::set_auxiliary`). test_capi_arrow.cpp: 9 of 9 cases
  - [ ] Arrow: unions and run-end encoded arrays (import and export), geometry/variant/bignum import, decimal
    formats without the `,128` C++ writes, the options of a `pintaildb_result` (`pintaildb_result_get_arrow_options` and
    `pintaildb_result_arrow_array` use the defaults), zero-copy import
  - [x] cast functions and custom types (2026-11-27, phase 98): `pintaildb_create_cast_function` and its setters,
    `pintaildb_register_cast_function` (cast mode, `set_error`, `set_row_error`, extra info) and
    `pintaildb_register_logical_type`. The engine keeps registered casts (`udf::UserCast`, looked up as
    `MapCastInfo::GetEntry` with `RelaxedTypeMatch`) and types in `UserFunctions`; an explicit CAST / TRY_CAST
    binds to a registered cast first (`Binder::bind_user_cast`), type names fall back to the registered types,
    which `pintaildb_types()` lists under `system.main`. Registered casts are implicit casts too (phase 101):
    `cast_rules::implicit_cast` (`CastFunctionSet::ImplicitCastCost`) gives a registered cast's
    `implicit_cast_cost` before the rules, and an implicit cast to its pair of types runs it
    (`BoundExpr::add_cast`); the casts are those of the database whose statement binds on the thread
    (`RegisteredCastsGuard`). Not ported: `pintaildb_create_type_info`.
    capi_custom_type.cpp: 2 of 2
  - [x] copy functions and the file system (phase 98): `pintaildb_create_copy_function` with bind / global init / sink
    / finalize and their infos, `pintaildb_copy_function_set_copy_from_function`, `pintaildb_register_copy_function`;
    COPY ... (FORMAT name) binds to a registered function (`Binder::bind_user_copy`): COPY TO plans
    `LogicalOperatorKind::UserCopyTo` (`execution/user_copy.rs`), COPY FROM an INSERT from the function's table
    function with the table's columns as its columns (`TableUdfBindInput::expected_*`). The file system of a client
    context (open options, handles: read/write/seek/tell/size/sync/close, error data) is the local file system.
    capi_copy_function.cpp and capi_file_system.cpp: 2 of 2
  - [x] profiling and logging (phase 98): `pintaildb_get_profiling_info` and `pintaildb_profiling_info_*` walk the
    `QueryProfileResult` tree (`QueryProfile::to_result_tree`) the connection keeps of its last profiled statement
    (prepared statements are profiled too); `pintaildb_create_log_storage`, its setters and
    `pintaildb_register_log_storage` (`logging::LogStorageCallback`, selectable with `SET logging_storage`).
    test_capi_profiling.cpp 9 of 9, test_capi_logging.cpp 2 of 3 (a failed checkpoint at shutdown is not
    logged), test_capi_streaming.cpp 3 of 5 (query progress, a partly read streaming result in a transaction)
  - [x] the instance cache (phase 98): `pintaildb_create_instance_cache`, `pintaildb_get_or_create_from_cache` (the
    `GetCacheKey` of the path, lower case on macOS/Windows; unnamed in-memory databases are not kept; a different
    configuration is C++'s ConnectionException), `pintaildb_destroy_instance_cache`. test_capi_instance_cache.cpp:
    5 of 5
  - [x] catalog, threading, `pintaildb_geometry_type_get_crs` (phase 98): `pintaildb_client_context_get_catalog` (while
    a query runs on the context's connection, as C++ requires a transaction), `pintaildb_catalog_get_entry` and the
    entry getters; the threading functions (no task queue for client threads: `pintaildb_execute_tasks_state` waits
    for `pintaildb_finish_execution`). capi_catalog.cpp 1 of 1, test_capi_geometry.cpp 3 of 3
  - [x] the rest of v1 (2026-11-28, phase 101): all 548 functions of `pintaildb.h`.
    `pintaildb_create_config_option`, its setters, `pintaildb_register_config_option` and
    `pintaildb_client_context_get_config_option`: a database's global `SettingValues` hold the extension options
    registered at run time (`settings::ExtensionOption`, `DBConfig::AddExtensionOption`), which SET / RESET (their
    type, default and default scope), `current_setting`, `pintaildb_settings()` and `settings::lookup_setting`
    (`TryGetCurrentSetting`, with the scope) know. `pintaildb_appender_create_query` (`QueryAppender`): the rows are a
    NOT MATERIALIZED CTE of the query's one INSERT / DELETE / UPDATE (`BaseAppender::ParseStatement`,
    `ClientContext::append_query`), and the table appender runs C++'s `INSERT INTO catalog.schema.table[(columns)]
    FROM __pintaildb_internal_appended_data` the same way. Preparing an unknown PRAGMA fails as running it does;
    `pintaildb_api` (`capi`) and `custom_user_agent` are set when a database opens; `PRAGMA user_agent`.
    The default harness set (27 files): 167 of 179 cases. Still failing: the 7 prepared cases above (EXPLAIN /
    EXECUTE / PIVOT / ALTER that expands, real streaming), the 2 streaming cases and the logging case above,
    `pintaildb_vector_reference_vector` sharing its buffer, and preparing `CREATE TABLE ... AS SELECT ?` in a
    v1.5 database (the tuple storage version gate)
  - [ ] then v2 (`src/main/capi/v2`)
- [ ] 42. **CLI shell** (`crates/pintaildb-cli`, the `pintaildb` binary). Against `tools/shell/tests` it passes
  150 of `test_shell_basics` (C++ 1.5.6: 141), all of `test_dump`, `test_errors`, `test_import`,
  `test_table_metadata_rendering` and `test_shell_rendering`
  - [x] batch and interactive input (rustyline, history in `~/.pintaildb_history`, highlighting as you type),
    the command-line options, `-c`/`-s`/`-cmd`/`-f`/`-init`/`~/.pintaildbrc`, bail, echo, safe mode
  - [x] every output mode: duckbox (`box_renderer.rs`, a port of `box_renderer.cpp`), box, column, table,
    markdown, latex, line, list, tabs, csv, html, tcl, ascii, quote, json, jsonlines, insert, trash
  - [x] the dot commands but those listed below; `.tables`, `.databases` and DESCRIBE draw table
    metadata (`shell_render_table_metadata.cpp`); error and SQL highlighting (`shell_highlight.cpp`)
  - [x] `_` as the last result (through the new `Connection::add_replacement_scan`); opening or attaching a
    Parquet, CSV or JSON file (`OpenFileStorageExtension`); COPY to and from stdin, stdout and stderr
  - [ ] EXPLAIN and `query_tree` profiling need the engine's text tree renderer (`text_tree_renderer.cpp`),
    which prints `RANGE` boxes where the engine prints an indented plan
  - [ ] `getenv` and `shell_history` (functions the shell extension registers; the shell can register them
    itself), `-serve` / `-connect` (the quack protocol), agent mode, `.manual`, `.edit`, `.log`, the pager,
    `.progress_bar`, `.prompt`, highlighting of duckbox results, the `.help` layout,
    `pragma_version` / `version()` (the shell prints the crate version)
  - [x] autocomplete: Tab completes dot commands from the command table and SQL with `sql_auto_complete`
    (the baseline's autocomplete extension, built in: all 27 files of `test/sql/function/autocomplete` pass)
  - [ ] the shell's grammar extension (`shell_grammar_extension.cpp`: a bare expression list or table name
    runs as a query, `tbl;` is `SELECT * FROM tbl`); without it Tab offers no `;` after a bare name.
    linenoise cycles through tied completions in place, rustyline lists them on a second Tab
  - [ ] engine gaps the tests reach (`SET TimeZone` works since item 50): `integer_division`,
    `preserve_identifier_case`, `lock_configuration`, CSV cardinality estimates for pipes
- [ ] 43. **Rust API** (`crates/pintaildb`)
  - [x] `Appender` (rows into a table, flushed as an INSERT: constraints, triggers and the WAL as for any INSERT)
  - [x] Arrow `RecordBatch` export with C++'s default types (`Connection::query_arrow`, `record_batches`)
  - [x] `Relation`: table, values, filter, project, aggregate, order, limit, distinct, joins, set operations, as SQL
  - [x] results a chunk at a time (`Connection::stream` / `fetch`), from the materialized result
  - [ ] results streamed while the query runs (the executor materializes them); appending Arrow batches;
    `Relation` from Rust closures and its own query plans rather than SQL text
- [x] 44. Connection tests (`sql/connect`: 2 pass, 5 skipped)
  - [x] `CONNECT` and `DISCONNECT` (phase 519): no database PintailDB attaches supports CONNECT, so each form gives
    the error C++ gives for it; `CONNECT '<path>'` attaches the path and detaches it again. `CONNECT TO EXTERNAL
    RESOURCE` is not ported. The 5 skipped files need a database type that supports CONNECT

## Phase 13: Performance (under way)

- [x] 45. Benchmarks: `tools/benchmark` (`benchmark_runner`) ports the C++ baseline's runner and reads its
  `.benchmark` files (templates, includes, arguments, caches, `result`/`result_query`/`assert`); the
  Criterion benches `pintaildb-common/benches/executor.rs` (vector kernels) and `pintaildb/benches/kernels.rs`
  (scan, filter, aggregates, join, sort, top-N, window, casts on a million rows)
- [ ] 46. Runs against C++ baseline: `.github/workflows/benchmarks.yml` (started by hand since 2026-12-11, to save
  Actions minutes) times TPC-H SF1, TPC-DS SF1 and micro benchmarks on both engines (`--engine=both`, the `reference` feature); `CALL dbgen` / `CALL dsdgen`
  are carried out with pintail's own generators (`tools/benchmark/src/datagen.rs`)
  - [ ] ClickBench (its data is downloaded) and storing the numbers of each run over time
- [ ] 47. Faster kernels: monomorphized code, SIMD, a perfect hash aggregate, the salt/pointer hash table design
  - [x] threads for tables in their file (a row group per morsel) and for both inputs of delim joins
  - [x] reading the file: one-load bit unpacking, contiguous vector copies, shared strings in scan buffers,
    one string buffer per segment scan, `Vector::set_strs`
  - [x] dictionary vectors for DICT_FSST string columns, comparisons and group lookups on their entries
  - [x] a partitioned, parallel aggregate finalize for many groups; a Top-N boundary
  - [x] vectorized decimal scale-ups, date parts, CASE results; LIKE with substring search
  - [x] join partitions as one hash table of distinct keys (one hash per key) with their rows in one array
  - [x] filters applied while a row group is read from its file, conjunct by conjunct, reading the other
    columns only for the rows that pass (`TableSource::fetch_rows`)
  - [ ] the rest of the hash join probe (C++'s salted pointers, prefetching), group keys without a byte
    key per row, aggregate states not behind an enum per row, selective reads of dictionary strings and of
    DELTA_FOR / RLE / ALP segments, morsels smaller than a row group
- [ ] 48. v1 gate: TPC-H SF10 geometric mean ≤ 1.5× C++ baseline, and no query slower than 3×. The runner
  prints the gate after `--engine=both`. Latest (phase 495, 2026-12-11, SF1 against the C++ baseline's 2.0.1 build on a file it
  wrote): TPC-H 0.65× at 1 thread and 0.76× at 8; TPC-DS 0.97× at 1 thread and 1.24× at 8.
  Earlier numbers: on TPC-H SF1 (8 threads, all 22 answers correct) pintail is at
  1.53× (none above 3×: Q21 2.7×; Q02 0.5×, Q08 0.95×), from 12.7× at the start of item 47.
  SF10, both engines on the file C++ wrote: 0.58× on 2026-11-22 after part 71, all 22 answers correct (none above
  3×: Q18 1.10×, Q13 0.97×, Q16 0.84×, Q09 0.81×; Q06 0.32×, Q15 0.21×), with the load average 5 at the start and 18
  at the end; Q18 took 1.28s against C++'s 1.16s, while timed on its own it is the same before and after part 71
  (about 1.1s). Before that, 0.60× after part 69 (Q09 0.96×, Q13 0.93×, Q18 0.86×) with the load average 4 at the
  start and 16 at the end; 0.60× after part 67 (Q18 0.93×, Q16 0.91×) with the load average 10 at the
  start and 13 at the end; 0.65× after part 65 (Q13 and Q21 0.94×) with the load
  average 19 at the start and 27 at the end; 0.64× after part 63 (Q10 0.96×, Q09, Q13, Q18 and Q21
  0.93×) with the load average 4 at the start and 14 at the end, the quietest run yet; 0.63× after part 60 (Q22 1.44×, Q16 1.07×,
  Q10 1.06×) with the load average rising from 10 to 32, which slowed C++'s Q01 to 0.85s from its usual 0.5s;
  0.68× after part 52, the GROUP BY rewrite done (none above 3×: Q01 1.49×, Q09 1.10×; Q10 0.97×, Q18 0.73×,
  Q15 0.17×), with the machine's load average rising from 18 to 58 during the run. Earlier that day: 0.71× after part
  49 (Q18 1.14×) under a load of 20 to 53, which slowed C++ well past its usual times. On 2026-11-20: 0.67× after part 44 (Q10 1.31×) under a load rising from 45 to 157,
  which says least of all, 0.89× after part 42 (Q10 1.97×)
  with the load falling from 43 to 14, 1.09× after parts 39 and 40, 1.20×, and before that 1.27× and 1.37×
  under heavier load, with Q18 and Q14 above 3× in them. The gate passes; measure once more on a quiet machine
  before ticking this. Q10 then took 18% less: a GROUP BY writes the keys of a
  chunk's rows into one buffer and makes a key only for a new group, and threads read blocks of the file at once
  (`pread`), where they took turns. The distinct values of each column, which the join order starts from, are
  kept in the file as C++ keeps them (`DistinctStatistics`, as `HLL_V2`, and read of older files as `HLL_V1`):
  the first query of a file at SF10 took 16–27s counting them from all the rows, and takes under a second. Q06
  then took 0.35s warm against C++'s 0.09s: the blocks of a file stay in memory up to `memory_limit` (C++'s
  buffer pool) where 256 MiB of them did, a scan keeps the metadata of the columns it read, and comparisons of
  an integer column with constants are a range of its values; warm Q06 takes 0.06s against C++'s 0.05s. Q10
  then took 3.3s of CPU warm where C++ takes 1.0s: the keys of a GROUP BY are written a column at a time, a join
  filter loops over a flat column, and the strings of the few rows of a group a filtered scan wants are decoded
  each from its entry, where all of the group's were; that takes 20% of the CPU off (2.6s). A join's build side
  keeps the strings of its input where they are rather than copying them under its lock, and a Top-N compares a
  row's key with its boundary in one buffer: warm Q10 takes 0.49s from 0.57s, against C++'s 0.23s, with 2.5s of
  CPU against 1.1s. A plain GROUP BY now finds its groups in a hash table over the row format, by the hash of
  their columns and a comparison with their rows (docs/GROUP_BY_REWRITE.md), and merges threads' tables by
  partition: Q18 1.07s from 1.49s, Q10 0.37s from 0.40s. Q01 took 4.4s of CPU warm where C++ takes 1.2s: a
  sum over few groups adds a chunk into four banks of sums per group, so that an addition doesn't wait for the
  one of the row before, and a binary operation over dictionaries without NULLs loops by the kind of selection
  of each side: 3.5s. A range of a dictionary is a window on its selection rather than a copy of its indices,
  and sums take the banks too where a column has a validity mask without NULLs: 3.4s. Bit-packed values unpack
  32 at a time by code for their width, DICT_FSST indices straight into `u32`s, and a filter's rows of a
  dictionary are a gather: 3.15s. An expression that an aggregate or a projection computes twice is computed once
  below it (`CommonSubExpressionOptimizer`): 2.8s. The loops of arithmetic inline their operation, with overflow
  errors made apart, and `count_star` counts each group's rows apart: 2.7s. A range filter on a flat column keeps
  its rows without a branch, a group's selection is no longer gathered through while it is all the group's rows,
  and fixed-width columns decode into their vectors' memory: 2.5s, and a filtered count over lineitem takes 0.22s
  of CPU from 0.54s. Q22's scan of customer read all its columns, below the column select that hides the marker
  of an IN list's MARK join; the unused columns pass narrows that select and goes on below it, and a hash join
  prefetches the keys of 32 probe rows' candidates before it compares them: Q22 0.58s of CPU from 0.93s, Q03 1.02s
  from 1.18s. Q10's GROUP BY hashes strings of customer rows that the join reads in the order of the orders, so
  hashing prefetches the string entries of 32 rows and then the bytes of those not inlined before it hashes them,
  and the join filter's Bloom check prefetches its blocks: Q10 1.8s of CPU from 2.0s. A scan checks a join filter
  over a whole row group's values at once rather than through chunks of 2048 for the expression executor, selected
  rows of a bitpacked column are fetched in u64 with a store of their width each, and RIGHT SEMI and RIGHT ANTI
  joins pair no probe rows with build rows that matched already: Q21 about 12% fewer cycles. A group table lookup
  asks for the entry of the row 32 rows ahead, so that the reads of a table larger than the caches overlap: Q18,
  whose subquery groups 60M rows into 15M groups, about 14% fewer cycles (5.0s of CPU from 6.0s). Threads handing
  a hash join their build chunks only record them while they hold the build, which copies them into its columns
  when it finishes or spills, a column per thread (in Q09 threads waited for the lock about a third of their time),
  and a probe asks for the build rows of the probe rows ahead: Q09 0.44s from 0.51s. pintail
  had no way to load SF10 itself, as an append kept its rows in memory (more than 2 GiB failed); appends now write
  their full row groups to blocks as they fill (an INSERT of 80M rows takes 90MB). pintail now loads SF10 into its
  own file (COPY of the `.tbl` files: lineitem 24s against C++'s 22s, the rest under 5s each; at most 710MB
  resident, where C++ takes 2.2GB; 2.78GB of file against C++'s 2.79GB), and all 22 queries on that file match
  `answers/sf10`. A CSV file larger than a buffer (32MB) is sniffed on its first buffer, unless a scan of the
  sniffer gets to its end, and read a buffer at a time. It is scanned on threads at once, in parts of 8MB that
  start after a `\n` that ends a row, each read of the file: any `\n` until the first quote or escape, then the
  state machine runs on to the row ends (C++ guesses where a part starts, which a quoted newline can fool, and
  stops when its guess was wrong). An 8M-row file with quoted values loads in 2.4s on 8 threads, from 10.1s on
  one, where C++ takes 3.5s. An INSERT appends the parts in
  order; threads claim the row groups they fill, encode them with no lock held, and place them in the order of
  their rows, so the file is the one a single thread writes. An error is the one a scan of the whole file finds

## Phase 14: Extensions (49a–49c done, phase 421)

PintailDB has its own extension system, not compatible with the C++ baseline's (decided 2026-12-08). The design is in
[`RUST_PORT_PLAN.md`](../../RUST_PORT_PLAN.md) §6, Phase 14: a versioned C ABI of PintailDB's own
(`pintaildb-extension-abi`), a Rust SDK for extension authors (`pintaildb-extension`) and a loader
(`pintaildb-ext-host`). Extensions PintailDB ships stay compiled in; those built on the SDK (excel) register through
the same ABI as a loaded one.

- [ ] 49. Loadable extensions, so `LOAD` works with `.pintaildb_extension` files
  - [x] `unsafe` is allowed in `pintaildb-ext-host` and `pintaildb-extension`, at the FFI boundary only (agreed
    2026-12-08; CLAUDE.md §3)
  - [x] 49a. scalar functions end to end: ABI v1, the SDK and its `export_extension!` macro, the host, the file footer
    (magic, ABI version, name, version, platform) checked before any code loads, `LOAD 'path'` with
    `allow_unsigned_extensions` / `-unsigned`, a demo extension in `extensions/demo`. Tests: load and call it; a
    wrong ABI or platform is refused; a panic is a query error. Done (phase 421): ABI 1.0 with a generated C header
    that a test compiles; the 512-byte footer (`pintaildb-pack` appends it); `LOAD 'path'` (a path, or a name ending
    in `.pintaildb_extension`) checks it, needs `allow_unsigned_extensions`, refuses signed files until signatures
    are checked, and refuses a code name other than the footer's before anything registers. A file loads once per
    database; a library is never unloaded. `crates/pintaildb-database/tests/extension_load.rs` covers all of it
  - [x] 49b. table functions (named parameters, projection pushdown), aggregates, copy functions, replacement scans and
    settings, for every column type including nested ones. Done (phase 421): data crosses a chunk at a time as host
    vectors read and written through typed slices; the demo's copy format round-trips `test_all_types()`. Left:
    - GEOMETRY's CRS and other type modifiers beyond width, scale, children, enum values and alias do not cross
    - `PtColumn::sel` is always null in v1 (the host flattens first); the SDK honours it if a later host sets it
    - a scalar bind has no per-thread local state, and aggregates have no window, order-dependent or DISTINCT-aware
      callbacks; table functions have no filter pushdown, parallel scans or progress
    - a failed registration in the middle of an init leaves the earlier ones registered
    - `allow_unsigned_extensions` can be SET while the database runs (C++ refuses turning it on then); with
      `lock_configuration` it cannot
  - [x] 49c. `pintaildb-excel` built as a `.pintaildb_extension` too, with its upstream tests passing against the loaded
    build. Done (phase 421): `pintaildb-excel` is written on the SDK; `extensions/excel` builds the library, and
    `pintaildb-database` links the same code in (feature `excel`) through `load_static`. The 36 upstream files
    (`ext-src/duckdb-excel/test/sql/excel`) pass both ways: linked in, and with the runner built
    `--no-default-features` (no excel linked) and `PINTAILDB_EXTENSION_DIR` naming where `excel.pintaildb_extension` is
  - [ ] 49d. `LOAD x` from `~/.pintaildb/extensions/<abi>/<platform>/`, `INSTALL x FROM 'path'`, `FORCE INSTALL`, the
    `pintaildb_extensions()` columns for loaded extensions, autoloading when a function is unknown
  - [ ] 49e. an extension repository for `INSTALL x` and `UPDATE EXTENSIONS`, and a PintailDB key in
    `signing::BUILT_IN_KEYS` for its own extensions. Signatures themselves are done (phase 518): ed25519 in the
    footer's signature slot, `pintaildb-pack keygen`/`sign`/`info`, and `trusted_extension_keys`
  - [x] the C++ baseline's own extension tests marked as not applying (phase 516). 36 of the 40 failing files in
    `test/extension` and `sql/extensions` load test extensions of the C++ build, test its extension repositories,
    or expect json, parquet or core_functions to be missing; the runner skips them as "not applicable", from the
    list in `tools/sqllogictest/src/not_applicable.rs`. The other 4 now pass: `LOAD` of a file that is not a
    `.pintaildb_extension` is a Permission Error, `LOAD` of an unknown name suggests the closest known one, and
    ATTACH for writing refuses an extension file's name, as COPY does
- [x] 50. ICU: time zones and collations, built in (phases 181, 190, 197 and 389). All `sql/timezone` files pass
  (`test_icu_calendar_properties` with `--slow`). Phase 389 added what the remaining ICU tests reach:
  - `make_timestamptz` and `make_timestamp` errors as ICU raises them, `date_sub` of TIMESTAMPTZ with ICU's
    `fieldDifference` (months and years), era, decade, century and millennium of ICU years (counted from 1 BC)
  - the unary ICU `date_part` specializations (`epoch`, `era`, `julian`, `isoyear`, `timezone*`) and named
    arguments of `date_part` / `date_trunc`
  - `CONSISTENT_WITHIN_QUERY` per overload in `pintaildb_functions()` and in the index binder, which refuses keys
    that read the session's time zone (casts, `strftime`, `strptime`, zoned date parts)
  - no monotone rewrites, zone-map ranges or statistics bounds for the TIMESTAMPTZ parts ICU leaves unannotated
    (`year`, `decade`, `century`, `millennium`, `yearweek`; `date_trunc`, `date_diff`, `date_sub` of those units);
    calendar fields that pass `i64` at the ends of the range (`isoyear` of the largest TIMESTAMPTZ in a zone east
    of UTC)
  - `time_bucket` of TIMESTAMPTZ_NS with an offset as the C++ baseline computes it, `range` of TIMESTAMPTZ that
    overflows failing at bind
  - [ ] `test/sql/optimizer/consistent_within_query_optimizations.test`: needs functions that are consistent within
    a query (`age`, `now`, `date_diff(.., now())`) folded at plan time, with prepared statements planned again at
    each execution
  - not ICU, in files that require it: `summarize_nanosecond_types` (`avg` of TIME_NS), `extension_function_error`
    (tpch), `variant_cast_pushdown_semantics` (VARIANT to ENUM error), `table_at_clause` (AT clauses),
    `test_value_functions` (`user`), `set_statement` (quoting in the option error), `set_scoped_time_zone_schema`
    (`SET LOCAL SCHEMA`), the slow `pintaildb_functions()` test (parameter names `col0`); `autoloading_types`,
    `install_and_load` and `prepared_time_zone_remote_catalog` need other extensions
- [ ] 51. delta and spatial. httpfs (S3 and HTTP) is compiled in as `pintaildb-httpfs`, excel (`read_xlsx`,
  COPY TO/FROM xlsx, `text`/`excel_text`) as `pintaildb-excel` (phase 342), aws (the `credential_chain` secret
  provider, the `aws_default` secret storage, `load_aws_credentials()` and credential refresh) as `pintaildb-aws`
  (phase 375; what it leaves out is in `docs/OBJECT_STORAGE_DESIGN.md`, "Done, phase 375"), azure (`az://`,
  `azure://`, `abfss://`, the `azure` secret and its settings) as `pintaildb-azure` (phase 376; what differs from the
  C++ baseline is in [`OBJECT_STORAGE_DESIGN.md`](OBJECT_STORAGE_DESIGN.md) §6), and inet (the INET type, its casts,
  `host`, `family`, `netmask`, `network`, `broadcast`, `+`/`-`, `<<=`/`>>=`, `html_escape`/`html_unescape`) as
  `pintaildb-inet` (phase 377). INET is the extension's STRUCT under the name INET, registered with
  `UserFunctions::register_type`; its casts to and from VARCHAR are registered for the process
  (`pintaildb_common::types::register_extension_type`), so nested casts and result text use them; `+`/`-` are
  overloads of the built-in operators that a call with an INET argument binds among. All 12 upstream test files
  pass, and 44 probes give what the C++ baseline 2.0.1 gives with the extension loaded, but for one: an IPv4 address
  that adds too many quibbles to an IPv6 one (`'1:2:3:4:5:6:7:1.2.3.4'`) is an error here, where the extension
  writes past its array and the C++ baseline aborts.
  - [x] azure: requests through an HTTP proxy, and HTTP logging with its redaction (phase 780)
  - [ ] azure: the `test/sql/proxy` files with squid, and `http.test`, `fs_logs.test` and `http_log_redaction.test`
    against Azurite
  - [x] azure: `Azure HTTP Stats` in EXPLAIN ANALYZE (phase 786; `azure.test` and `azure_etag.test` not run since)
  - [x] httpfs: `HTTPFS HTTP Stats`, the same box for HTTP and S3 requests (phase 787; the request counts of
    `metadata_cache.test` and `parquet_glob_s3.test` not compared since)
  - [x] httpfs: partitioned globs list no further than their types need, and `union_by_name` reads schemas in parallel
    while the glob is listed (phase 795)
  - [x] httpfs: a filter on hive partitions leaves directories out of an S3 glob's listing (phase 806)
  - [x] azure: globs are listed as files are asked for, and a filter on hive partitions leaves directories out of the
    listing (phase 844)
  - [ ] azure: the read buffer and `azure_context_caching` (the settings are accepted and do nothing)
  - Object storage, what is left to choose from (listed 2026-12-20; none is planned yet, in the order suggested):
    - [ ] a filter on hive partitions leaves directories out without `hive_types` too. Types detected from the values, the
      default, need every file at bind (phase 795), so the filter comes too late to save listings (phases 806 and 844)
    - [ ] runs against real storage, as the listing work of phases 795, 806 and 844 has only seen the tests' own servers:
      `tools/s3_acceptance/run.sh` again on MinIO, the azure tests above on Azurite, then S3 and Azure accounts
    - [ ] azure: list several directories at once, as S3 globs do (`s3_list_concurrency`)
    - [ ] a filter on the file name shortens a listing
    - [ ] the server gets its S3 keys from the machine's role (an instance's or container's), not only from a file or the
      environment
    - [ ] `allowed_paths` applies to `ca_cert_file`, as in C++, which reads it through the database's file system
- [x] 51a. encodings (phase 378): `pintaildb-encodings`, compiled in behind the default `encodings` feature of
  `pintaildb-database`. `read_csv(encoding := ...)` takes the extension's 1,348 names (990 ICU tables, 692 distinct, with
  Python's codec names as aliases, in any case), and `pintaildb_encodings()` lists them with the reader's own
  three. The tables are data read out of the extension's generated maps by `tools/generate.py`
  (`data/tables.zst`, 260 KB); a table is unpacked the first time a file is read in it. The CSV reader takes
  encodings from outside through `ExternalEncodings` in `execution/csv.rs`. All 9 upstream test files pass (with
  the baseline's name for `pintaildb_encodings()` read as ours), and the 990 sample files decode byte for byte as the
  extension's `Decode` does over its own maps. Against the C++ baseline 2.0.1 with the extension loaded, files in
  Shift-JIS, GBK, Big5, EUC-JP, KOI8-R, windows-1251, cp037 and latin1 read the same, `pintaildb_encodings()` lists
  the same 1,351 names and sizes, and a byte a table does not map gives the same "This file is not <encoding>
  encoded" error (which now names the encoding the options give, not always utf-8). Left:
  - [ ] the CSV reader decodes a file in another encoding whole, not a buffer at a time, as it does latin-1 and
    utf-16; a file larger than memory in one of them is not streamed
  - [ ] `test/sql/copy/csv/test_encodings.test_slow:21` expects 'Shift-JIS' to be refused, which holds only
    without the extension; with it built in, `shift-jis` is one of its names
  - [ ] the error for an unknown encoding does not list the encodings there are, as the C++ baseline's does
  - [ ] (not from this port) the invalid-unicode error of the scan shows the row it is on as "Original Line",
    where the C++ baseline shows the line before it; with `header=true` and a bad header the C++ baseline gives
    "CSV Error on Line: 1" where pintail gives "File: <path>"; both are the same for utf-8
- [x] 51b. avro (phase 379): `pintaildb-avro`, compiled in behind the default `avro` feature of `pintaildb-database`.
  `read_avro(path or list, ...)` with the multi-file options (globs, lists of paths or of file structs, `filename`,
  `union_by_name`, hive partitions), `read_single_avro_file`, `avro_metadata`, COPY TO avro (`CODEC` null, deflate,
  snappy, zstandard or bzip2, `ROOT_NAME`, `FIELD_IDS`, `METADATA`, `SANITIZE_FIELD_NAMES`) and COPY FROM avro, and a
  replacement scan for `*.avro`. The crate reads and writes the container format itself (the extension uses
  avro-c), decodes straight into typed vectors, and writes the schema text as avro-c re-serializes it. `AvroReader` reads one file chunk by chunk from Rust (for
  the iceberg manifests). Engine changes: a COPY without FORMAT takes a copy function an extension registered from
  the file's extension, as `ExtractFormat` does (`planner/binder/user_functions.rs`), and `reader_hive_columns`
  gives extensions the hive partitions of their files (`planner/binder/copy.rs`). Of the 30 upstream test files,
  26 pass, `write_failure.test` needs Linux (`/dev/full`), and 3 fail on what is listed below. Against the C++
  baseline 2.0.1 with the extension loaded, DESCRIBE, the rows and `count(*)` of all 50 test files are the same
  (the two TIMESTAMPTZ files in UTC: 2.0.1 shows them in the local time zone through ICU), and so are the errors
  of 13 failing calls. Left:
  - [ ] `RETURN_STATS` and `PARTITION_BY` for copy functions an extension registers (`execution/user_copy.rs`):
    `written_statistics.test`, `block_boundary.test:35`
  - [ ] `read_avro`'s `hive_types`, `schema` and `column_statistics` are refused as not implemented
  - [ ] a table function's error has no `LINE 1:` position under it, as the C++ baseline's has
  - [ ] the `*.avro` replacement scan is ours: the C++ baseline's extension registers none, so there
    `FROM 'x.avro'` fails
  - [ ] `sanitize_field_names.test:88`: the extension expects `SANITIZE_FIELD_NAMES NULL` to reach it; the C++
    baseline's `BindCopyOption` (which pintail follows) refuses a NULL COPY option first
  - [ ] the installed 2.0.1 extension is older than the source ported (4d95356): it writes schema fields as
    `{"name":..,"type":..}` without field ids first and has no `SANITIZE_FIELD_NAMES`; pintail follows the source
- [x] 51c. fts (phase 423): `pintaildb-fts`, compiled in behind the default `fts` feature of `pintaildb-database` (and in
  sqllogictest's `require fts`). Ported from the extension at 2266e67: `PRAGMA create_fts_index` with all its options
  (stemmer, stopwords, ignore, strip_accents, lower, overwrite, tokenizer, incremental, cluster_terms,
  layered_search), `drop_fts_index` and `create_fts_boolean_query_macros`. Like the extension, these pragmas give SQL
  built from the extension's own templates (`src/sql`, unchanged): the `fts_<schema>_<table>` schema with its
  tables, `match_bm25`, the field-scoring, layered and JSON boolean query macros, and the triggers that keep an
  incremental index up to date. Also ported: `stem` with all 36 of Snowball's languages and their aliases, and
  `fts_tokenize_opensearch_standard`. The stemmers are libstemmer's generated C, translated to safe Rust by
  `tools/translate_snowball.py`, and stem byte for byte as the C++ baseline 2.0.1 with fts loaded does in every
  language. Engine changes:
  - extensions can register pragma functions (`UserPragma`, `PragmaUdf`, `PragmaContext` in `function/udf.rs`). The
    statements a pragma gives run as statements of their own, each taking its database's locks and routed to the
    attached database it names (`pintaildb-database/src/user_pragma.rs`).
  - `common_subplan` keeps a `rowid` that an expression asks for in a scan's projection.
  - DROP SCHEMA `db.schema` drops the schema in an attached database.
  - DETACH of the database the connection opened checkpoints it and releases its file, so it can be attached again.
  - trigger dependencies remember their schema, so dropping `s1.t` no longer counts triggers that read `s2.t`.
  - join ordering keeps each operator's statistics while one `stats` call works them out. The statistics of a join
    worked out those of its relations a second time, which doubled at every level of nesting: the JSON boolean
    query macro took 88 s to plan in debug, and now takes 3 s.

  Of the 20 upstream test files, 18 pass. The other 2 (`issue_12330`, `issue_13866`) `require noalternativeverify`,
  a misspelling the C++ runner also skips. The known-passing files of the optimizer, join, cte, catalog, attach,
  storage, pragma, index, alter, transaction and trigger directories still pass, except 2 that time out over HTTP.
  Against 2.0.1 with fts loaded, `match_bm25` scores (with `fields`, `k`, `b` and `conjunctive`) and the dict,
  docs, terms and stats tables of an index are the same. Left:
  - [ ] the 2.0.1 build of fts is newer than the source ported (623ee80) and adds a `fts_<schema>_<table>.index_metadata`
    table; pintail follows the source
  - [ ] `EXECUTE` of a prepared PRAGMA that an extension registered runs its statements under the lock the EXECUTE
    holds, and would wait on itself if one of them commits to a database file
  - [ ] an unqualified table in a trigger body still counts as a dependency in every schema

- [x] 51d. iceberg (phase 422): `pintaildb-iceberg`, compiled in behind the default `iceberg` feature of
  `pintaildb-database` (which turns on `avro`). Reads Iceberg tables from files and object storage, from the extension's source
  at 4c0c087: `iceberg_scan`, `iceberg_metadata`, `iceberg_snapshots`, `iceberg_history`,
  `iceberg_refs`, `iceberg_partition_specs`, `iceberg_manifests` and `iceberg_files`, with `version`,
  `version_name_format`, `metadata_compression_codec`, `allow_moved_paths`, `snapshot_from_id` and
  `snapshot_from_timestamp`, version-hint and guessed versions (`unsafe_enable_version_guessing`), format
  versions 1 to 3. Manifest lists and manifests are read with `pintaildb_avro::AvroReader`; sequence numbers and
  first row ids are inherited as the spec says. `iceberg_scan` becomes a query over `read_parquet` with a `schema`
  keyed by field id, so schema evolution (renames, added columns with their initial defaults, type promotion) is
  the parquet reader's; identity-partition columns come from the manifest when the files lack them; positional
  deletes, Puffin deletion vectors (verified unless `iceberg_unsafe_skip_puffin_verification`) and equality deletes
  are anti joins, with data files grouped by the equality deletes that apply to them. Engine change: a table UDF
  can return the SQL it stands for (`TableUdf::bind_replace` in `function/udf.rs`), with typed `$name` parameters,
  bound in its place (`planner/binder/user_functions.rs`); bind inputs can read settings (`try_setting`).
  `read_parquet` takes a `name_mapping` (Iceberg's `schema.name-mapping.default` JSON) with a `schema` keyed by
  field id: a file column without a field id is the column whose id the mapping gives its name, at each level
  (`execution/parquet_schema.rs`); `iceberg_scan` passes the table's. Pruning: a branch of an identity partition
  selects the partition's value as a constant, which a filter on it folds away; and a file given to `read_parquet`
  as a STRUCT can have `column_statistics` (as the option of that name: min, max, null_count by column), which
  leave the file out when the filters are pushed into the scan (`prune_files_by_zones` in
  `optimizer/scan_filters.rs`; EXPLAIN shows `Scanning Files: n/m`). `iceberg_scan` gives each data file the
  bounds and null counts of its manifest entry (not for floating point, binary, or columns a name mapping leaves
  out). Where the call is the only table of a SELECT, the binder gives it the WHERE's conjuncts of the form
  `column op constant` (comparisons, BETWEEN, IN; `TableUdfBindInput::filters`), and `iceberg_scan` leaves out
  the data manifests whose partition summaries, and the data files whose partition values, they rule out, through
  the identity, year, month, day, hour, truncate and bucket transforms (`prune.rs`); a constant is used only where
  casting it to the column's type changes nothing the comparison gives. Of the 58 upstream files under
  `test/sql/local` that need only local data, 39 pass, 4 are skipped by their `require` lines and 15 fail on what
  is listed below. The comparison against the C++ baseline 2.0.1 with the extension
  loaded was not run (installing the extension was not allowed here); the upstream expected results stand in for
  it. Left:
  - [ ] `ATTACH ... (TYPE iceberg)`: the REST, Glue and S3 Tables catalogs, and the catalog tests
  - [ ] writes: INSERT, UPDATE, DELETE, CREATE TABLE, `rewrite_data_files`, rollback, the conversion to a lake catalog
  - [ ] `iceberg_column_stats`, `iceberg_partition_stats`, `iceberg_scan_plan`, `iceberg_scan_tasks`, the table
    properties functions, view metadata, the `bucket`/`truncate` scalars
  - [ ] name mapping is applied to data files, not to equality delete files (as in the extension, which has a
    TODO for it)
  - [ ] manifests and files are left out by partition only for a WHERE of the SELECT whose only table the call
    is: not in a join, a subquery or view over it, or for filters the optimizer pushes down later; the delete
    manifests are all read; TIMESTAMPTZ columns, floating point and UUID partition sources are not pruned
  - [ ] the `filename` virtual column of `iceberg_scan` (`equality_deletes.test:71`), and row lineage
    (`_row_id`, `_last_updated_sequence_number`: `row_lineage_stored_columns.test`)
  - [ ] the `ICEBERG_FIXED(n)` type (fixed reads as BLOB: `fixed_type.test`), the 'Iceberg' log type
    (`uuid_type.test`), the `iceberg_equality_delete_fast_filter` setting
  - [ ] errors when a file column cannot be mapped are raised at bind time by the extension and are not here
    (`missing_map_keys.test`, `mapping_failure*.test`)
  - [ ] `now()` as a table function argument: pintail does not fold functions that are consistent within a query
    (`time_travel_after_last_snapshot.test:26`)
  - [ ] the tests that read `s3://fake-bucket` need its mock server (`generated_bounds.test`,
    `row_lineage_requires_v3.test`)
## After v1: the C++ scheduler

- [ ] 55. C++'s event-driven executor, then the streaming CTE exchange on it. pintail runs its pipelines one after
  another (`execution/mod.rs`, `build_pipelines` / `Pipeline::run`); C++ runs them as an event graph of tasks
  (`MetaPipeline`, `Event`, `PipelineExecutor`) whose operators can block and resume. The CTE exchange
  (`parallel/pipeline_broadcast_exchange.cpp`, about 2,300 lines, with `physical_cte.cpp`, the CTE scan's
  `BuildPipelines` and `pipeline.cpp`) streams a CTE's rows to its consumers while it runs and picks each
  consumer's mode (DIRECT, BUFFERED, MATERIALIZED) from those pipelines, so it needs that executor first.
  This unlocks the 15 `sql/cte` files of item 23, and the recursive CTE runtime of
  `physical_recursive_cte_runtime.cpp` after it.

## Phase 0: CI and gates

- [ ] 52. Miri and ThreadSanitizer jobs in CI
- [ ] 53. A difftest harness run on every change

## Upstream since the baseline (C++ main `b7012bb2ec9`, 2026-12-11)

What the C++ baseline gained after `d4eea3f208d`: 901 merged PRs (5,497 commits), 889 new and 1,286 changed test
files, 13 new settings. Sorted from the PR titles, not from a read of the code, so each item starts with reading its
PRs (numbers below). Port a module's diff with `git diff rust-port-baseline..main -- src/<module>` in `../cpp-baseline`,
and move the marker only after catching up ([`UPSTREAM_SYNC.md`](UPSTREAM_SYNC.md)). Moving it changes the test corpus:
`known_passing.txt` and `STATUS.md` follow.

Types and storage
- [ ] 56. GEOGRAPHY type (PR 28092), with storage and serialization version v2.1.0: plans and VARIANT values written
  from v2.1.0 differ, GEOGRAPHY in VARIANT refused below it (29468), GeoParquet versions
- [ ] 57. DECIMAL wider than 38 digits, stored as BIGNUM blobs (26955): `max_decimal_width`, `decimal_division` within
  the limit (29345), `avg` (29346), quantiles (29343), binned histograms (29344), statistics in the row group reorderer
- [ ] 58. Empty column names (30015, 30083), and STRUCTs with empty member names told apart from TUPLEs (29662)
- [ ] 59. VARIANT: `variant_structure` (28894), `variant_value` (28797), VARIANT as an index key (30032), casts to
  `VARIANT[]` / `VARIANT[N]` (29725), TIMESTAMPTZ_NS in unshredded Parquet VARIANT (28804)
- [ ] 60. `sum` of INTERVAL (29168) and of UHUGEINT (29178)

SQL and the parser
- [ ] 61. Syntax error recovery: the grammar files under `grammar/recovery/` (12 files) and repairs suggested only
  where unambiguous (29658); leading comments kept (28597); a match-only parse (29240); `pintaildb_grammar_changes()`
  (29235); grammar extension transforms that read the query text (28377)
- [ ] 62. `DROP MACRO` / `DROP FUNCTION` with a parameter type list (27890); non-constant `LIMIT` and `OFFSET` up to the
  BIGINT maximum (29913); joins only inside parenthesized table references (28648)
- [ ] 63. Implicit lateral subqueries deprecated: setting `implicit_lateral_subqueries`, default warn (29671)
- [ ] 64. `JOIN TRANSACTION` and `share_transaction()`: a connection joins another's transaction (29429); connections
  that inherit a client context's transaction (29485)
- [ ] 65. System functions: `pintaildb_replacement_scans()` (30069), `pintaildb_file_systems()` (29774),
  `pintaildb_index_types()` (29773, 29976), `pintaildb_log_types()` (29639), `pintaildb_log_sink_types()` (29640),
  `pintaildb_storage_extensions()` (29775), `SHOW EXTERNAL RESOURCE TYPES` (28522); identity filters pushed into the
  catalog functions
- [ ] 66. Collations as scalar functions in a `collations` schema of the system catalog (28767); combinable collations
  pushed into `prefix` / `suffix` / `ends_with` (29531)

Functions and I/O
- [ ] 67. Encodings: every encoding in `encode` / `decode` (29117), CSV encodings as scalar functions (28997),
  compressed CSV (29930) and JSON (30088) read through a block reader with codecs as scalar functions. Related to the
  streamed compressed CSV of item 1
- [ ] 68. The C++ baseline's own DEFLATE/gzip in place of miniz (29654), and CRC32C / CRC-64 / CRC-32 in common
  (30047)
  - [x] the encoder (phase 511): `pintaildb_common::gzip::DeflateCompressor`, byte for byte the C++ one, one-shot
    and streamed, levels 1–9 (tests against the output of C++ main's `deflate.cpp`). `GzipWriter` and
    `gzip_writer::compress` take a `Deflater`; C++ main's `copy_blob.test` and `gzip_roundtrip.test` pass with
    `Deflater::InHouse`
  - [ ] make `Deflater::InHouse` the `DEFAULT_DEFLATER` when `rust-port-baseline` moves past `b1464baa23c`; until
    then miniz stays, as the baseline's `copy_blob.test` expects its 26 bytes
  - [ ] the decoder (`inflate.cpp`): reading stays on flate2, which gives the same bytes; only for speed
  - [ ] the CRC functions of `crc.cpp` (CRC32C, CRC-64/NVMe); gzip's CRC-32 is flate2's
- [ ] 69. `json_normalize` returns JSON and keeps duplicate key order (29808, 29803); `json_serialize_plan` is
  consistent within a query (29831)
- [ ] 70. Time zones and intervals: date time zone (28667), mixed-sign INTERVAL parts in PostgreSQL order (29635),
  TIMESTAMPTZ_NS compared with TIMESTAMPTZ without a cast (28672)
- [ ] 71. Parquet: page pruning by filters through functions (29188), bloom filters for value-preserving casts (28550),
  bloom filters in encrypted files (29533), geometry bounds without column statistics (29722), a bloom filter budget per
  row group (28643), min/max with NaN (29220), DELTA_BINARY_PACKED of INT32 wrapped to 32 bits (30106)
- [ ] 72. HTTP: `PATCH` (29872), a 2 GiB download limit (29147), throttled retries (`http_retry_quota_throttled`,
  `http_retry_throttled_wait_ms`, 28561); `CREATE SECRET` and `ATTACH ... EXTERNAL RESOURCE` refused without
  `enable_external_access` (28637, 28635)
- [ ] 73. `read_blob` / `read_text` parallel across files (29871); reader globs through the `glob` table function (29234)

Memory and spilling
- [ ] 74. Spilled aggregate states: `quantile`, `median`, `mad` (29217), the Top-N heap (29335), aggregates after an
  early Combine (30038); `histogram`, `mode`, `entropy`, `approx_top_k` (28905) and `reservoir_quantile` (29123)
  counted against the memory limit. The gap "holistic aggregates hold all rows" of `CPP_COMPARISON.md`
- [ ] 75. `max_execution_time` respected in blocking waits (28817); item 21 notes pintail has none

Indexes, transactions, EXPLAIN
- [ ] 76. Indexes built online, the index list changed only between commits (29216); CREATE TABLE, triggers and DROP
  TABLE alongside checkpoints when no index is involved (29277, 27678); index key types recorded (29388)
- [ ] 77. EXPLAIN shows whether an UPDATE runs in place or as DELETE + INSERT (29338); EXPLAIN ANALYZE shows the plan
  when no operator is profiled (29945)

Optimizer (changes plans and many EXPLAIN-shape tests)
- [ ] 78. Join order: linearized DP for approximate ordering (29355), extended to non-inner joins and hyperedges (29366),
  MARK join ordering (29357). May settle the LEFT join reordering of item 16
- [ ] 79. Join elimination of unread outer joins, `MarkJoinSimplifier` (28732), `DuplicateEliminatedDomainOptimizer`
  (28579), INNER joins that only predicates read turned into SEMI joins (28880), unique inner joins by exact membership
- [ ] 80. Aggregates: partial aggregate pushdown below joins (28573), `SUM(x ± C)` as `SUM(x)` and `COUNT(x)` (28889),
  single-branch CASE aggregates as filtered aggregates (28799), DISTINCT planned as an aggregate in the binder (28456),
  EXCEPT ALL / INTERSECT ALL as one aggregate over a UNION ALL (28873), DISTINCT over distinct input removed (28792)
- [ ] 81. Filters: `date_part` / `EXTRACT` filters as ranges (29079), filters pushed into materialized CTE producers
  (30143, 29601) and recursive CTE seeds (30144, 30073), adaptive scan conjunction order (29337), equality-invertible
  casts removed from comparisons (28576, 28611), compatible function pruning (29805)
- [ ] 82. Windows: partitioned and streaming window fusion (29264, 28784), unpartitioned window pruning (29107),
  volatile window keys (29672), window self-join reading an aggregated input once (29128)

CLI and tools
- [ ] 83. CLI commands with `!` (28586); `.shell` command lines passed through as written (28584)
- [ ] 84. `dsdgen` `children` and `step`: one part of the TPC-DS data per call (29619)

Not ported: the C API v2 and stable C++ API work (about 40 PRs; item 41 covers the C API), extension repositories
(`CREATE EXTENSION REPOSITORY`; PintailDB has its own, item 49e), and internal refactors (relational API and default
casts removed, the file system API taking a `Context`, LogStorage renamed LogSink) except where tests read the new names.

## Suggested order

1. Items 1–3, 9–10 and 14–18 cover the most failing files: about 110 between them (2026-12-11).
2. Items 41–43 are the largest pieces of work that have no code at all.
3. Items 45–51 come after the test suite reaches ≥ 85%.
4. Items 56–84 (upstream) before moving `rust-port-baseline`; 67, 68, 74, 75 and 78 also close gaps of earlier items.

## Phase plan (2026-12-11)

The order agreed on 2026-12-11 for closing the gap with the C++ baseline. P1–P22 are labels, not phase numbers:
each phase takes the next free number (highest + 1) when it starts. Failing-file counts are from
[`STATUS.md`](STATUS.md) of 2026-12-11. Sizes: S a day or less, M a few days, L a week or more.

Stage 1, quick wins on the current baseline

| # | Phase | Items | Failing files | Size |
|---|---|---|---|---|
| P1 | ✅ The C++ baseline's own extension tests (`test/extension`, `sql/extensions`) marked as not applying (phase 516) | 49 | 40 out of the count: 36 skipped, 4 pass | S |
| P2 | ✅ Small directories: secrets, settings, vacuum, progress, `multi_file`, connect (phase 519) | 37, 38, 12, 29, 7, 44 | 12 failing: 8 pass, 1 skipped, 3 left in their items | M |
| P3 | ✅ Parser and errors: syntax error hints, AT clauses, `@`, UNPACK (phase 521) | 29a | 13 failing: 10 pass, 1 skipped, 2 left in their item | M |
| P4 | ✅ Logging and the profiler: `query_tree`, the metrics functions, profile formats other than JSON (phase 523) | 40, 40a, 28 | 17 failing: 13 pass, 4 left in their items | M |

Stage 2, the largest test directories

| # | Phase | Items | Failing files | Size |
|---|---|---|---|---|
| P5 | ✅ COPY and CSV: identifier conversion, COPY options, per-thread output, `USE_TMP_FILE` (phase 525) | 1 (+ 67) | 30 failing: 7 pass, 1 not applicable, the rest left in item 1 | L |
| P6 | ✅ Storage: truncation after a checkpoint, constant RLE vectors, `OVERFLOW_STRINGS`, WAL entry counts (phase 531) | 9 | 29 failing: 6 pass, 23 left in item 9 | L |
| P7 | ✅ SQL export: unary `date_part` names, table-function calls, pruned DESCRIBE rows, MATERIALIZED recursive CTEs (phase 533) | 39 | 15 failing: 5 pass, 10 left in item 39 | M |
| P8 | ✅ Joins: explicit SINGLE joins, empty build sides, NEAREST in old files (phase 537) | 25, 24 | 18 failing: 4 pass, 14 left in items 25 and 24 | M |
| P9 | ✅ `ATTACH`: `checkpoint_on_detach`, files being detached, `NO_WAL_WRITES` logs, macro dependencies of generated columns, sequences in `COPY FROM DATABASE` (phase 544) | 10, 6, 5 | 12 failing: 5 pass, 7 left in items 10 and 6 | M |
| P10 | ✅ JSON and VARIANT leftovers: serialized VALUES checks, UNION constants, TIMESTAMPTZ_NS formats, `PARQUET_VARIANT`, duplicate named arguments (phase 546) | 2, 3, 4, 8 | ~23 failing: see items 2, 3 and 4 | M |
| P11 | Optimizer test shapes, indexes, table functions | 14–18, 30 | ~30 | M |

Stage 3, the design gaps of [`CPP_COMPARISON.md`](CPP_COMPARISON.md)

| # | Phase | Why | Size |
|---|---|---|---|
| P12 | Spilled holistic aggregates and window builds; window functions no longer quadratic | aggregate and window failures, memory-limit tests; item 74 | L |
| P13 | An event-driven executor in place of pipelines run one after another | the streaming CTE exchange (15 `sql/cte` files), independent pipelines at once (the 2× goal); item 55 | L |
| P14 | Row groups in memory, with UPDATE and DELETE in place | a small UPDATE of a large table costs far more than in C++ | L |
| P15 | Versioned catalog sets and an undo buffer | transaction start cost grows with the catalog | L |
| P16 | Typed kernels for string, date, list, regexp and JSON functions | no `Value` per row on hot paths; speed | L |
| P17 | Results streamed while the query runs, in the Rust and C APIs | items 41 and 43 | M |

Stage 4, C++ main, then the marker

| # | Phase | Items | Size |
|---|---|---|---|
| P18 | Encodings as functions, compressed CSV and JSON through a block reader; the rest of item 68 (the encoder is in, phase 511) | 67, 68 | M |
| P19 | GEOGRAPHY and DECIMAL wider than 38 digits (storage and serialization version v2.1.0) | 56, 57 | L |
| P20 | SQL and parser: syntax error recovery, `DROP MACRO` with parameter types, `JOIN TRANSACTION`, empty column names, the new system functions | 58–66 | L |
| P21 | The new optimizer passes and window fusion | 78–82 | L |
| P22 | `rust-port-baseline` moved to C++ main, `Deflater::InHouse` the default, `known_passing.txt` and `STATUS.md` regenerated | 69–77, 83–84 as they come up | M |

Alongside: the performance plan in `tpch-timing/PERFORMANCE_PLAN.md` (scans of one row group, hash join and group-by
finish, CTE finish; P13 and P16 feed it), and items 52–53 (Miri and ThreadSanitizer in CI, a difftest harness).

Why this order: stages 1 and 2 remove most of the 382 failing files on the baseline the port already has. Stage 3
changes how data and plans are held, which is easier before about 1,300 test files change upstream. Stage 4 ends with
the marker move, so it happens once, on code that is already close to the C++ baseline.
