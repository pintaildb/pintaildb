//! Parquet files that say what can't be. They are in `fixtures/damaged`.

use pintaildb::{Connection, Database};
use std::path::{Path, PathBuf};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures/damaged")
        .join(name)
}

fn fails(connection: &mut Connection, sql: &str, message: &str) {
    let error = connection.query(sql).err().unwrap_or_else(|| panic!("{sql} succeeded"));
    assert!(error.to_string().contains(message), "{sql}: {error}");
}

#[test]
fn a_parquet_column_that_counts_nulls_it_cannot_have() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    let file = fixture("required_column_all_null_statistics.parquet");
    let message = "Column \"x\" cannot hold NULL values but its statistics count 6001 NULL values";
    for sql in ["SELECT sum(x) FROM", "SELECT count(*) FROM"] {
        fails(&mut c, &format!("{sql} '{}' WHERE x = 1", file.display()), message);
        fails(
            &mut c,
            &format!("{sql} '{}' WHERE x IS NOT NULL", file.display()),
            message,
        );
    }
}

#[test]
fn a_parquet_variant_without_its_keys() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    let file = fixture("variant_null_metadata_read.parquet");
    fails(
        &mut c,
        &format!("SELECT * FROM '{}'", file.display()),
        "VARIANT metadata cannot be NULL",
    );
}
