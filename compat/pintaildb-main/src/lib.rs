//! Renamed to [`pintaildb-database`](https://crates.io/crates/pintaildb-database). This last version only re-exports it.
//!
//! In `Cargo.toml`, write `pintaildb-database` instead of `pintaildb-main`, and in `use` lines `pintaildb_database`
//! instead of `pintaildb_main`. Most programs need only [`pintaildb`](https://crates.io/crates/pintaildb).

pub use pintaildb_database::*;
