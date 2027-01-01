//! An UPDATE to a value that counts as equal, but is another, is there after a checkpoint and in a file opened again.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::path::Path;

fn run(path: &Path, version: &str, sql: &str) -> Vec<String> {
    let mut connection = ClientContext::new(DatabaseInstance::new());
    let attach = format!("ATTACH '{}' AS f (STORAGE_VERSION '{version}'); USE f", path.display());
    connection.query(&attach).unwrap();
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| result.value(0, row).try_to_string().unwrap())
        .collect()
}

#[test]
fn a_change_to_an_equal_value_is_saved() {
    let path = Path::new(env!("CARGO_TARGET_TMPDIR")).join("equal_values_changed.db");
    for version in ["v1.0.0", "v1.4.0", "v2.0.0"] {
        for key in ["", " PRIMARY KEY"] {
            for (ty, from, to) in [
                ("INTERVAL", "INTERVAL '1 month'", "INTERVAL '30 days'"),
                ("INTERVAL", "INTERVAL '30 days'", "INTERVAL '1 month'"),
                ("INTERVAL", "INTERVAL '1 day'", "INTERVAL '24 hours'"),
                ("INTERVAL[]", "[INTERVAL '1 month']", "[INTERVAL '30 days']"),
                (
                    "STRUCT(a INTERVAL)",
                    "{'a': INTERVAL '1 month'}",
                    "{'a': INTERVAL '30 days'}",
                ),
                ("DOUBLE", "'-0.0'", "'0.0'"),
                ("FLOAT", "'0.0'", "'-0.0'"),
            ] {
                let _ = std::fs::remove_file(&path);
                let context = format!("{version}, {ty}{key}: {from} to {to}");
                let create = format!(
                    "CREATE TABLE t(i INTEGER{key}, v {ty}); INSERT INTO t SELECT i, {from} FROM range(3000) r(i); CHECKPOINT f"
                );
                run(&path, version, &create);
                // in a file opened again, whose rows the checkpoint compares
                run(
                    &path,
                    version,
                    &format!("UPDATE t SET v = {to} WHERE i = 7; CHECKPOINT f"),
                );
                let texts = |of: &str| run(&path, version, &format!("SELECT ({of})::{ty}::VARCHAR"));
                let found = |rows: &str| {
                    run(
                        &path,
                        version,
                        &format!("SELECT DISTINCT v::VARCHAR FROM t WHERE {rows}"),
                    )
                };
                assert_ne!(texts(from), texts(to), "{context}");
                assert_eq!(found("i = 7"), texts(to), "{context}");
                assert_eq!(found("i <> 7"), texts(from), "{context}, the other rows");
            }
        }
    }
    let _ = std::fs::remove_file(&path);
}
