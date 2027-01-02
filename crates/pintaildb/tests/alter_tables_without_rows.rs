//! A table without rows whose columns an ALTER changed: the file can be opened again, and has the new columns.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

const ALTERS: [&str; 9] = [
    "ALTER TABLE t DROP COLUMN b",
    "ALTER TABLE t ALTER b TYPE VARCHAR",
    "ALTER TABLE t ALTER b TYPE BIGINT",
    "ALTER TABLE t ALTER l TYPE VARCHAR",
    "ALTER TABLE t ALTER b TYPE INTEGER[] USING [b]",
    "ALTER TABLE t ADD COLUMN d VARCHAR DEFAULT 'x'",
    "ALTER TABLE t RENAME b TO e",
    // as many columns as before, and of the same types
    "ALTER TABLE t DROP COLUMN l; ALTER TABLE t ADD COLUMN l INTEGER[]",
    "ALTER TABLE t DROP COLUMN b; ALTER TABLE t DROP COLUMN l; ALTER TABLE t ADD COLUMN b INTEGER",
];

/// Runs `setup` and then each ALTER on a file of its own with `options`, and looks at it once it is opened again.
fn check(name: &str, options: &str, setup: &[&str]) {
    let folder = std::env::temp_dir().join(format!("pintaildb_alter_without_rows_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    for (number, alter) in ALTERS.iter().enumerate() {
        // the ALTER is saved by a checkpoint, by the one of closing the file, or by the next one after the log
        for saved_by in ["CHECKPOINT", "DETACH", "log"] {
            let path = folder.join(format!("{number}_{saved_by}.db")).display().to_string();
            let open = |options: &str| {
                let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
                rows(&mut connection, &format!("ATTACH '{path}' AS f{options}"));
                rows(&mut connection, "USE f");
                connection
            };
            let mut connection = open(options);
            for sql in ["CREATE TABLE other AS SELECT i FROM range(5000) r(i)"]
                .iter()
                .chain(setup)
            {
                rows(&mut connection, sql);
            }
            rows(&mut connection, "CHECKPOINT");
            if saved_by == "log" {
                rows(&mut connection, "PRAGMA disable_checkpoint_on_shutdown");
            }
            for part in alter.split("; ") {
                rows(&mut connection, part);
            }
            let columns = "SELECT column_name, data_type FROM pintaildb_columns() \
                           WHERE database_name = 'f' AND table_name = 't' ORDER BY column_index";
            let expected = rows(&mut connection, columns);
            match saved_by {
                "CHECKPOINT" => drop(rows(&mut connection, "CHECKPOINT")),
                "DETACH" => {
                    rows(&mut connection, "USE memory");
                    rows(&mut connection, "DETACH f");
                }
                _ => assert!(std::fs::metadata(format!("{path}.wal")).unwrap().len() > 0),
            }
            drop(connection);
            for _ in 0..3 {
                let mut connection = open("");
                let whence = format!("{name}, {alter}, saved by {saved_by}");
                assert_eq!(rows(&mut connection, columns), expected, "{whence}");
                assert_eq!(rows(&mut connection, "FROM t"), [""; 0], "{whence}");
                assert_eq!(
                    rows(&mut connection, "SELECT sum(i) FROM other"),
                    ["12497500"],
                    "{whence}"
                );
                // and it can be written on
                rows(&mut connection, "INSERT INTO t (k) SELECT i FROM range(3000) r(i)");
                assert_eq!(rows(&mut connection, "SELECT sum(k) FROM t"), ["4498500"], "{whence}");
                rows(&mut connection, "DELETE FROM t");
            }
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}

const TABLE: &str = "CREATE TABLE t (k INTEGER, b INTEGER, l INTEGER[])";
const FILL: &str = "INSERT INTO t SELECT i, i, [i] FROM range(3000) r(i)";

#[test]
fn a_table_that_never_had_rows() {
    check("new", "", &[TABLE]);
}

#[test]
fn a_table_whose_rows_were_deleted() {
    check("deleted", "", &[TABLE, FILL, "CHECKPOINT", "DELETE FROM t"]);
}

#[test]
fn a_table_that_was_truncated() {
    check("truncated", "", &[TABLE, FILL, "CHECKPOINT", "TRUNCATE t"]);
}

#[test]
fn a_table_with_a_key() {
    let table = "CREATE TABLE t (k INTEGER PRIMARY KEY, b INTEGER, l INTEGER[])";
    check("key", "", &[table]);
    check("key_deleted", "", &[table, FILL, "CHECKPOINT", "DELETE FROM t"]);
}

#[test]
fn a_table_of_an_older_format() {
    check("older", " (STORAGE_VERSION 'v1.0.0')", &[TABLE]);
}

/// Files of version 0.4.4, whose last checkpoint left the list of `t` as it was before the ALTER.
#[test]
fn files_with_a_list_of_the_columns_before() {
    let folder = std::env::temp_dir().join(format!("pintaildb_alter_without_rows_old_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&folder);
    std::fs::create_dir_all(&folder).unwrap();
    for (name, columns) in [
        ("dropped_column", ["k|INTEGER", "l|INTEGER[]"].as_slice()),
        ("changed_type", &["k|INTEGER", "b|VARCHAR", "l|INTEGER[]"]),
        ("added_column", &["k|INTEGER", "b|INTEGER", "l|INTEGER[]", "c|VARCHAR"]),
    ] {
        let fixtures = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        let path = folder.join(format!("{name}.db"));
        std::fs::copy(fixtures.join(format!("{name}_without_rows.db")), &path).unwrap();
        // as it is, then once something else was saved in it, and then with rows in the table
        for round in 0..4 {
            let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
            let read_only = if round == 0 { " (READ_ONLY)" } else { "" };
            rows(&mut connection, &format!("ATTACH '{}' AS f{read_only}", path.display()));
            rows(&mut connection, "USE f");
            let found = rows(
                &mut connection,
                "SELECT column_name, data_type FROM pintaildb_columns() \
                 WHERE database_name = 'f' AND table_name = 't' ORDER BY column_index",
            );
            assert_eq!(found, columns, "{name}, {round}");
            let other = rows(
                &mut connection,
                "SELECT count(*), sum(i), max(s) FROM other WHERE i < 100",
            );
            assert_eq!(other, ["100|4950|text 99"], "{name}, {round}");
            let in_t = if round == 3 { "3000" } else { "0" };
            assert_eq!(rows(&mut connection, "FROM v"), [in_t], "{name}, {round}");
            match round {
                0 => {}
                1 => drop(rows(&mut connection, "INSERT INTO other VALUES (100, 'more')")),
                2 => drop(rows(
                    &mut connection,
                    "INSERT INTO t (k, l) SELECT i, [i] FROM range(3000) r(i)",
                )),
                _ => assert_eq!(
                    rows(&mut connection, "SELECT sum(k), sum(l[1]) FROM t"),
                    ["4498500|4498500"]
                ),
            }
        }
    }
    std::fs::remove_dir_all(folder).unwrap();
}

/// A damaged file that counts no rows for a table with row groups: they are not left out.
#[test]
fn row_groups_are_read_whatever_the_table_counts() {
    let path = std::env::temp_dir().join(format!("pintaildb_counted_as_none_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let open = || {
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        rows(
            &mut connection,
            &format!("ATTACH '{}' AS f (BLOCK_SIZE 16384)", path.display()),
        );
        connection
    };
    rows(&mut open(), "CREATE TABLE f.t AS SELECT i AS k FROM range(99) r(i)");

    // field 102 of the table, `total_rows`, and the checksum of its block, which goes by words of 8 bytes
    let mut file = std::fs::read(&path).unwrap();
    let mut changed = 0;
    for block in file[3 * 4096..].chunks_exact_mut(16384) {
        while let Some(at) = block.windows(3).position(|bytes| bytes == [102, 0, 99]) {
            let word = (at + 2) / 8 * 8;
            let part = |block: &[u8]| {
                u64::from_le_bytes(block[word..word + 8].try_into().unwrap()).wrapping_mul(0xbf58476d1ce4e5b9)
            };
            let before = part(block);
            block[at + 2] = 0;
            let checksum = u64::from_le_bytes(block[..8].try_into().unwrap()) ^ before ^ part(block);
            block[..8].copy_from_slice(&checksum.to_le_bytes());
            changed += 1;
        }
    }
    assert!(changed > 0);
    std::fs::write(&path, file).unwrap();

    for _ in 0..2 {
        let found = rows(&mut open(), "SELECT count(k), sum(k) FROM f.t");
        assert_eq!(found, ["99|4851"]);
    }
    std::fs::remove_file(path).unwrap();
}
