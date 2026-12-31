# pintaildb-main

Renamed to [`pintaildb-database`](https://crates.io/crates/pintaildb-database). This last version only re-exports it.

To use PintailDB in a program, add [`pintaildb`](https://crates.io/crates/pintaildb), which didn't change:

```bash
cargo add pintaildb
```

If your program depends on `pintaildb-main` directly, write the new name in `Cargo.toml` and in `use` lines:

```diff
-pintaildb-main = "0.3"
+pintaildb-database = "0.4"
```

```diff
-use pintaildb_main::ClientContext;
+use pintaildb_database::ClientContext;
```

There will be no later version under the old name.
