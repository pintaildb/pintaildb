//! In files before storage version 1.5, each segment says at which row it starts. PintailDB doesn't read that, but DuckDB 1.0 and
//! 1.2 find rows by it, those of the elements of lists too.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn remove(path: &Path) {
    for suffix in ["", ".wal", ".wal.checkpoint", ".wal.recovery"] {
        let mut path = path.as_os_str().to_owned();
        path.push(suffix);
        let _ = std::fs::remove_file(path);
    }
}

fn file(name: &str) -> PathBuf {
    Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("{name}.db"))
}

fn query(connection: &mut ClientContext, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    (0..result.row_count())
        .map(|row| {
            let values = (0..result.column_count()).map(|column| result.value(column, row).try_to_string().unwrap());
            values.collect::<Vec<_>>().join("|")
        })
        .collect()
}

fn open(path: &Path, version: &str) -> ClientContext {
    let mut connection = ClientContext::new(DatabaseInstance::new());
    query(
        &mut connection,
        "SET checkpoint_threshold='1TB'; PRAGMA disable_checkpoint_on_shutdown",
    );
    let options = format!("STORAGE_VERSION '{version}', ROW_GROUP_SIZE 2048");
    query(
        &mut connection,
        &format!("ATTACH '{}' AS f ({options}); USE f", path.display()),
    );
    connection
}

/// A number as the file has it, seven bits a byte, and where it ends.
fn number(bytes: &[u8], mut at: usize) -> Option<(u64, usize)> {
    let (mut value, mut shift) = (0, 0);
    loop {
        let byte = *bytes.get(at)?;
        value |= u64::from(byte & 127) << shift;
        at += 1;
        shift += 7;
        if byte < 128 {
            return Some((value, at));
        }
        if shift > 35 {
            return None;
        }
    }
}

/// Of each start that a segment (`DataPointer`) in the file has, how many have it: field 100, the start, then field 101, the
/// count of rows, and field 102, the block, with its field 100.
fn starts(path: &Path) -> BTreeMap<u64, usize> {
    let bytes = std::fs::read(path).unwrap();
    let mut found = BTreeMap::new();
    for at in 0..bytes.len() {
        if bytes[at..].starts_with(&[100, 0])
            && let Some((start, next)) = number(&bytes, at + 2)
            && bytes[next..].starts_with(&[101, 0])
            && let Some((_, next)) = number(&bytes, next + 2)
            && bytes[next..].starts_with(&[102, 0, 100, 0])
        {
            *found.entry(start).or_default() += 1;
        }
    }
    found
}

/// One element a row, so that those of a row group start where its rows do.
const TYPES: [&str; 8] = [
    "i",
    "[i]",
    "CASE WHEN i % 3 > 0 THEN [i] ELSE [NULL] END",
    "[[i]]",
    "['x' || i]",
    "MAP {i: 'x' || i}",
    "{'a': i, 'b': [i]}",
    "[{'a': [i], 'b': 'x' || i}]",
];

#[test]
fn elements_start_where_their_row_group_does() {
    let path = file("element_starts");
    for version in ["v1.0.0", "v1.2.0", "v1.4.0"] {
        for value in TYPES {
            remove(&path);
            let mut connection = open(&path, version);
            query(&mut connection, "SET force_compression='uncompressed'");
            query(
                &mut connection,
                &format!("CREATE TABLE t AS SELECT {value} AS v FROM range(6000) r(i)"),
            );
            query(&mut connection, "CHECKPOINT f");
            drop(connection);
            let starts = starts(&path);
            let of_groups: Vec<usize> = [0, 2048, 4096]
                .iter()
                .map(|start| starts.get(start).copied().unwrap_or(0))
                .collect();
            // the rows and their NULLs at least, and as many in each row group
            assert!(of_groups[0] >= 2, "{version}, {value}: {starts:?}");
            assert_eq!(of_groups[1], of_groups[0], "{version}, {value}: {starts:?}");
            assert_eq!(of_groups[2], of_groups[0], "{version}, {value}: {starts:?}");
        }
    }
}

/// Of arrays there are more elements than rows, and what doesn't fit in one segment goes on where that one ends.
#[test]
fn later_segments_go_on_from_there() {
    let path = file("later_segments");
    for value in ["range(i, i + 40)::BIGINT[40]", "range(i, i + 40)"] {
        remove(&path);
        let mut connection = open(&path, "v1.0.0");
        query(&mut connection, "SET force_compression='uncompressed'");
        query(
            &mut connection,
            &format!("CREATE TABLE t AS SELECT {value} AS v FROM range(4096) r(i)"),
        );
        query(&mut connection, "CHECKPOINT f");
        drop(connection);
        let starts = starts(&path);
        assert!(starts.len() > 3, "{value}: {starts:?}");
        // both row groups have the same segments, those of the second 2048 further
        let mut first: BTreeMap<u64, usize> = BTreeMap::new();
        for (&start, &count) in &starts {
            let before = start.checked_sub(2048).and_then(|start| first.get(&start));
            let of_second = before.copied().unwrap_or(0);
            assert!(of_second <= count, "{value}: {starts:?}");
            first.insert(start, count - of_second);
        }
        let all: usize = starts.values().sum();
        assert_eq!(first.values().sum::<usize>() * 2, all, "{value}: {starts:?}");
    }
}

/// The rows stay what they are when row groups are written again after others, and after one that is gone.
#[test]
fn rows_stay_when_row_groups_are_written_again() {
    let path = file("starts_again");
    let table = "CREATE TABLE t AS SELECT i, CASE WHEN i % 5 > 0 THEN [i, NULL] END AS l, [i, i]::BIGINT[2] AS a, \
                 {'a': [i]} AS s, MAP {i: 'x'} AS m FROM range(10000) r(i)";
    let changes = [
        "UPDATE t SET l = [7] WHERE i = 3000",
        "DELETE FROM t WHERE i BETWEEN 2048 AND 4095",
        "UPDATE t SET a = [0, NULL] WHERE i > 9000",
        "INSERT INTO t SELECT i, [i], [i, i], {'a': []}, MAP {} FROM range(20000, 23000) r(i)",
        "DELETE FROM t WHERE i < 2048",
    ];
    let rows = "SELECT * FROM t ORDER BY i";
    for version in ["v1.0.0", "v1.2.0", "v1.4.0", "v2.0.0"] {
        remove(&path);
        let mut memory = ClientContext::new(DatabaseInstance::new());
        let mut connection = open(&path, version);
        query(&mut memory, table);
        query(&mut connection, table);
        for change in changes {
            query(&mut connection, "CHECKPOINT f");
            query(&mut connection, change);
            query(&mut memory, change);
            query(&mut connection, "CHECKPOINT f");
            drop(connection);
            connection = open(&path, version);
            assert_eq!(
                query(&mut connection, rows),
                query(&mut memory, rows),
                "{version}: {change}"
            );
        }
    }
}
