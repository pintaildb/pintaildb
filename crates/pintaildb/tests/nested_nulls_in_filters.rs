//! Filters on columns whose values have no bounds of their own (LIST, ARRAY, MAP, STRUCT, UNION and others) find all their
//! rows where the column has NULLs: some NULLs in a row group don't make it one of only NULLs, which a filter by a function
//! of the column could skip. Each filter has to find what it finds as the FILTER of an aggregate, which skips nothing.

use pintaildb::{Connection, Database};
use std::path::Path;

const GROUP: usize = 2048;

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap_or("NULL".into()))
                .collect()
        })
        .collect()
}

fn directory(name: &str) -> std::path::PathBuf {
    let directory = std::env::temp_dir().join(format!("pintail_nested_nulls_{name}_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// A connection to the database at `target` with small row groups.
fn open(target: &str) -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let attach = format!("ATTACH '{target}' AS f (ROW_GROUP_SIZE {GROUP})");
    rows(&mut connection, &attach);
    rows(&mut connection, "USE f");
    connection
}

/// Five row groups: every 97th row is NULL, and all of the third row group.
fn values(columns: &[(&str, &str)]) -> String {
    let columns: Vec<String> = columns
        .iter()
        .map(|(name, value)| format!("CASE WHEN i % 97 != 5 AND i // {GROUP} != 2 THEN {value} END AS {name}"))
        .collect();
    format!("SELECT i, {} FROM range({}) r(i)", columns.join(", "), 5 * GROUP - 300)
}

const NESTED: [(&str, &str); 8] = [
    ("l", "range(i % 5)"),
    ("a", "array_value(i % 5, i % 3, i)"),
    ("m", "map_from_entries([(k, k + i % 7) for k in range(i % 4)])"),
    ("s", "{'x': i % 5, 'y': 'y' || i % 3, 'l': range(i % 3)}"),
    ("ll", "[range(i % 5), NULL, [i]]"),
    ("ls", "[{'x': i % 5}, NULL]"),
    // more NULLs among the elements than there are rows
    ("ln", "[NULL, NULL, i % 5, NULL]"),
    ("t", "['t' || i % 5, 'a text past twelve bytes ' || i % 5]"),
];

const NESTED_FILTERS: [&str; 48] = [
    "len(l) = 3",
    "len(l) <> 3",
    "len(l) < 2",
    "len(l) IN (0, 4)",
    "len(l) NOT IN (0, 4)",
    "len(l) BETWEEN 1 AND 2",
    "len(l) IS NULL",
    "len(l) IS NOT NULL",
    "len(l) IS DISTINCT FROM 3",
    "len(l) IS NOT DISTINCT FROM 3",
    "len(l) IS NOT DISTINCT FROM NULL",
    "NOT (len(l) = 3)",
    "len(l) = 3 OR i < 10",
    "len(l) = 3 AND i > 4000",
    "coalesce(len(l), 3) = 3",
    "array_length(l) = 3",
    "list_sum(l) >= 0",
    "list_reverse(l)[1] = 2",
    "l IS NULL",
    "l IS NOT NULL",
    "l = [0, 1, 2]",
    "l <> [0, 1, 2]",
    "l < [0, 1]",
    "l IN ([0], [0, 1])",
    "l IS DISTINCT FROM [0, 1, 2]",
    "l[1] = 0",
    "l[4] = 3",
    "list_contains(l, 3)",
    "NOT list_contains(l, 3)",
    "list_position(l, 2) = 3",
    "list_transform(l, lambda x: x + 1)[1] = 1",
    "len(list_filter(l, lambda x: x > 1)) = 2",
    "list_contains(ln, 3)",
    "ln[3] = 3",
    "len(ln) = 4",
    "len(a) = 3",
    "a[1] = 3 AND list_contains(a, 2)",
    "cardinality(m) = 1",
    "m[1] = 4",
    "len(map_keys(m)) = 2",
    "list_contains(map_values(m), 3)",
    "s.x = 3 AND len(s.l) = 2",
    "s IS NOT NULL AND s.y = 'y1'",
    "len(ll) = 3 AND len(ll[1]) = 2",
    "ll[3][1] = 5000",
    "ls[1].x = 3 AND len(ls) = 2",
    "list_contains(t, 't3')",
    "len(t[2]) = 26",
];

/// What the filters find in `from`, on 1 and on 8 threads.
fn check(connection: &mut Connection, what: &str, from: &str, filters: &[&str]) {
    for threads in [1, 8] {
        rows(connection, &format!("SET threads = {threads}"));
        for filter in filters {
            let expected = format!("SELECT count(*) FILTER ({filter}), sum(i) FILTER ({filter}) FROM {from}");
            let sql = format!("SELECT count(*), sum(i) FROM {from} WHERE {filter}");
            let expected = rows(connection, &expected);
            assert_eq!(rows(connection, &sql), expected, "{what}, {threads} threads: {sql}");
        }
    }
}

/// `check`, and the rows that DELETE, UPDATE and joins take by the filters.
fn check_table(connection: &mut Connection, what: &str, filters: &[&str]) {
    check(connection, what, "t", filters);
    for filter in filters {
        let found = rows(connection, &format!("SELECT count(*) FILTER ({filter}) FROM t"));
        let all = rows(connection, "SELECT count(*) FROM t")[0][0]
            .parse::<usize>()
            .unwrap();
        let left = all - found[0][0].parse::<usize>().unwrap();
        for (change, count, expected) in [
            (
                format!("DELETE FROM t WHERE {filter}"),
                "SELECT count(*) FROM t",
                left.to_string(),
            ),
            (
                format!("UPDATE t SET i = -1 WHERE {filter}"),
                "SELECT count(*) FILTER (i = -1) FROM t",
                found[0][0].clone(),
            ),
        ] {
            rows(connection, "BEGIN");
            rows(connection, &change);
            let changed = rows(connection, count);
            rows(connection, "ROLLBACK");
            assert_eq!(changed[0][0], expected, "{what}: {change}");
        }
        let join = format!("SELECT count(*) FROM t JOIN (SELECT range AS k FROM range(20000)) ON i = k WHERE {filter}");
        assert_eq!(rows(connection, &join), found, "{what}: {join}");
    }
}

#[test]
fn nested_columns_of_a_table() {
    let directory = directory("tables");
    let path = directory.join("nested.db").display().to_string();
    let create = format!("CREATE TABLE t AS {}", values(&NESTED));
    let mut memory = open(":memory:");
    rows(&mut memory, &create);
    // (counted by hand, so that the comparisons below can't all be wrong alike)
    let lists = "SELECT count(*) FROM t WHERE len(l) = 3";
    let expected = (0..5 * GROUP - 300)
        .filter(|i| i % 97 != 5 && i / GROUP != 2 && i % 5 == 3)
        .count();
    assert_eq!(rows(&mut memory, lists), [[expected.to_string()]]);
    check_table(&mut memory, "in memory", &NESTED_FILTERS);
    let mut file = open(&path);
    rows(&mut file, &create);
    check_table(&mut file, "in a file", &NESTED_FILTERS);
    rows(&mut file, "CHECKPOINT");
    check_table(&mut file, "after a checkpoint", &NESTED_FILTERS);
    drop(file);
    let mut file = open(&path);
    assert_eq!(rows(&mut file, lists), [[expected.to_string()]]);
    check_table(&mut file, "opened again", &NESTED_FILTERS);
    rows(&mut file, "DELETE FROM t WHERE i % 3 = 0");
    rows(&mut file, "UPDATE t SET l = NULL WHERE i % 7 = 0");
    check(&mut file, "with rows deleted and updated", "t", &NESTED_FILTERS);
    drop((file, memory));
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn other_columns_without_bounds() {
    let columns = [
        (
            "u",
            "CASE WHEN i % 2 = 0 THEN union_value(n := i % 5)::UNION(n BIGINT, t VARCHAR) ELSE union_value(t := 'x')::UNION(n BIGINT, t VARCHAR) END",
        ),
        ("v", "{'x': i % 5}::VARIANT"),
        ("iv", "to_days((i % 5)::INTEGER)"),
        ("b", "(i % 5)::INTEGER::BIT"),
        ("bl", "('b' || i % 5)::BLOB"),
        ("lu", "[to_days((i % 5)::INTEGER)]"),
        ("e", "('e' || i % 5)::ENUM ('e0', 'e1', 'e2', 'e3', 'e4')"),
        ("bn", "(i % 5)::BIGNUM"),
    ];
    let filters = [
        "u.n = 2",
        "u.t = 'x'",
        "union_tag(u) = 't'",
        "u IS NOT NULL",
        "v.x::BIGINT = 3",
        "variant_typeof(v) IS NOT NULL",
        "v IS NULL",
        "iv = INTERVAL 3 DAY",
        "date_part('day', iv) = 3",
        "bit_count(b) = 2",
        "b = 3::INTEGER::BIT",
        "octet_length(b) = 4",
        "octet_length(bl) = 2",
        "bl = 'b3'::BLOB",
        "hex(bl) = '6233'",
        "len(lu) = 1",
        "lu[1] = INTERVAL 3 DAY",
        "e = 'e3'",
        "len(e::VARCHAR) = 2",
        "bn = 3::BIGNUM",
        "bn::VARCHAR = '3'",
    ];
    let directory = directory("others");
    let path = directory.join("others.db").display().to_string();
    let create = format!("CREATE TABLE t AS {}", values(&columns));
    let mut memory = open(":memory:");
    rows(&mut memory, &create);
    check_table(&mut memory, "in memory", &filters);
    let mut file = open(&path);
    rows(&mut file, &create);
    rows(&mut file, "CHECKPOINT");
    drop(file);
    let mut file = open(&path);
    check_table(&mut file, "opened again", &filters);
    drop((file, memory));
    let _ = std::fs::remove_dir_all(&directory);
}

/// The row groups of Parquet files, whose LIST and MAP columns have statistics of their elements only.
#[test]
fn nested_columns_of_parquet_files() {
    let directory = directory("parquet");
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let write = |connection: &mut Connection, path: &Path, query: &str| {
        let copy = format!(
            "COPY ({query}) TO '{}' (FORMAT parquet, ROW_GROUP_SIZE {GROUP})",
            path.display()
        );
        rows(connection, &copy);
    };
    let nulls = directory.join("nulls.parquet");
    write(&mut connection, &nulls, &values(&NESTED));
    // the same without a NULL among the rows
    let none = directory.join("none.parquet");
    let columns: Vec<String> = NESTED
        .iter()
        .map(|(name, value)| format!("{value} AS {name}"))
        .collect();
    let query = format!("SELECT i, {} FROM range({}) r(i)", columns.join(", "), 5 * GROUP - 300);
    write(&mut connection, &none, &query);
    for path in [nulls, none] {
        let from = format!("read_parquet('{}')", path.display());
        let what = path.file_name().unwrap().to_string_lossy().into_owned();
        check(&mut connection, &what, &from, &NESTED_FILTERS);
    }
    let _ = std::fs::remove_dir_all(&directory);
}
