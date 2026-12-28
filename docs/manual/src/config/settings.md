# Settings

Settings change how PintailDB works: how much memory and how many threads it uses, how it reads files, how it orders NULLs, and more. This page lists every setting, grouped by what it is about.

## Reading and changing settings

`SET name = value` changes a setting, `RESET name` sets it back to its default. The Scope column says where a plain `SET` applies: GLOBAL settings apply to the whole database (every connection), LOCAL settings to the current connection only. `SET GLOBAL name = value` and `SET SESSION name = value` (and `RESET GLOBAL name`, `RESET SESSION name`) choose the scope. Many settings take either; some take only one, such as `threads` (GLOBAL only) or `enable_profiling` (SESSION only), and the error says so: `option threads cannot be set locally`. `SET name TO value` is the same as `=`.

```sql,no-run
SET threads = 4;
SET memory_limit = '2GB';
SET SESSION default_null_order = 'nulls_first';
RESET threads;
```

`current_setting('name')` returns the value of one setting, and the table function `pintaildb_settings()` lists them all, with their value, description, type and scope. `SELECT * FROM pintaildb_settings() WHERE name LIKE '%memory%'` finds the ones about memory. The statements are described in [Other statements](../sql/other.md).

Setting names are not case sensitive. In the tables below, "Default" is the value a new database starts with; where it depends on the machine, the table says how. Names after a comma are aliases: other names for the same setting.

Left out: `debug_checkpoint_scan_sleep_ms`, which only the engine's own tests use.

## Memory, threads and temporary files

How much memory and how many threads PintailDB uses, and where it spills. See [Memory, threads and temporary files](resources.md).

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `allocator_background_threads` | BOOLEAN | `false` | GLOBAL | Whether the memory allocator runs background threads. Accepted for compatibility; has no effect. |
| `allocator_bulk_deallocation_flush_threshold` | VARCHAR | not set | GLOBAL | A size above which one large deallocation makes the allocator release memory it holds. Accepted for compatibility; has no effect. |
| `allocator_flush_threshold` | VARCHAR | `134217728B` | GLOBAL | How much memory a task may peak at before the allocator releases held memory once the task ends. Accepted for compatibility; has no effect. |
| `async_threads` | BIGINT | not set | GLOBAL | How many threads do asynchronous I/O, such as reading file data ahead of a scan and listing S3 objects. When unset, it follows the machine's core count. |
| `enable_block_allocator` | BOOLEAN | not set | GLOBAL | Whether new allocations come from a pool of fixed-size blocks. Accepted for compatibility; has no effect. |
| `external_threads` | UBIGINT | `1` | GLOBAL | How many threads from outside PintailDB (such as the caller's own) take part in running its tasks. Accepted for compatibility; has no effect. |
| `max_memory`, `memory_limit` | VARCHAR | 80% of the machine's memory | GLOBAL | The most memory PintailDB may use, as a size such as '4GB'. |
| `max_streaming_buffer_size`, `streaming_buffer_size` | VARCHAR | `10.0 MiB` | LOCAL | The most bytes a streaming query result holds in its buffer, as a size such as '1GB'. Accepted for compatibility; has no effect. |
| `max_temp_directory_size` | VARCHAR | no limit (shown as "90% of available disk space") | GLOBAL | The most data that may be written to the temporary directory, as a size such as '10GB'. |
| `operator_memory_limit` | VARCHAR | not set | LOCAL | The most memory each connection's query intermediates (sorts, hash tables) may use, as a size such as '256MB'. Accepted for compatibility; has no effect. |
| `pin_threads` | VARCHAR | `auto` | GLOBAL | Whether worker threads are pinned to CPU cores: 'on', 'off' or 'auto' (on only above 64 cores). Linux only. Accepted for compatibility; has no effect. |
| `preserve_insertion_order` | BOOLEAN | `true` | GLOBAL | Whether results without ORDER BY keep the order in which rows were inserted. Turning it off lets PintailDB return them in any order. |
| `read_ahead_depth` | BIGINT | `-1` | GLOBAL | How many scan jobs are fetched ahead of decoding. -1 chooses automatically within a memory budget; 0 turns prefetching off. |
| `scheduler_process_partial` | BOOLEAN | `false` | GLOBAL | Whether the scheduler runs part of a task before requeuing it, which shares threads more fairly between queries. Accepted for compatibility; has no effect. |
| `temp_directory` | VARCHAR | the database file's path with `.tmp` added; `.tmp` for a database in memory | GLOBAL | The directory where temporary files, such as data spilled from memory, are written. |
| `temp_file_encryption` | BOOLEAN | `false` | GLOBAL | Whether temporary files are encrypted. Applies only when the database itself is encrypted. |
| `threads`, `worker_threads` | BIGINT | the number of CPU cores | GLOBAL | How many threads PintailDB uses to run queries. |

## Database files and transactions

How database files are written, checkpointed and compressed. See [Database files](../storage/file.md) and [Compression](../storage/compression.md).

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `access_mode` | VARCHAR | not set | GLOBAL | Whether the database is opened read-only, read-write, or with the mode picked automatically: 'AUTOMATIC', 'READ_ONLY' or 'READ_WRITE'. Can only be given when the database is opened. |
| `auto_checkpoint_skip_wal_threshold` | UBIGINT | `100000` | GLOBAL | An estimated write-ahead-log size above which a commit would checkpoint directly instead of logging. Accepted for compatibility; has no effect. |
| `checkpoint_on_detach` | VARCHAR | `DEFAULT` | GLOBAL | Whether DETACH checkpoints the database: 'ENABLED', 'DISABLED', or 'DEFAULT' to follow checkpoint_on_shutdown. Accepted, but DETACH always follows checkpoint_on_shutdown. |
| `checkpoint_threshold`, `wal_autocheckpoint` | VARCHAR | `16.0 MiB` | GLOBAL | How large the write-ahead log may grow before PintailDB checkpoints automatically, given as a size such as '1GB'. |
| `current_transaction_invalidation_policy` | VARCHAR | `STANDARD_POLICY` | GLOBAL | Which errors make the currently open transaction unusable; same values as default_transaction_invalidation_policy, but for this transaction only. |
| `default_block_size` | UBIGINT | `262144` | GLOBAL | The block size, in bytes, for newly created database files: a power of two from 16384 to 262144. Values are checked, but new files are currently always written with 262144-byte blocks. |
| `default_transaction_invalidation_policy` | VARCHAR | `ALL_ERRORS_INVALIDATE_TRANSACTION` | GLOBAL | Which errors make an explicit transaction unusable, for transactions started from now on. 'SYNTACTIC_ERRORS_DO_NOT_INVALIDATE' spares parser, binder and catalog errors; 'ALL_ERRORS_INVALIDATE_TRANSACTION' and 'STANDARD_POLICY' let any error invalidate it. |
| `disable_database_invalidation` | BOOLEAN | `false` | GLOBAL | Whether a fatal error leaves the database usable instead of shutting it down for further queries. Accepted for compatibility; has no effect. |
| `disabled_compression_methods` | VARCHAR | empty | GLOBAL | Compression methods checkpoints must not use, as a comma-separated list. 'uncompressed', 'constant', 'empty' and 'auto' cannot be disabled. |
| `enable_fsst_vectors` | BOOLEAN | `false` | GLOBAL | Whether scans of FSST-compressed data hand on still-compressed vectors to decompress later. Accepted for compatibility; has no effect. |
| `enable_optimistic_write` | BOOLEAN | `true` | GLOBAL | Whether large appends are written to the database file before the transaction commits. Turn off to keep bulk loads in memory, for example for in-memory benchmarks. |
| `force_compression` | VARCHAR | `auto` | GLOBAL | The compression method every column must use, or 'auto' to let PintailDB choose per column. |
| `fsync_mode` | VARCHAR | `STANDARD` | GLOBAL | How changes to the database file are flushed to stable storage: 'STANDARD', 'NONE' (risks corruption if the OS or hardware crashes) or 'FULL' (uses fullfsync on macOS). Accepted for compatibility; has no effect. |
| `geometry_minimum_shredding_size` | BIGINT | `30000` | GLOBAL | How many rows a row group needs before its GEOMETRY values are shredded; -1 turns shredding off. Accepted for compatibility; has no effect. |
| `immediate_transaction_mode` | BOOLEAN | `false` | GLOBAL | Whether BEGIN TRANSACTION starts the transaction at once. When off, it starts only when first needed. |
| `initial_column_segment_size` | UBIGINT | `2048` | GLOBAL | The size, in bytes, of the first in-memory segment of a column; must be a power of two. Each further segment is twice as large, up to the block size. Accepted for compatibility; has no effect. |
| `max_vacuum_tasks` | UBIGINT | `100` | GLOBAL | How many vacuum tasks a checkpoint schedules at most. |
| `standard_vector_size` | UBIGINT | `2048` | GLOBAL | The number of rows in a vector, fixed when PintailDB is built. Read-only. |
| `storage_block_prefetch` | VARCHAR | `REMOTE_ONLY` | GLOBAL | When storage blocks are fetched ahead of use: 'REMOTE_ONLY', 'NEVER', 'ALWAYS_PREFETCH' or 'DEBUG_FORCE_ALWAYS'. |
| `storage_compatibility_version` | VARCHAR | not set | GLOBAL | The PintailDB version whose storage format checkpoints write, so the file can be read by that version. It may be older than the running version. |
| `variant_minimum_shredding_size` | BIGINT | `30000` | GLOBAL | How many rows a row group needs before its VARIANT values are shredded; -1 turns shredding off. |
| `wal_autocheckpoint_entries` | UBIGINT | `0` | GLOBAL | The number of WAL entries at which a checkpoint runs on its own (0 turns this off). |
| `write_buffer_row_group_count` | UBIGINT | `5` | GLOBAL | How many row groups a bulk load buffers before writing them out together. Fewer uses less memory. Accepted for compatibility; has no effect. |
| `write_buffer_row_group_memory_limit` | VARCHAR | not set | GLOBAL | How much data a bulk load may buffer in row groups before writing them out, as a size. Accepted for compatibility; has no effect. |
| `zstd_min_string_length` | UBIGINT | `4096` | GLOBAL | The average string length, in bytes, from which ZSTD compression is considered for a string column. |

## Files, Parquet and Arrow

Reading and writing files. See [Parquet](../data/parquet.md) and [COPY](../data/copy.md).

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `arrow_large_buffer_size` | BOOLEAN | `false` | GLOBAL | Whether Arrow export writes strings, blobs, UUIDs and bit strings with 64-bit (large) offset buffers. |
| `arrow_lossless_conversion` | BOOLEAN | `false` | GLOBAL | Whether Arrow export marks types with no direct Arrow counterpart using a 'pintaildb.&lt;type&gt;' extension name, so they can be read back exactly. |
| `arrow_output_list_view` | BOOLEAN | `false` | GLOBAL | Whether Arrow export lays out LIST columns as ListView rather than the regular List layout. |
| `arrow_output_version` | VARCHAR | `1.0` | GLOBAL | The Arrow format version results are exported in: '1.0' to '1.5'. |
| `binary_as_string` | BOOLEAN | `false` | GLOBAL | Read Parquet `BINARY` columns that carry no string annotation as `VARCHAR` rather than `BLOB`. |
| `cache_local_files` | BOOLEAN | `false` | GLOBAL | Whether the external file cache keeps blocks of local files too; remote files are cached either way. |
| `disable_parquet_prefetching` | BOOLEAN | `false` | GLOBAL | Turn off reading ahead the byte ranges a Parquet scan is about to need. |
| `enable_external_file_cache` | BOOLEAN | `true` | GLOBAL | Whether data read from external files, such as Parquet, is kept in memory for later reads to reuse. |
| `enable_geoparquet_conversion` | BOOLEAN | `true` | GLOBAL | Read and write geometry columns of Parquet files with GeoParquet metadata as `GEOMETRY`. |
| `external_file_cache_local_max_block_size` | UBIGINT | `16384` | GLOBAL | The largest block, in bytes, the external file cache keeps for a local file. A larger read is split into blocks of this size, fetched in parallel. |
| `external_file_cache_remote_max_block_size` | UBIGINT | `2097152` | GLOBAL | The largest block, in bytes, the external file cache keeps for a remote file (such as HTTP or S3). A larger read is split into blocks of this size, fetched in parallel. |
| `external_file_cache_remote_min_block_size` | UBIGINT | `4096` | GLOBAL | The alignment, in bytes, that reads of remote files are widened to, so that many small reads do not each need their own request. |
| `external_file_cache_request_sizing` | VARCHAR | `AUTO` | GLOBAL | How a read of a cached file is sized: 'AUTO' lets each reader decide, 'GRID' fetches the aligned cache blocks around the read, and 'EXACT' fetches only the bytes asked for. Files outside the cache are always read exactly. |
| `external_file_cache_spill` | BOOLEAN | `false` | GLOBAL | Whether remote-file blocks evicted from the external file cache are written to the temporary directory, to be read back from there rather than fetched again. Accepted for compatibility; has no effect. |
| `file_search_path` | VARCHAR | empty | GLOBAL | Directories, separated by commas, in which relative paths of input files are looked up. |
| `ignore_unknown_crs` | BOOLEAN | `false` | GLOBAL | Whether a coordinate reference system that cannot be identified is dropped from a GEOMETRY type instead of raising an error. Accepted for compatibility; has no effect. |
| `parquet_aggregate_in_scan` | BOOLEAN | `true` | GLOBAL | Have a Parquet scan work out the GROUP BY above it by group for the row groups whose group columns are dictionary-encoded, rather than give out their rows. |
| `parquet_can_have_nan` | BOOLEAN | `false` | GLOBAL | Treat `FLOAT` and `DOUBLE` columns of Parquet files that do not record a NaN count as possibly holding NaN, so their min/max statistics are not used to skip row groups. The default of the `can_have_nan` option of Parquet scans. |
| `parquet_metadata_cache` | BOOLEAN | `false` | GLOBAL | Keep the metadata of Parquet files in memory, so reading the same files again skips parsing their footers. |
| `parquet_native_decoder` | BOOLEAN | `true` | GLOBAL | Read Parquet files with PintailDB's own page decoder where it supports every column read; `false` reads every file with the Arrow reader. |
| `parquet_prefetch_column_gap` | UBIGINT | not set | GLOBAL | When reading ahead, byte ranges of a Parquet file closer than this many bytes are fetched in one request. `NULL` lets PintailDB choose. |
| `parquet_use_page_index` | BOOLEAN | `true` | GLOBAL | Use the page index of Parquet files, when they have one, to skip pages that cannot hold rows matching a query's filters. |
| `partitioned_write_flush_threshold` | UBIGINT | `524288` | GLOBAL | How many rows a thread collects before it flushes them, when writing with PARTITION_BY. |
| `partitioned_write_max_open_files` | UBIGINT | `100` | GLOBAL | How many files may be open at once when writing with PARTITION_BY, before data is flushed to disk. |
| `prefetch_all_parquet_files` | BOOLEAN | `false` | GLOBAL | Accepted for compatibility; has no effect. |
| `validate_external_file_cache` | VARCHAR | `VALIDATE_ALL` | GLOBAL | Which external file cache entries are checked for being up to date: 'VALIDATE_ALL', 'VALIDATE_REMOTE' (remote files only) or 'NO_VALIDATION'. |

## HTTP and remote files

Reading files over HTTP and from object storage. See [Remote files and secrets](../data/remote.md).

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `custom_user_agent` | VARCHAR | empty | GLOBAL | Text a client or wrapper adds to PintailDB's user agent string, as shown by PRAGMA user_agent. Can only be given when the database is opened. |
| `disabled_filesystems` | VARCHAR | empty | GLOBAL | File systems to switch off, as a comma-separated list of names such as 'LocalFileSystem'; files they serve can no longer be read or written. |
| `enable_http_metadata_cache` | BOOLEAN | `false` | GLOBAL | Whether metadata of files read over HTTP is cached across queries, rather than only within one query. |
| `http_client_pool_capacity` | BIGINT | the number of CPU cores | GLOBAL | How many HTTP clients may be kept in the pool. When not set it is worked out from the number of CPUs and async threads. Accepted for compatibility; has no effect. |
| `http_proxy` | VARCHAR | the `HTTP_PROXY` environment variable | GLOBAL | The host of the proxy used for HTTP requests. When not set, the HTTP_PROXY environment variable is used. |
| `http_proxy_password` | VARCHAR | empty | GLOBAL | The password sent to the HTTP proxy. |
| `http_proxy_username` | VARCHAR | empty | GLOBAL | The user name sent to the HTTP proxy. |
| `redact_http_logs` | BOOLEAN | `true` | GLOBAL | Whether HTTP header values are hidden in logs, apart from headers whose names are explicitly allowed. |
| `remote_block_cache_directory` | VARCHAR | empty | GLOBAL | A local folder where the blocks of remote database files (ATTACH of s3:// or http(s)://) are cached, so they are read from local disk when needed again, also by later processes. Empty (the default) turns the cache off. |
| `remote_block_cache_max_size` | VARCHAR | 10 GB (shown as "9.3 GiB") | GLOBAL | How large the cache of remote database blocks in remote_block_cache_directory may grow, given as a size such as '10GB'; past it, the blocks of the files used least recently are deleted. |

## Extensions

Installing and loading extensions.

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `active_grammar_extensions` | VARCHAR[] | `[]` | LOCAL | The grammar extensions this session's parser uses. PintailDB has no grammar extensions, so only an empty list is accepted. |
| `allow_community_extensions` | BOOLEAN | `true` | GLOBAL | Whether community-built extensions may be loaded. Accepted for compatibility; has no effect. |
| `allow_extension_repositories` | VARCHAR | `undecided` | GLOBAL | Whether custom extension repositories may be trusted: 'allowed', 'forbidden' or 'undecided'. PintailDB does not install from repositories, so this has no effect. |
| `allow_extensions_metadata_mismatch` | BOOLEAN | `false` | GLOBAL | Whether extensions whose metadata does not match this build may be loaded. Accepted for compatibility; has no effect. |
| `allow_parser_override_extension` | VARCHAR | `DEFAULT` | GLOBAL | How far an extension may replace the parser: 'DEFAULT', 'FALLBACK' or 'STRICT'. PintailDB has no parser-replacing extensions, so every value parses the same. |
| `allow_unsigned_extensions` | BOOLEAN | `false` | GLOBAL | Whether LOAD accepts an extension file with no signature, or one signed by a key that is not in trusted_extension_keys. A signature that does not verify is refused either way. |
| `autoinstall_extension_repository` | VARCHAR | empty | GLOBAL | The repository to install autoloaded extensions from. Accepted for compatibility; has no effect. |
| `autoinstall_known_extensions` | BOOLEAN | `true` | GLOBAL | Whether a query may install a known extension it needs. PintailDB installs no extensions, so this only changes the error given when such an extension is missing. |
| `autoload_known_extensions` | BOOLEAN | `true` | GLOBAL | Whether a query that needs a known extension (such as httpfs) loads it automatically. |
| `custom_extension_repository` | VARCHAR | empty | GLOBAL | The repository extensions are installed from. Accepted for compatibility; has no effect. |
| `default_grammar_extensions` | VARCHAR[] | `[]` | GLOBAL | The grammar extensions a session's parser uses when active_grammar_extensions is not set. PintailDB has no grammar extensions, so only an empty list is accepted. |
| `extension_directories` | VARCHAR[] | `[]` | GLOBAL | The list of directories that hold installed extensions. Accepted for compatibility; has no effect. |
| `extension_repository_directory` | VARCHAR | empty | GLOBAL | The directory holding trusted extension repositories. While unsigned extensions are not allowed it can only be set at startup. Accepted for compatibility; has no effect. |
| `trusted_extension_keys` | VARCHAR[] | `[]` | GLOBAL | The public keys, each 64 hexadecimal digits, whose signed extension files LOAD accepts without allow_unsigned_extensions. |

## Security, secrets and access

What the database may read and change.

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `allow_persistent_secrets` | BOOLEAN | `true` | GLOBAL | Whether secrets can be created as persistent, so they are stored on disk and come back after a restart. |
| `allow_unredacted_secrets` | BOOLEAN | `false` | GLOBAL | Whether secrets may be shown with their sensitive values in the clear instead of redacted. |
| `allowed_configs` | VARCHAR[] | `[]` | GLOBAL | Names of settings that may still be changed after lock_configuration has been turned on. |
| `allowed_directories` | VARCHAR[] | `[]` | GLOBAL | Directories (matched as path prefixes) that queries may still use when enable_external_access is off. |
| `allowed_paths` | VARCHAR[] | `[]` | GLOBAL | Individual files that queries may still use when enable_external_access is off. |
| `default_secret_storage` | VARCHAR | `local_file` | GLOBAL | The storage a persistent secret goes to when CREATE SECRET names none. |
| `enable_external_access` | BOOLEAN | `true` | GLOBAL | Whether queries may reach outside the database, for example to read or write files or load extensions. Once turned off it cannot be turned back on while the database runs. |
| `home_directory` | VARCHAR | the `HOME` environment variable | GLOBAL | The directory used as the home directory ('~') when PintailDB expands paths. |
| `lock_configuration` | BOOLEAN | `false` | GLOBAL | Whether the configuration is locked. Once on, no setting can be changed. |
| `password` | VARCHAR | empty | GLOBAL | Kept for old clients. Accepted for compatibility; has no effect. |
| `secret_directory` | VARCHAR | `~/.pintaildb/stored_secrets` | GLOBAL | The directory where persistent secrets are stored. |
| `username`, `user` | VARCHAR | empty | GLOBAL | Kept for old clients. Accepted for compatibility; has no effect. |

## Query behaviour

How SQL is read and evaluated.

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `catalog_error_max_schemas` | UBIGINT | `100` | GLOBAL | How many schemas are searched for 'did you mean' suggestions in catalog errors. Accepted for compatibility; has no effect. |
| `current_dialect` | VARCHAR | not set | LOCAL | The SQL dialect the parser reads. No dialects are installed in PintailDB, so only NULL (the built-in SQL) is accepted. |
| `default_collation` | VARCHAR | empty | GLOBAL | The collation used for text comparison and sorting when a query names none, for example 'nocase'. |
| `default_null_order`, `null_order` | VARCHAR | `NULLS_LAST` | GLOBAL | Where NULLs sort when ORDER BY does not say: 'NULLS_FIRST', 'NULLS_LAST', 'NULLS_FIRST_ON_ASC_LAST_ON_DESC' (also 'sqlite' or 'mysql') or 'NULLS_LAST_ON_ASC_FIRST_ON_DESC' (also 'postgres'). |
| `default_order` | VARCHAR | `ASC` | GLOBAL | The sort direction ORDER BY uses when a query gives none: 'ASC' or 'DESC'. |
| `dialect_compatibility_mode` | VARCHAR | `NONE` | GLOBAL | Which SQL dialect to mimic: 'NONE' or 'SPARK'. PintailDB's parser always reads ALL in GROUP BY ALL and ORDER BY ALL as the keyword, so 'SPARK' currently changes nothing. |
| `disable_timestamptz_casts` | BOOLEAN | `false` | GLOBAL | Whether implicit-zone casts between TIMESTAMP WITH TIME ZONE and TIMESTAMP or DATE are refused, in either direction; use AT TIME ZONE instead. |
| `enable_macro_dependencies` | BOOLEAN | `false` | GLOBAL | Whether a new macro records dependencies on the objects it refers to, such as tables. |
| `enable_view_dependencies` | BOOLEAN | `false` | GLOBAL | Whether a new view records dependencies on the tables and other objects it reads from. |
| `errors_as_json` | BOOLEAN | `false` | GLOBAL | Whether error messages are returned as structured JSON rather than plain text. |
| `ieee_floating_point_ops` | BOOLEAN | `true` | GLOBAL | Whether floating point operations follow IEEE 754 and return NaN or infinity, rather than raising an error or returning NULL, where the standard allows. |
| `integer_division` | BOOLEAN | `false` | GLOBAL | Whether the / operator divides integers as integers. When off, it returns a floating point result. |
| `match_recognize_max_states` | UBIGINT | `1000000` | GLOBAL | The most pattern states MATCH_RECOGNIZE may try for one match before giving up on the pattern (0 for no limit). Accepted for compatibility; has no effect. |
| `max_execution_time` | BIGINT | `0` | GLOBAL | How long a query may run, in milliseconds, before it is stopped (0 for no limit). |
| `max_expression_depth` | UBIGINT | `1000` | GLOBAL | How deeply expressions may nest in the parser. Raising it allows deeper expressions but risks a stack overflow. |
| `order_by_non_integer_literal` | BOOLEAN | `false` | GLOBAL | Whether ORDER BY accepts a literal that is not an integer. Such a literal does not change the order; when off, it is a binder error. |
| `pivot_limit` | UBIGINT | `100000` | GLOBAL | The most columns a PIVOT statement may produce. |
| `preserve_identifier_case` | VARCHAR | `preserve_case` | GLOBAL | How identifiers that are not quoted are cased: 'preserve_case' keeps them as written, 'lowercase' and 'uppercase' convert them. |
| `scalar_subquery_error_on_multiple_rows` | BOOLEAN | `true` | GLOBAL | Deprecated. Whether a scalar subquery that returns more than one row raises an error. When off, one of the rows is used. |
| `schema` | VARCHAR | not set | LOCAL | The schema searched by default. Setting it is the same as setting 'search_path' to that one schema. |
| `search_path` | VARCHAR | not set | LOCAL | The catalogs and schemas searched for names that are not qualified, as a comma-separated list. |
| `show_behavior` | VARCHAR | `AUTO` | GLOBAL | What SHOW does with a bare name: 'auto' describes the table of that name if there is one and otherwise the setting (deprecated), 'table' always describes a table, 'setting' always a setting. |
| `warnings_as_errors` | BOOLEAN | `false` | GLOBAL | Whether warnings are raised as errors. |

## Optimizer and joins

The query optimizer and the choice of join and scan methods.

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `approximate_join_order_threshold` | UBIGINT | `12` | GLOBAL | How many tables a join must have before the optimizer stops searching all join orders and picks one with a faster approximate method. |
| `asof_loop_join_threshold` | UBIGINT | `64` | GLOBAL | The largest number of left-side rows for which an ASOF join runs as a nested-loop join instead of the regular ASOF algorithm. |
| `disabled_optimizers` | VARCHAR | empty | GLOBAL | Optimizer passes to skip, as a comma-separated list of pass names. |
| `dynamic_or_filter_threshold` | UBIGINT | `50` | GLOBAL | The most distinct build-side keys a hash join turns into an IN-list filter pushed down to the probe-side scan. |
| `enable_optimizer` | BOOLEAN | `true` | GLOBAL | Whether queries are run through the optimizer. |
| `explain_output` | VARCHAR | `PHYSICAL_ONLY` | GLOBAL | Which plans EXPLAIN prints: 'PHYSICAL_ONLY' (the physical plan), 'OPTIMIZED_ONLY' (the optimized logical plan) or 'ALL' (every stage). |
| `gpu` | VARCHAR | `auto` on Macs with Apple silicon, `off` elsewhere | GLOBAL | Whether large aggregates over a table run on a GPU that shares the CPU's memory: 'off' never, 'auto' where that is expected to be faster (Apple silicon only), 'force' wherever it can, for tests. The default is 'auto' on Macs with Apple silicon, and 'off' elsewhere. The environment variable PINTAILDB_GPU, of the same values, applies where this is not set. |
| `index_scan_max_count` | UBIGINT | `2048` | GLOBAL | The row count up to which an index scan is chosen over a table scan. The limit used is the larger of this and 'index_scan_percentage' times the table's row count. |
| `index_scan_percentage` | DOUBLE | `0.001` | GLOBAL | The fraction of a table's rows up to which an index scan is chosen over a table scan. The limit used is the larger of this fraction of the rows and 'index_scan_max_count'. |
| `late_materialization_max_rows` | UBIGINT | `50` | GLOBAL | The largest LIMIT or SAMPLE row count for which the other columns are fetched only for the rows that survive (late materialization). |
| `merge_join_threshold` | UBIGINT | `1000` | GLOBAL | For a join on range conditions: when either side is estimated to have fewer rows than this, a merge join is used instead of an inequality join (IEJoin). |
| `nested_loop_join_threshold` | UBIGINT | `5` | GLOBAL | For a join that is not a plain equality join: when either side is estimated to have fewer rows than this, a nested loop join is used. |
| `ordered_aggregate_threshold` | UBIGINT | `262144` | GLOBAL | How many rows an ordered aggregate collects before sorting them. Accepted for compatibility; has no effect. |
| `perfect_ht_threshold` | UBIGINT | `12` | GLOBAL | The key width, in bits, up to which grouping uses a perfect hash table. |
| `pivot_filter_threshold` | UBIGINT | `20` | GLOBAL | The number of pivot values at which PIVOT stops using one filtered aggregate per value and builds lists instead. |
| `prefer_range_joins` | BOOLEAN | `false` | GLOBAL | Whether a join with a mix of equality and range conditions is run as a range join. |
| `scalar_aggregate_merge_threshold` | UBIGINT | `0` | GLOBAL | The row count a table needs for several scalar aggregates over it to be computed in one pass. With 0, only scans of table functions such as read_parquet are merged this way. |

## Profiling, progress and logging

Profiling output, the progress bar and the log.

| Name | Type | Default | Scope | Description |
|---|---|---|---|---|
| `disabled_log_types` | VARCHAR | empty | GLOBAL | Log types the logger leaves out, as a comma-separated list. |
| `enable_logging` | BOOLEAN | `0` | GLOBAL | Whether the logger records events. |
| `enable_profiling` | VARCHAR | not set | LOCAL | Turns on query profiling and picks the output format, for example 'json', 'query_tree' or 'query_tree_optimizer'. |
| `enable_progress_bar` | BOOLEAN | `false` | LOCAL | Whether to show a progress bar for long-running queries. Accepted for compatibility; PintailDB has no progress bar yet, so it has no effect. |
| `enable_progress_bar_print` | BOOLEAN | `true` | LOCAL | Whether the progress bar is printed, when 'enable_progress_bar' is on. Accepted for compatibility; has no effect. |
| `enabled_log_types` | VARCHAR | empty | GLOBAL | Which log types are written when logging is on, as a list of type names. |
| `log_query_path` | VARCHAR | empty | GLOBAL | A file to which every query is written; when not set, queries are not logged. Accepted for compatibility; has no effect. |
| `logging_level` | VARCHAR | `INFO` | GLOBAL | The lowest severity a log message needs to be recorded. |
| `logging_mode` | VARCHAR | `LEVEL_ONLY` | GLOBAL | Which kinds of log messages are recorded. |
| `logging_storage` | VARCHAR | `memory` | GLOBAL | Where log messages go: 'memory', 'stdout', 'file' or the name of a custom storage. |
| `pintaildb_api` | VARCHAR | the interface that opened the database | GLOBAL | Which client interface opened the database (such as 'capi' or 'cli'); it is added to the user agent string shown by PRAGMA user_agent. Can only be given when the database is opened. |
| `profiling_coverage` | VARCHAR | `SELECT` | LOCAL | Which queries the profiler covers: 'SELECT' (only SELECT statements) or 'ALL'. |
| `profiling_output`, `profile_output` | VARCHAR | empty | LOCAL | The file the profiler writes to. When empty, profiling output is printed to the terminal. |
| `profiling_renderer_settings` | MAP(VARCHAR, VARCHAR) | `{}` | LOCAL | Options for the renderer of profiling output, as a map such as {'max_extra_lines': 100}. Options the current renderer does not know are ignored. |
| `progress_bar_time` | BIGINT | `2000` | LOCAL | How long, in milliseconds, a query must run before the progress bar appears. Accepted for compatibility; has no effect. |
| `tracked_metrics` | VARCHAR[] | `[*]` | LOCAL | Glob patterns naming the profiling metrics to collect, such as ['query.*', 'optimizer.*']. |
