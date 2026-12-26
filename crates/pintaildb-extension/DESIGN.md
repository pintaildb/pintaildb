# pintaildb-extension: design

For people working on the crate. To use it, see [`README.md`](README.md).

`pintaildb-extension` is the SDK PintailDB extensions are written with. An extension is a `cdylib` that depends on it,
implements its traits, registers them from an `init` function and exports that with `export_extension!`; no
`unsafe` is needed in the extension itself. The SDK holds the `unsafe` of the extension's side of the ABI
(`pintaildb-extension-abi`): the trampolines the host calls, and the views of the host's vectors.

```rust
use pintaildb_extension::{Chunk, ColumnMut, Extension, LogicalType, Result, Scalar};

fn init(ext: &mut Extension) -> Result<()> {
    ext.scalar(Scalar::new("twice", vec![LogicalType::BIGINT], LogicalType::BIGINT,
        |args: &Chunk<'_>, out: &mut ColumnMut<'_>| {
            let input = args.column(0);
            let values = input.data::<i64>();
            for (row, slot) in out.data_mut::<i64>().iter_mut().enumerate().take(args.len()) {
                *slot = values[input.index(row)] * 2;
            }
            Ok(())
        }))
}

pintaildb_extension::export_extension!(name: "twice", version: "0.1.0", init: init);
```

`pintaildb-pack` (a binary of `pintaildb-ext-host`) turns the built library into a `.pintaildb_extension` file:
`pintaildb-pack target/release/libtwice.so twice.pintaildb_extension twice 0.1.0`. Then `LOAD 'twice.pintaildb_extension'`
with `allow_unsigned_extensions` on (the shell's `-unsigned`).

## What an extension can add

| | Registered with | Implemented with |
|---|---|---|
| scalar functions, with an optional bind per call and varargs | `Extension::scalar(Scalar)` | `ScalarFunction` (or a closure) |
| table functions, with named parameters and projection pushdown | `Extension::table(Table)` | `TableFunction`, `TableScan`, `TableRun` |
| aggregates, with a typed state per group | `Extension::aggregate(Aggregate)` | `AggregateFunction` |
| copy formats: COPY TO, and COPY FROM through a table function | `Extension::copy(Copy)` | `CopyTo`, `CopyToBound`, `CopyToSink` |
| replacement scans | `Extension::replacement_scan` | a closure from a table name to a `Replacement` |
| settings | `Extension::setting(Setting)` | read with `current_setting` in a bind |

Data crosses a chunk at a time. A `Column` reads a host vector through typed slices (`data::<T>()`, indexed with
`index(row)`), `str_at` for strings and `child` for nested types; a `ColumnMut` writes one (`data_mut`, `set_strs`,
`set_null`, `list_reserve`, `child_mut`). `get_value` and `set_value` are for single values, not rows. Casts,
files (local, and remote where the host has them) and globbing go through the host: `cast`, `cast_vector`,
`InputFile`, `OutputFile`, `glob`. Every callback runs inside `catch_unwind`, so a panic in an extension is an
error of the query.

## Files

| File | What it holds |
|---|---|
| [`src/lib.rs`](src/lib.rs) | the re-exports, `run_init`, `export_extension!` and `static_extension!` (an entry point to link an extension into PintailDB) |
| [`src/function.rs`](src/function.rs) | the traits and definitions of each kind of function, `Extension`, and the `extern "C"` trampolines the host calls |
| [`src/column.rs`](src/column.rs) | `Column`, `ColumnMut`, `OwnedColumn`, `Chunk`, `ChunkMut`, and casts through the host |
| [`src/local.rs`](src/local.rs) | whole columns between host vectors and the extension's own `Vector`s, and `cast_vector` |
| [`src/files.rs`](src/files.rs) | `InputFile`, `OutputFile`, `glob`, `file_size`, `keyword_categories` |
| [`src/types.rs`](src/types.rs) | `LogicalType` to and from `PtType`, and `type_to_bytes` / `type_from_bytes` for storing types in files |
| [`src/host.rs`](src/host.rs) | the host's function table, errors across the ABI, and the panic guard |
