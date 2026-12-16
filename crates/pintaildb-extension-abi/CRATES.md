# pintaildb-extension-abi

The binary interface between PintailDB and its loadable extensions, as Rust types and a C header. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Do I need this crate?

- **To write an extension in Rust,** use [`pintaildb-extension`](https://crates.io/crates/pintaildb-extension), a safe
  API over this one.
- **To write one in C, C++ or another language,** use the header in this crate,
  [`include/pintaildb_extension.h`](https://github.com/pintaildb/pintaildb/blob/main/crates/pintaildb-extension-abi/include/pintaildb_extension.h).

PintailDB has its own extension format: DuckDB extensions do not load in PintailDB, nor the other way round.

## Versions

An extension runs on a PintailDB with the same major interface version and the same or a newer minor one:

```rust
use pintaildb_extension_abi::{abi_version, compatible};

let host = abi_version(1, 5);
assert!(compatible(host, abi_version(1, 2)));
assert!(!compatible(host, abi_version(1, 6)));
assert!(!compatible(host, abi_version(2, 0)));
```

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Writing an extension](https://pintaildb.github.io/pintaildb/extensions/writing/)
- [The extension file format](https://pintaildb.github.io/pintaildb/extensions/file-format/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-extension-abi)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
