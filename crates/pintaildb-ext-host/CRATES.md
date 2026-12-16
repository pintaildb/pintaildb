# pintaildb-ext-host

Loads extensions into PintailDB, and has the tool `pintaildb-pack`, which makes extension files. It is part of
[PintailDB](https://crates.io/crates/pintaildb), an analytical SQL database that runs inside your program. PintailDB
is a Rust port of [DuckDB](https://duckdb.org).

## Install the tool

If you write extensions, install `pintaildb-pack`:

```bash
cargo install pintaildb-ext-host --bin pintaildb-pack
```

It turns a shared library into a `.pintaildb_extension` file for the platform it runs on. Give it the library, the
file to write, and the extension's name and version:

```bash
pintaildb-pack target/release/libtextstats.so textstats.pintaildb_extension textstats 0.1.0
```

To sign it, make a key pair once and pack with `--sign`. Users who add the printed public key to the setting
`trusted_extension_keys` load the file without allowing unsigned extensions:

```bash
pintaildb-pack keygen textstats.key
pintaildb-pack target/release/libtextstats.so textstats.pintaildb_extension textstats 0.1.0 --sign textstats.key
pintaildb-pack info textstats.pintaildb_extension
```

To write the extension itself, use [`pintaildb-extension`](https://crates.io/crates/pintaildb-extension).

## Do I need the library?

Usually not. It is built into [`pintaildb`](https://crates.io/crates/pintaildb), where you load an extension with SQL:

```sql
SET allow_unsigned_extensions = true;
LOAD 'textstats.pintaildb_extension';
```

## Project status

PintailDB is in beta, and its 0.x versions may still change. It needs Rust 1.95 or later.

## Where it comes from

PintailDB is a Rust port of [DuckDB](https://duckdb.org) and keeps its SQL dialect and file format. DuckDB's code is
used under its MIT licence. PintailDB is not affiliated with or endorsed by DuckDB Labs or the DuckDB Foundation.

## Links

- [Writing an extension](https://pintaildb.github.io/pintaildb/extensions/writing/)
- [The `pintaildb` crate](https://crates.io/crates/pintaildb)
- [API documentation](https://docs.rs/pintaildb-ext-host)
- [Source code](https://github.com/pintaildb/pintaildb)
- [Report a problem](https://github.com/pintaildb/pintaildb/issues)

Released under the [MIT licence](https://github.com/pintaildb/pintaildb/blob/main/LICENSE).
