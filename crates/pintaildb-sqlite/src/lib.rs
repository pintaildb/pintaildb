//! Reads SQLite database files: the table function `sqlite_scan`, and the tables `ATTACH ... (TYPE sqlite)` makes views
//! of. It reads the file format itself, without SQLite's library, and never writes.
//!
//! [`file`] is the file with its pages and its write-ahead log, [`btree`] the trees and records the rows are in,
//! [`schema`] what the CREATE TABLE statements say, and `scan` makes typed vectors of it. It is compiled in:
//! `pintaildb-database` registers it on every new database with the `sqlite` feature.

pub mod btree;
pub mod file;
mod scan;
pub mod schema;

use std::sync::Arc;

use pintaildb_common::Result;
use pintaildb_common::types::LogicalType;
use pintaildb_core::function::udf::{TableUdfOverload, TableUdfSet, UserFunctions};

pub use file::SqliteFile;

/// The names of the tables in the SQLite database at `path` that `sqlite_scan` reads, without SQLite's own.
pub fn table_names(path: &str) -> Result<Vec<String>> {
    let file = SqliteFile::open(path)?;
    let names = schema::table_names(&file)?;
    file.check_unchanged()?;
    Ok(names)
}

/// Adds `sqlite_scan` to the functions of a database.
pub fn register(functions: &UserFunctions) -> Result<()> {
    let name = "sqlite_scan".to_string();
    functions.register_table(TableUdfSet {
        name: name.clone(),
        functions: vec![Arc::new(TableUdfOverload {
            name,
            arguments: vec![LogicalType::VARCHAR, LogicalType::VARCHAR],
            named_parameters: vec![("all_varchar".to_string(), LogicalType::BOOLEAN)],
            projection_pushdown: true,
            function: Arc::new(scan::SqliteScan),
        })],
    })
}
