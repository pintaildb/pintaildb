# pintaildb-capi: design

For people working on the crate. To use it, see [`README.md`](README.md).

The C API of PintailDB: the library `libpintaildb_capi`, built as a shared library, a static library and an rlib,
whose `extern "C"` functions are declared in the header `pintaildb.h`. C programs (and anything that can call C)
use it to open databases, run queries, read results as values, vectors or Arrow arrays, append rows, and register
their own scalar, aggregate, table, cast and copy functions, types, options, replacement scans and log storages.
Every function has the name and signature the header gives it. The crate is a layer over the public `pintaildb`
crate, with `pintaildb-common` for vectors and types and `arrow` for the Arrow C data interface; no other crate
depends on it.

## How a call goes through

```
C caller
  │  pintaildb_query(connection, "SELECT ...", &result)
  ▼
extern "C" fn (one file per area)      the only place pointers are read
  │  ffi::get / ffi::c_str / ffi::slice     handle or pointer ─► &Rust object or slice
  │  ffi::guard                              a panic becomes an error state, never an unwind into C
  ▼
safe Rust over pintail                  ConnectionWrapper ─► pintaildb::Connection::query
  │
  ▼
results written back through C's pointers (ffi::write, ffi::into_handle, ffi::strdup)
```

## Design

**A handle is a pointer to a Rust object, and its type says which.** The opaque handle types of the header
(`pintaildb_database`, `pintaildb_connection`, `pintaildb_prepared_statement`, ...) each implement the `Handle`
trait, which names the Rust type behind them (`DatabaseWrapper`, `ConnectionWrapper`, `PreparedWrapper`, a
`pintaildb::LogicalType`, a `pintaildb::DataChunk`, ...). `ffi::into_handle` boxes an object and gives C the pointer;
`ffi::get` and `ffi::get_mut` turn a handle back into a reference, so every conversion goes through one typed
function instead of a cast at each call.

**Whoever made a handle says who frees it.** A handle from a `pintaildb_create_*`, `pintaildb_open`,
`pintaildb_connect` or `pintaildb_prepare` call is owned by C and freed with its `pintaildb_destroy_*` (or
`pintaildb_close`, `pintaildb_disconnect`), which takes the box back with `ffi::take` and sets C's pointer to
null, so freeing twice does nothing. A handle that points into another object, such as a vector of a data chunk,
is made with `ffi::borrowed_handle` and must not be destroyed. Strings and arrays the library hands out come from
`pintaildb_malloc` and are freed with `pintaildb_free`. A connection is an `Arc<Mutex<Connection>>`
(`SharedConnection`) that its prepared statements and appenders share, so they lock it to run and keep it alive
between calls. The instance cache keeps weak references, so it never keeps a database open by itself.

**Errors are a state plus a message kept where C can find it.** Functions that can fail return a
`pintaildb_state` (`PintailDBSuccess` or `PintailDBError`). The message is kept in the object that failed and read
with its accessor: `pintaildb_result_error` (and `pintaildb_result_error_type`), `pintaildb_prepare_error`,
`pintaildb_appender_error`, and so on; `pintaildb_open_ext` writes a string the caller frees with
`pintaildb_free`. `pintaildb_error_data` (`ErrorData`) carries an error's type and message as an object of its
own. The callbacks of user-defined functions report failure through the info they are given
(`pintaildb_scalar_function_set_error`, the bind and init variants, ...), which the engine turns into the error of
the statement. A panic inside the library is caught by `ffi::guard` and becomes an error state.

**`unsafe` stays at the boundary.** Reading a pointer C passed in, and writing through one, happen only in the
exported functions and the helpers of `ffi.rs` (`get`, `take`, `write`, `c_str`, `bytes`, `slice`, `malloc_copy`,
...), each `unsafe` block with a `// SAFETY:` comment saying what C promised. Behind that the code is safe Rust
calling `pintaildb`. The header's enums are `u32` values with constants rather than Rust enums, so a value C passes
outside the list is just an unknown value, not undefined behaviour. Pointers C gives to be handed back to its
callbacks (extra info, bind data, states) are wrapped in `CPointer`, which the library only copies.

**User functions are adapters from C callbacks to the engine's traits.** Each kind of function has a handle that
collects what the setters set (name, parameter and return types, callbacks, extra info). Registering it builds an
adapter (`CScalarUdf`, `CTableUdf`, `CCastUdf`, `CCopyToUdf`, ...) that implements the matching `pintaildb::udf`
trait and calls the C callbacks: bind when a call is bound, init per thread, and the function on whole chunks,
which C sees as borrowed `pintaildb_data_chunk` and `pintaildb_vector` handles it must not destroy.

**Results are complete when the query returns.** `pintaildb_query` and `pintaildb_execute_prepared` give a
`pintaildb_result` over a materialized result. C reads it either with the column arrays (built the first time a
`pintaildb_value_*` or column accessor asks) or a data chunk at a time with `pintaildb_fetch_chunk`, not both. A
pending result has already run when it is made, so each `pintaildb_pending_execute_task` finds it ready, and
threads lent with `pintaildb_execute_tasks` find no work: the engine runs a statement on its own worker threads.
Arrow going out to C is built with arrow-rs a whole vector at a time and handed over through `arrow::ffi`,
whose release callbacks free it; Arrow coming in is read through the structs of `arrow_c/raw.rs` into checked
views, then copied a column at a time.

**The header is generated from this crate, and the structs are checked against it.** `include/pintaildb.h` is
written by cbindgen (`cbindgen.toml`) from the crate's `extern "C"` functions and `#[repr(C)]` types, and kept in the
repository: after changing the C API, run `tools/make_capi_header.sh` and commit the header; CI fails while it is out
of date. cbindgen reads the crate with its macros expanded (some functions and the handles are made by macros), which
needs a nightly toolchain. `tests/layout.rs` compiles the header with a C compiler and compares the size and field
offsets of each struct with Rust's; without a C compiler it says so and passes.

## Where to add things

| To add | Start in |
|---|---|
| a function of the header | the file of its area, as `#[unsafe(no_mangle)] pub unsafe extern "C" fn`, pointers read through `ffi.rs`, engine calls inside `ffi::guard`; then `tools/make_capi_header.sh` |
| a handle type | its opaque struct in `types.rs` and a `Handle` impl naming its Rust object |
| a struct or enum of the header | `types.rs`, and the struct's sizes and offsets in `tests/layout.rs`; a type no function uses goes in `export.include` of `cbindgen.toml` |
| a kind of user-defined function | a handle and an adapter implementing the `pintaildb::udf` trait, as in `scalar_function.rs` |
| an Arrow type | `arrow_c/export.rs` and `arrow_c/import.rs` |

## Files

Every source file, by area.

### Core

| File | What it does |
|---|---|
| `include/pintaildb.h` | The C header, written by cbindgen from the crate (`tools/make_capi_header.sh`); the release archives ship it. |
| `cbindgen.toml` | What cbindgen puts in the header: the include guard, the comment at the top, types no function uses, the older `varint` names. |
| `src/lib.rs` | The crate root: declares the modules, one per area of the header. |
| `src/types.rs` | The types of `pintaildb.h` laid out as the header lays them out: `pintaildb_string_t`, `pintaildb_date`, `pintaildb_timestamp`, the enums, opaque handles and callback types. |
| `src/ffi.rs` | The FFI boundary: helpers that turn pointers C passes in into references and handles (`into_handle`, `borrowed_handle`), and write results through C pointers (`strdup`, `malloc_copy`). |
| `src/helper.rs` | Small library functions (`pintaildb_malloc`, `pintaildb_free`, `pintaildb_vector_size`, `pintaildb_library_version`) and conversions between engine enums and the header's (`type_id_to_c`, `error_type_to_c`, ...). |
| `src/database.rs` | Databases, the instance cache, configurations and connections: `pintaildb_open`, `pintaildb_open_ext`, `pintaildb_get_or_create_from_cache`, `pintaildb_connect`, `pintaildb_query`; `DatabaseWrapper`, `ConnectionWrapper`. |
| `src/error.rs` | `pintaildb_error_data`: `ErrorData`, an error's type and message. |
| `src/threading.rs` | `pintaildb_execute_tasks`, `pintaildb_create_task_state` and `pintaildb_finish_execution`: threads a client lends to the database. |

### Queries and results

| File | What it does |
|---|---|
| `src/prepared.rs` | Prepared statements (`pintaildb_prepare`, the `pintaildb_bind_*` functions, `pintaildb_execute_prepared`) and extracted statements (`pintaildb_extract_statements`); `PreparedWrapper`, `ExtractedStatements`. |
| `src/pending.rs` | `pintaildb_pending_result`: `PendingWrapper`, a statement's pending execution, polled with `pintaildb_pending_execute_task`. |
| `src/result.rs` | `pintaildb_result`: column names and types, row counts, the `pintaildb_value_*` accessors, the column arrays built on demand, and the result's data chunks. |
| `src/vector.rs` | `pintaildb_data_chunk`, `pintaildb_vector` and validity masks: creating chunks and vectors, reading and writing their data, list, struct and array children. |
| `src/value.rs` | `pintaildb_value`: creating values of every type (`pintaildb_create_varchar`, `pintaildb_create_hugeint`, ...), reading them back (`pintaildb_get_*`), and nested values. |
| `src/logical_type.rs` | `pintaildb_logical_type`: creating types (`pintaildb_create_list_type`, `pintaildb_create_struct_type`, `pintaildb_create_enum_type`, ...) and reading their parts. |
| `src/datetime.rs` | Dates, times and timestamps taken apart and put together (`pintaildb_from_date`, `pintaildb_to_date`, ...), and HUGEINT and DECIMAL conversions. |
| `src/appender.rs` | `pintaildb_appender`: `AppenderWrapper` appends rows to a table, or to a query that reads them as a table, a value at a time or a chunk at a time, and flushes them. |
| `src/table_description.rs` | `pintaildb_table_description`: `TableDescriptionWrapper`, a table's columns, their names, types and defaults. |
| `src/profiling_info.rs` | `pintaildb_profiling_info`: the profile tree of the connection's last statement, its metrics and children. |

### User-defined functions and extensions

| File | What it does |
|---|---|
| `src/scalar_function.rs` | Scalar functions and sets (`pintaildb_create_scalar_function`, `pintaildb_register_scalar_function`): `ScalarFunctionHandle`, registered as a `CScalarUdf` that calls the C bind, init and function. |
| `src/aggregate_function.rs` | Aggregate functions and sets (`pintaildb_create_aggregate_function`): `AggregateFunctionHandle`, whose state, update, combine, finalize and destructor callbacks the engine calls. |
| `src/table_function.rs` | Table functions (`pintaildb_create_table_function`): `TableFunctionHandle`, registered as a `CTableUdf` that runs the C bind, init, local init and function. |
| `src/cast_function.rs` | Casts (`pintaildb_create_cast_function`) and custom types (`pintaildb_register_logical_type`): `CastFunctionHandle`, registered as a `CCastUdf`. |
| `src/copy_function.rs` | Copy functions (`pintaildb_create_copy_function`) for `COPY ... TO / FROM ... (FORMAT name)`: `CopyFunctionHandle`, registered as a `CCopyToUdf` and a table function. |
| `src/function_info.rs` | What callbacks are given: `pintaildb_function_info`, `pintaildb_bind_info`, `pintaildb_init_info`, `pintaildb_client_context` and `pintaildb_expression`. |
| `src/replacement_scan.rs` | `pintaildb_add_replacement_scan`: a C callback that names a table function to call for an unknown table name; `ReplacementScanInfo`. |
| `src/config_option.rs` | `pintaildb_config_option`: options a client registers, which `SET`, `RESET` and `current_setting` then know. |
| `src/catalog.rs` | `pintaildb_catalog` and `pintaildb_catalog_entry`: the catalogs a client context sees and their entries. |
| `src/file_system.rs` | `pintaildb_file_system`: the database's virtual file system with the connection's settings, its open options and file handles (`CFileSystem`, `CFileHandle`). |
| `src/logging.rs` | `pintaildb_log_storage`: log storages whose callback receives each log entry once `SET logging_storage` selects them. |

### Arrow (`src/arrow_c/`)

| File | What it does |
|---|---|
| `src/arrow_c/mod.rs` | The Arrow functions of the C API: Arrow options, `pintaildb_to_arrow_schema`, `pintaildb_data_chunk_to_arrow`, `pintaildb_schema_from_arrow` and `pintaildb_data_chunk_from_arrow`. |
| `src/arrow_c/export.rs` | Engine types and data chunks as Arrow schemas and arrays (`field`, `schema`, `chunk_array`, `chunk_to_ffi`), a whole vector at a time with arrow-rs. |
| `src/arrow_c/import.rs` | Arrow schemas and arrays from C as engine types and vectors (`ArrowType`, `ConvertedSchema`), read a column at a time from unaligned buffers. |
| `src/arrow_c/raw.rs` | The Arrow C data interface structs as a producer hands them in (`ArrowSchema`, `ArrowArray`, `ArrowArrayStream`) and checked safe views of them (`SchemaView`, ...). |
| `src/arrow_c/options.rs` | `ArrowOptions`: the connection settings the Arrow conversion reads. |
| `src/arrow_c/result.rs` | `pintaildb_arrow`: `ArrowResult`, a query result fetched as Arrow arrays (`pintaildb_query_arrow`, `pintaildb_query_arrow_array`). |
| `src/arrow_c/scan.rs` | `pintaildb_arrow_scan` and `pintaildb_arrow_array_scan`: temporary views that read an Arrow stream or array C keeps, through a table function. |

The tests in `tests/` call the exported functions from Rust as a C program would.
