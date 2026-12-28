# pintaildb-common: design

For people working on the crate. To use it, see [`README.md`](README.md).

The building blocks every other PintailDB crate shares: the type system, scalar values, vectors and data chunks,
the typed executors that kernels are written with, the row format of hash tables and sorting, sort keys and
hashing, errors, binary serialization, the file system layer and the process allocator. It sits at the bottom of
the crate graph and depends on no other PintailDB crate; every other crate uses it, the parser and the engine
(`pintaildb-core`) first of all.

## How data is held

```
DataChunk                 up to STANDARD_VECTOR_SIZE (2048) rows, one Vector per column
  └─ Vector               a LogicalType plus one of four representations
       ├─ Flat            Arc<DataBuffer> of typed values, ValidityMask, string bytes or child vectors
       ├─ Constant        the same, with one row that every row shares
       ├─ Dictionary      SelectionVector into a child Vector (with its hashes cached)
       └─ Sequence        start + i * increment, nothing stored

kernel closure ──► executor::unary / binary / select ──► picks a loop by representation ──► result Vector
```

Operators pass `DataChunk`s between them. A kernel never looks at the representation itself: it hands a closure
over plain Rust values (`i64`, `f64`, `&[u8]`, ...) to an executor, which reads the input in whatever form it
arrives and writes a flat or constant result.

## Design

**A vector records how its rows are stored, not only what they are.** `Vector` is a flat array, a constant, a
dictionary over a child vector, or an integer sequence (`VectorType`). Filtering a vector does not copy it:
`slice` wraps it in a dictionary, and slicing a dictionary composes the two selections. Code that needs one view
of any of them calls `to_unified`, which gives a `UnifiedFormat` where row `i` is at `data[sel.get(i)]`;
`flatten` turns any vector into a flat one when that is simpler. A dictionary can carry `DictionaryHashes`, the
hashes of its child's rows, computed once when enough rows ask for them and shared by every slice of it.

**Buffers are shared, and copied before a write.** The values of a flat vector are an `Arc<DataBuffer>`, so
cloning a vector is cheap. `data_mut` goes through `Arc::make_mut`, so a writer copies
a buffer another vector still holds, and clones never see each other's writes. `prepare_flat` reuses a buffer
when its vector is the only owner, and `VectorCache` gives a scan the buffer of its previous vector back once
nothing else holds it.

**Values are typed slices over aligned memory.** A `DataBuffer` is a `Vec<u128>`, so it is 16-byte aligned and
can be viewed as a slice of any `NativeType`: the sealed set of plain-old-data types (integers, floats, `bool`,
`Interval`, `StringT`, `ListEntry`, ...) for which all-zero bytes are a valid value. `data::<T>()` and
`data_mut::<T>()` check `T` against the vector's physical type. LIST values are `ListEntry` (offset, length)
slices of a child vector, STRUCT columns are child vectors, and ARRAY row `i` is a fixed run of child rows.

**Strings are 16 bytes.** A `StringT` holds a 4-byte length and a 4-byte prefix; strings of up to 12 bytes
continue inline, longer ones store a pointer to bytes in the vector's `StringBuffer`. Comparisons can often stop
at the prefix, and short strings need no allocation. A `StringT` does not own its bytes, so reading a long one is
`unsafe`; the vector accessors (`str_at`, `set_str`, `write_strs`) tie the bytes to the vector's lifetime, and
`data_mut` refuses string vectors. A vector that copies strings from another without their bytes keeps the other
buffer alive with `keep_strings_alive` (`StringCopy::Reference`); `StringCopy::Deep` copies the bytes instead,
for collections that must own what they hold.

**NULLs cost nothing until there is one.** A `ValidityMask` has no bitmap while every row is valid. The
executors walk the bitmap 64 rows at a time, so a block of all-valid rows runs without a bit test and a block of
all-NULL rows is skipped.

**Kernels are closures given to typed executors.** `executor` has `unary`, `binary` and `select`, with
`_nullable` (the closure may return NULL) and `_fallible` (it may return an error) forms, and string forms
(`unary_str`, `unary_str_to_str`, `binary_str`, ...). A constant input gives a constant result, a flat input a
tight loop, and anything else goes through the unified format; a NULL input gives NULL without calling the
closure. `unary_pure` runs a closure once per entry of a dictionary that has no more entries than rows, and `select` returns the
`SelectionVector` of the rows a predicate keeps, which filters slice their chunk with.

**Hash tables and sorts use a row format.** `TupleDataLayout` places a row's validity bits first, then (for rows
with variable-size columns) a heap size, then the columns packed without padding, then 8-byte-aligned aggregate
states. `TupleDataCollection` appends rows into 256 KiB blocks that never move, so a `RowPtr` stays valid until
the collection is reset; strings go into the collection's own `StringBuffer`, and LIST and ARRAY columns are kept
in a side store, the row holding the value's index in it. `RowMatcher` compares chunk columns with candidate rows
to confirm hash-table hits. Sorting uses `sort_key`: each row becomes a byte string whose `memcmp` order is the
SQL order of its values, `DESC` and `NULLS FIRST/LAST` included.

**Hashes are part of the format.** `hash` decides hash-table and partition placement and is what the SQL
function `hash()` returns, so its values are fixed: `murmur64` of each value, combined across columns with
`combine_hash`, with a fixed hash for NULL.

**`Value` is for cold paths.** `Value` is one typed SQL value (`ValueData` by physical type, with nested values
as lists of `Value`). Constants in plans, the binder, error messages and tests use it, and
`Vector::get_value` / `set_value` convert between the two. Per-row work goes through the typed slices and the
executors instead.

**Stored formats are tagged by field.** `BinarySerializer` writes an object as properties, each a little-endian
`u16` field id followed by its value, ended by field id `0xFFFF`; integers are LEB128 varints, and a property
equal to its default is left out and filled back in on read. The write-ahead log, checkpoints and serialized
plans in `pintaildb-core` use it, and `SerializationOptions` picks the `StorageVersion` to write.

**File handles read at an offset.** `FileHandle` has `read_at` and `write_at` and no position of its own, so one
handle can be read from many threads. `VirtualFileSystem` holds the registered `FileSystem`s and gives each path
to the first that `can_handle` it, or to the local one when none does. The local one is here, the remote ones live in `pintaildb-httpfs` and
`pintaildb-azure`. The client's settings reach a file system through `FileOpener`, so nothing here knows about the
client.

**What a lower crate needs from a higher one is passed in.** `types::set_keyword_check` takes the parser's
keyword test, which `pintaildb-database` installs at start-up, so `sql_identifier` can quote keywords without this
crate using the parser. `interrupt` holds the interrupt flag and deadline of the running query here, so that the
binder and the pipelines can both poll it without one using the other.

**The allocator gives large blocks back to the system.** `PintailAllocator` is the system allocator, except that
on macOS a block of `MAPPED_FROM` (512 KiB) or more, or of a storage block's size (`STORAGE_BLOCK_BYTES`), is a
mapping of its own, unmapped when freed. Up to 128 MiB of freed mappings are kept for the next blocks of their
sizes, with their pages marked reusable so they don't count in the footprint. Without this, freed buffers of a
few hundred kilobytes stay in malloc's regions and a query's footprint grows past its peak use. The shell
(`pintaildb-cli`) declares it as the global allocator.

**`unsafe` stays in a few modules, behind safe APIs.** It is in `vector/` (the aligned buffer and string
writes), `types/string_t.rs`, `types/native.rs`, `row/`, `hash.rs`, `alloc.rs` and the `prefetch` hint in
`lib.rs`. Every block has a `// SAFETY:` comment, and the code has `cfg(miri)` paths so that
`cargo miri test -p pintaildb-common` can run the crate's tests.

## Where to add things

| To add | Start in |
|---|---|
| a logical type | `LogicalTypeId` and `PhysicalType` in `types/mod.rs`, its payload in `value.rs`, `get_value` / `set_value` in `vector/mod.rs`, then `hash.rs`, `sort_key.rs` and `serializer.rs` |
| a new shape of kernel | `executor.rs`, next to the executor closest to it, with tests in `executor/tests.rs` |
| a file system | a type implementing `FileSystem` and `FileHandle` (see `file_system/local.rs`), registered with `VirtualFileSystem::register` |
| a column type in hash tables or sorts | `row/layout.rs`, then scatter and gather in `row/collection.rs` and the comparison in `row/matcher.rs` |
| a serialized type | a `Serialize` / `Deserialize` impl in `serializer.rs`, with its field ids |

## Files

Every source file, by module.

| File | What it does |
|---|---|
| `src/lib.rs` | Declares the modules, re-exports `Error`, `ErrorKind` and `Result`, and defines `STANDARD_VECTOR_SIZE` (2048 rows), `SPILL_FILE_PREFIX` and the `prefetch` hint. |
| `src/alloc.rs` | `PintailAllocator`, the process allocator: the system allocator, except that on macOS blocks of `MAPPED_FROM` bytes or more (or of `STORAGE_BLOCK_BYTES`) get their own mapping, returned to the system when freed. |
| `src/column_data.rs` | `ColumnDataCollection`, an append-only chunked columnar buffer that results, CTEs and in-memory tables are materialized into, and `ParallelScanState` for scanning it from several threads. |
| `src/comparison.rs` | The total order on stored values (NaN equal to NaN and largest, `-0.0 == 0.0`) and `ComparisonType`, including the NULL-aware `DISTINCT FROM` forms. |
| `src/error.rs` | `Error` with its `ErrorKind` and optional query position, and the `Result` alias. |
| `src/executor.rs` | The typed vector executors: `unary`, `unary_pure`, `unary_nullable`, `unary_fallible`, `binary`, `binary_nullable`, `binary_fallible`, the string variants (`unary_str`, `unary_str_to_str`, `binary_str`, ...) and `select` / `select_binary`. |
| `src/executor/tests.rs` | Tests of the executors. |
| `src/fmt_float.rs` | `format_with_spec` and `format_hex_float`: the digits printed for a finite FLOAT or DOUBLE, with `FloatSpec` and `FloatFormat`. |
| `src/geojson.rs` | `to_geojson` and `from_geojson`: GeoJSON text of a GEOMETRY and the GEOMETRY of GeoJSON. |
| `src/geometry.rs` | GEOMETRY values as little-endian ISO WKB: `from_wkb`, `from_wkt`, `to_wkt`, `geometry_type`, `GeometryType` and the bounding box `Extent`. |
| `src/geometry_crs.rs` | `Crs`, the coordinate reference system of a `GEOMETRY(crs)` type: parsing, identifying (`try_identify`) and the built-in `default_coordinate_systems`. |
| `src/hash.rs` | Hashing: `murmur64`, `hash_bytes`, `hash_vector` and `combine_hash` over vectors, and the `HashValue` trait. |
| `src/interrupt.rs` | `InterruptHandle` and the per-thread interrupt state and deadline (`max_execution_time`) that pipelines and the binder poll with `check`. |
| `src/json.rs` | `Json`, a parsed JSON value that accepts NaN, Infinity and trailing commas: `parse`, `parse_prefix`, `write`, `pretty`. |
| `src/memory_tag.rs` | `MemoryTag`, what buffer-pool memory is used for, `MemoryInformation` and the `MemoryUsage` trait behind `pintaildb_memory()`. |
| `src/path.rs` | `Path`: a path parsed into scheme, authority, anchor and normalized segments, with `join` and `to_path_string`. |
| `src/render_width.rs` | `render_width`, `char_width` and `next_grapheme_cluster`: display widths and grapheme clusters for the box renderers. |
| `src/serde_impls.rs` | The serde form of `LogicalType`, `Value` (their storage encoding) and `DataChunk` (its types and a frame of the chunk codec), for plan fragments. |
| `src/serializer.rs` | `BinarySerializer` and its deserializer, the `Serialize`, `Deserialize` and `EnumNames` traits, and `SerializationOptions`, for binary and JSON serialization of plans and storage metadata. |
| `src/serializer/tests.rs` | Tests of the serializer. |
| `src/sort_key.rs` | `OrderModifiers` (`OrderType`, `NullOrder`) and `RowKey`, the byte-comparable sort and group keys of rows, with `RowKeyMap`, `RowKeySet` and `RowKeyBuffer`. |
| `src/sort_key/sorted_rows.rs` | `SortedRows`: the rows of chunks in the order of their sort keys, gathered as they are asked for. |
| `src/sort_key/tests.rs` | Tests of the sort keys. |
| `src/storage_version.rs` | `StorageVersion`: the version of a database file's format, looked up by release name (`from_name`) or serialization number. |
| `src/string_cast.rs` | Text of values: `format_double`, `format_float`, `format_decimal`, `format_blob` and `escape_nested_string`. |
| `src/string_util.rs` | String helpers for error messages: `similarity_score`, `top_n_levenshtein`, `candidates_error_message`, plus `bytes_to_human_readable` and `parse_formatted_bytes`. |
| `src/value.rs` | `Value`, a single typed SQL value with its `ValueData` payload, for constants, the binder and row-at-a-time access. |
| `src/variant.rs` | `VariantNode`, a VARIANT value as a self-contained byte string: building from a `Value`, rendering, `encode` and `decode`. |
| `src/variant/shredding.rs` | VARIANT shredding: `ShreddingStats` picks a common shape, `shred` and `unshred` split values into typed and untyped parts for storage. |

### `src/file_system/`

| File | What it does |
|---|---|
| `src/file_system/mod.rs` | The `FileSystem` and `FileHandle` traits, `OpenFlags`, `FileStats`, `FileOpener` (client settings passed down), `HttpLogger`, `RemoteStats` and secret values. |
| `src/file_system/local.rs` | `LocalFileSystem`: files on the local disk. |
| `src/file_system/virtual_fs.rs` | `VirtualFileSystem`: holds the registered file systems and hands each path to the one that accepts it. |
| `src/file_system/download_cache.rs` | `DownloadCache`: whole files a remote file system downloaded during one query, shared by every handle on that path. |
| `src/file_system/metadata_cache.rs` | `MetadataCache`: size, ETag, last-modified time and object version of remote files, so reopening needs no HEAD request. |

### `src/row/`

| File | What it does |
|---|---|
| `src/row/mod.rs` | The row format: rows of mixed-type values stored contiguously for hash tables, aggregation and sorting; re-exports the types below. |
| `src/row/layout.rs` | `TupleDataLayout`: column offsets, validity bits (`RowValidity`) and aggregate-state slots of a row; `align8`. |
| `src/row/collection.rs` | `TupleDataCollection`, the store of rows, and `RowPtr`, the address of one row. |
| `src/row/matcher.rs` | `RowMatcher`: compares chunk columns against candidate rows to confirm hash-table hits. |
| `src/row/tests.rs` | Tests of the row format. |

### `src/timezone/`

| File | What it does |
|---|---|
| `src/timezone/mod.rs` | `Zone` and the session time zone (`current`, `with_zone`, `find_zone`, `find_calendar`) used for TIMESTAMPTZ once `LOAD icu` has run. |
| `src/timezone/data.rs` | Reads the compressed time zone database into tables the first time a zone is needed. |
| `src/timezone/rules.rs` | The offsets of a zone: its transitions, then its recurring daylight saving rule. |
| `src/timezone/tz_data.zst` | The IANA time zone data, compressed with zstd, embedded in the crate. |

### `src/types/`

| File | What it does |
|---|---|
| `src/types/mod.rs` | `LogicalType`, `LogicalTypeId` and `PhysicalType`, with type properties and re-exports of the types below. |
| `src/types/bignum.rs` | BIGNUM values as sign-and-magnitude bytes that compare like the numbers: conversions and `add`, `subtract`, `negate`. |
| `src/types/bit.rs` | BIT values: `string_to_bit`, `bit_to_string`, `get_bit`, `bit_count`, `bitwise` and friends. |
| `src/types/date.rs` | `Date` (days since 1970-01-01): parsing, `from_ymd`, `to_ymd` and calendar helpers. |
| `src/types/date_part.rs` | `DatePart`, the components named in `date_part`, `extract` and interval literals. |
| `src/types/extension.rs` | `ExtensionTypeText` and `register_extension_type`: text casts of types an extension adds under its own name. |
| `src/types/identifier.rs` | `sql_identifier`, which quotes an identifier when needed, and `set_keyword_check`, through which the parser supplies its keywords. |
| `src/types/interval.rs` | `Interval` (months, days, microseconds): parsing, normalization and comparison. |
| `src/types/native.rs` | `NativeType`, the fixed-width types vectors store, and `ListEntry`, a list's slice of its child vector. |
| `src/types/string_t.rs` | `StringT`, the 16-byte string view with inlined short strings, and `StringHeap`, an arena for string bytes. |
| `src/types/time.rs` | `Time` (microseconds since midnight), TIME WITH TIME ZONE, parsing and the `MICROS_PER_*` constants. |
| `src/types/timestamp.rs` | `Timestamp` (microseconds since the epoch): parsing with and without offsets, and `timestamp_to_string`. |
| `src/types/uuid.rs` | `uuid_from_str` and `uuid_to_string`. |

### `src/vector/`

| File | What it does |
|---|---|
| `src/vector/mod.rs` | `Vector`, a column of values in flat, constant, dictionary or sequence form (`VectorType`), with typed access, `UnifiedFormat` and `DictionaryHashes`. |
| `src/vector/buffer.rs` | `DataBuffer`, the 16-byte-aligned value storage, and `StringBuffer`: owns the bytes of a vector's non-inlined strings and keeps borrowed buffers alive. |
| `src/vector/cache.rs` | `VectorCache`: reuses the buffer of a scan's last vector for its next one. |
| `src/vector/chunk.rs` | `DataChunk`: a set of equally long column vectors, the unit operators pass between them. |
| `src/vector/copy.rs` | `StringCopy` and the `copy_from` / `copy_range_from` routines that copy rows between vectors. |
| `src/vector/gather.rs` | `ChunkRows`: gathers rows of many chunks in any order. |
| `src/vector/selection.rs` | `SelectionVector`: maps output rows to source rows; `compose` and `window`. |
| `src/vector/validity.rs` | `ValidityMask`: one bit per row for NULLs, with no bitmap when all rows are valid. |
| `src/vector/tests.rs` | Tests of vectors. |
