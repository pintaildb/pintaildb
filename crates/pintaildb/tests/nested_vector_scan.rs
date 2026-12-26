//! LIST, STRUCT, MAP and UNION columns, and ARRAYs of texts and nested values, read from a database file a vector at a
//! time. The rows must be those of the same table in memory: of all nested types in one another, with NULLs at every
//! level, with empty and very long lists, for texts and numbers of each kind of storage, and where rows are at the borders
//! of vectors, segments and row groups.

use pintaildb::{Connection, Database};
use std::path::PathBuf;

/// More rows than a row group has.
const ROWS: usize = 125_000;

/// Which rows are read: all, few, many, and those around the borders of vectors and of the row group.
const FILTERS: [&str; 9] = [
    "true",
    "i % 1000 = 0",
    "i % 60 = 7",
    "i % 10 = 0",
    "i % 100 < 97",
    "i % 2048 IN (0, 1, 2046, 2047)",
    "i BETWEEN 122870 AND 122890",
    "i BETWEEN 40000 AND 47000",
    "i IN (0, 77777, 122879, 122880, 124999)",
];

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// An empty directory for the files of a test.
fn directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("pintail-nested-scan-{name}-{}", std::process::id()));
    std::fs::remove_dir_all(&directory).ok();
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// The same answers from both tables `t` of rows `i` and values `v`.
fn same(file: &mut Connection, memory: &mut Connection, name: &str) {
    for threads in [1, 16] {
        file.query(&format!("SET threads = {threads}")).unwrap();
        let mut check = |sql: &str| {
            let (stored, expected) = (one(file, sql), one(memory, sql));
            assert!(
                stored == expected,
                "{name}, {threads} threads: {sql}\n{:.300}\nbut in memory\n{:.300}",
                stored,
                expected
            );
        };
        for filter in FILTERS {
            check(&format!(
                "SELECT (count(*), count(v), sum(i), bit_xor(hash(i, v::VARCHAR))) FROM t WHERE {filter}"
            ));
        }
        check("SELECT list(v ORDER BY i) FROM (SELECT * FROM t WHERE i % 1000 = 7) WHERE i < 9000");
        check("SELECT list(v ORDER BY i) FROM (SELECT * FROM t ORDER BY i LIMIT 9 OFFSET 122875)");
        check("SELECT (count(*), sum(i)) FROM t WHERE v IS NULL");
        // values that go on after the scan is done with them
        check(
            "WITH c AS MATERIALIZED (SELECT * FROM t WHERE i % 3 = 0)
             SELECT bit_xor(hash(a.i, a.v::VARCHAR, b.v::VARCHAR)) FROM c a JOIN c b ON a.i = b.i + 3",
        );
    }
}

/// Compares a table of `value`, an expression over the row `i`, of type `ty`, in a file of `version` and in memory.
/// Of the segments of the column in the file, those of `stored` have to be there.
fn stored_as(name: &str, version: &str, ty: &str, value: &str, stored: &[&str]) {
    let directory = directory(name);
    let create =
        |table: &str| format!("CREATE TABLE {table} AS SELECT i, ({value})::{ty} AS v FROM range({ROWS}) r(i)");
    let attach = format!(
        "ATTACH '{}' AS f (STORAGE_VERSION '{version}')",
        directory.join("t.db").display()
    );
    let mut file = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [&attach, &create("f.t"), "DETACH f", &attach, "USE f"] {
        file.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    let segments = one(
        &mut file,
        "SELECT string_agg(DISTINCT compression, ' ') FROM pragma_storage_info('t')
         WHERE column_name = 'v' AND segment_type <> 'VALIDITY'",
    );
    for stored in stored {
        assert!(
            segments.split(' ').any(|segment| segment == *stored),
            "{name}: {stored} is not in {segments}"
        );
    }
    let mut memory = Database::open_in_memory().unwrap().connect().unwrap();
    memory.query(&create("t")).unwrap();
    same(&mut file, &mut memory, name);
    drop((file, memory));
    std::fs::remove_dir_all(&directory).ok();
}

fn reads(name: &str, ty: &str, value: &str, stored: &[&str]) {
    stored_as(name, "v2.0.0", ty, value, stored);
}

/// Lists of 0 to 9 of `element`, an expression over the row `i` and the place `k`, without NULLs, and with NULL lists
/// and elements.
fn lists_of(name: &str, ty: &str, element: &str, stored: &[&str]) {
    reads(
        name,
        &format!("{ty}[]"),
        &format!("[{element} FOR k IN range(i % 10)]"),
        stored,
    );
    let nulls = format!(
        "CASE WHEN i % 11 != 0 THEN [CASE WHEN (i + k) % 7 != 0 THEN {element} END FOR k IN range(i % 10)] END"
    );
    reads(&format!("{name}-nulls"), &format!("{ty}[]"), &nulls, stored);
}

#[test]
fn lists_of_integers() {
    lists_of("integers", "INTEGER", "(i * 3 + k) * 7919 % 100003", &["BitPacking"]);
}

#[test]
fn lists_of_floats() {
    lists_of("decimals", "DOUBLE", "((i * 3 + k) % 5000) / 4", &["ALP"]);
    lists_of("digits", "DOUBLE", "sqrt(i * 3 + k + 0.5)", &["ALPRD"]);
}

#[test]
fn lists_of_texts() {
    lists_of(
        "texts",
        "VARCHAR",
        "'a text that is not short ' || (i * 10 + k)",
        &["DICT_FSST"],
    );
    lists_of(
        "few-texts",
        "VARCHAR",
        "'one of not many texts ' || (i + k) % 50",
        &["DICT_FSST"],
    );
}

/// Of kinds that are decoded whole, though the lists around them are not.
#[test]
fn lists_of_elements_decoded_whole() {
    lists_of("booleans", "BOOLEAN", "(i + k) % 3 = 0", &["BitPacking"]);
    lists_of("intervals", "INTERVAL", "to_seconds(i * 7 + k)", &["Uncompressed"]);
}

/// Older files have texts of other compressions.
#[test]
fn older_files() {
    let texts =
        "CASE WHEN i % 11 != 0 THEN ['a text that is not short ' || (i * 10 + k) % 70000 FOR k IN range(i % 5)] END";
    let fields = "CASE WHEN i % 13 != 0 THEN {'a': i, 'b': [i, NULL], 'c': 'text ' || i % 900} END";
    for version in ["v1.0.0", "v1.4.0"] {
        stored_as(&format!("texts-{version}"), version, "VARCHAR[]", texts, &[]);
        let ty = "STRUCT(a BIGINT, b BIGINT[], c VARCHAR)";
        stored_as(&format!("fields-{version}"), version, ty, fields, &[]);
    }
}

/// Lists longer than a vector, than a segment and than all others together, between empty ones.
#[test]
fn very_long_lists() {
    let long = "CASE WHEN i % 9000 = 77 THEN range(i % 70000) WHEN i % 2048 = 2047 THEN range(5000) WHEN i % 5 = 0 THEN NULL ELSE [] END";
    reads("long", "BIGINT[]", long, &["BitPacking"]);
    let texts = "CASE WHEN i % 30000 = 77 THEN ['some text of element ' || k FOR k IN range(20000)] ELSE [] END";
    reads("long-texts", "VARCHAR[]", texts, &["DICT_FSST"]);
    reads("all-empty", "INTEGER[]", "[]", &[]);
    reads("all-null", "INTEGER[]", "NULL", &[]);
}

#[test]
fn structs() {
    let ty = "STRUCT(a BIGINT, b DOUBLE, c VARCHAR, d INTEGER[], e BOOLEAN)";
    let plain = "{'a': i, 'b': (i % 5000) / 4, 'c': 'the text of row ' || i, 'd': [i, 2], 'e': i % 3 = 0}";
    reads("struct", ty, plain, &["BitPacking", "ALP", "DICT_FSST"]);
    let nulls = "CASE WHEN i % 11 != 0 THEN {'a': CASE WHEN i % 7 != 0 THEN i END, 'b': CASE WHEN i % 5 != 0 THEN i / 4 END, \
                 'c': CASE WHEN i % 3 != 0 THEN 'the text of row ' || i END, \
                 'd': CASE WHEN i % 13 != 0 THEN [i, NULL, 3] END, 'e': CASE WHEN i % 17 != 0 THEN i % 3 = 0 END} END";
    reads("struct-nulls", ty, nulls, &["DICT_FSST"]);
}

/// Each nested type in each of the others, with NULLs at every level.
#[test]
fn nested_types_in_one_another() {
    let list =
        "CASE WHEN (i + k) % 5 != 0 THEN [CASE WHEN (i + j) % 3 != 0 THEN i * j END FOR j IN range((i + k) % 4)] END";
    let fields = "CASE WHEN (i + k) % 5 != 0 THEN {'a': CASE WHEN (i + k) % 3 != 0 THEN i END, 'b': ['text ' || i % 700, NULL]} END";
    let pair = "CASE WHEN (i + k) % 5 != 0 THEN array_value(i, CASE WHEN (i + k) % 3 != 0 THEN k END) END";
    let of = |element: &str| format!("CASE WHEN i % 11 != 0 THEN [{element} FOR k IN range(i % 4)] END");
    let two = |element: &str| {
        let places = ["1", "2"].map(|place| {
            element
                .replace("+ k", &format!("+ {place}"))
                .replace("THEN k", "THEN i")
        });
        format!(
            "CASE WHEN i % 11 != 0 THEN array_value({}, {}) END",
            places[0], places[1]
        )
    };
    reads("list-list", "BIGINT[][]", &of(list), &[]);
    reads("list-struct", "STRUCT(a BIGINT, b VARCHAR[])[]", &of(fields), &[]);
    reads("list-array", "BIGINT[2][]", &of(pair), &[]);
    reads("array-list", "BIGINT[][2]", &two(list), &[]);
    reads("array-struct", "STRUCT(a BIGINT, b VARCHAR[])[2]", &two(fields), &[]);
}

#[test]
fn arrays_in_structs_and_arrays_of_texts() {
    let texts = "CASE WHEN i % 11 != 0 THEN array_value('the text of row ' || i, CASE WHEN i % 7 != 0 THEN 'text ' || i % 9 END) END";
    reads("array-texts", "VARCHAR[2]", texts, &["DICT_FSST"]);
    let fields = format!("CASE WHEN i % 13 != 0 THEN {{'a': {texts}, 'b': {{'c': [{{'d': i}}, NULL]}}}} END");
    let ty = "STRUCT(a VARCHAR[2], b STRUCT(c STRUCT(d BIGINT)[]))";
    reads("struct-nested", ty, &fields, &["DICT_FSST"]);
}

#[test]
fn maps_and_unions() {
    let map = "CASE WHEN i % 11 != 0 THEN MAP {'key ' || i % 90: i, 'other': NULL} WHEN i % 2 = 0 THEN MAP {} END";
    reads("map", "MAP(VARCHAR, BIGINT)", map, &[]);
    let union = "CASE WHEN i % 11 = 0 THEN NULL WHEN i % 3 = 0 THEN union_value(n := i)::UNION(n BIGINT, s VARCHAR) \
                 ELSE union_value(s := 'the text of row ' || i)::UNION(n BIGINT, s VARCHAR) END";
    reads("union", "UNION(n BIGINT, s VARCHAR)", union, &[]);
}

/// Rows that change after they were stored, in memory beside the file and once they are written; and a column of lists
/// added later.
#[test]
fn changed_tables() {
    let ty = "STRUCT(a BIGINT, b VARCHAR[])";
    let value = |i: &str| {
        format!("CASE WHEN {i} % 11 != 0 THEN {{'a': {i}, 'b': ['the text of row ' || {i}, NULL, 'x'][:{i} % 4]}} END")
    };
    for version in ["v1.0.0", "v2.0.0"] {
        let directory = directory(&format!("changed-{version}"));
        let attach = format!(
            "ATTACH '{}' AS f (STORAGE_VERSION '{version}')",
            directory.join("t.db").display()
        );
        let create = |table: &str| {
            format!(
                "CREATE TABLE {table} AS SELECT i, ({})::{ty} AS v FROM range({ROWS}) r(i)",
                value("i")
            )
        };
        let mut file = Database::open_in_memory().unwrap().connect().unwrap();
        for sql in [&attach, &create("f.t"), "DETACH f", &attach, "USE f"] {
            file.query(sql).unwrap();
        }
        let mut memory = Database::open_in_memory().unwrap().connect().unwrap();
        memory.query(&create("t")).unwrap();
        for change in [
            format!(
                "INSERT INTO t SELECT i, {} FROM range({ROWS}, {ROWS} + 900) r(i)",
                value("i")
            ),
            "UPDATE t SET i = i + 1000000 WHERE i % 1000 = 0 AND i > 100000".to_string(),
            "UPDATE t SET v = {'a': 1, 'b': ['new', NULL]} WHERE i % 3000 = 1".to_string(),
            "UPDATE t SET v = NULL WHERE i % 5000 = 2".to_string(),
            "DELETE FROM t WHERE i % 2048 = 1 OR i BETWEEN 122875 AND 122885".to_string(),
        ] {
            file.query(&change).unwrap();
            memory.query(&change).unwrap();
            same(&mut file, &mut memory, &format!("{version}: {change}"));
        }
        file.query("CHECKPOINT f").unwrap();
        same(&mut file, &mut memory, &format!("{version}, written again"));
        for change in [
            "ALTER TABLE t ADD COLUMN w INTEGER[] DEFAULT [1, NULL, 3]",
            "UPDATE t SET w = [i] WHERE i % 700 = 3",
        ] {
            file.query(change).unwrap();
            memory.query(change).unwrap();
        }
        for state in ["added", "written"] {
            for filter in FILTERS {
                let sql = format!("SELECT (count(w), sum(len(w)), bit_xor(hash(i, w::VARCHAR))) FROM t WHERE {filter}");
                assert_eq!(
                    one(&mut file, &sql),
                    one(&mut memory, &sql),
                    "{version}, {state}: {sql}"
                );
            }
            file.query("CHECKPOINT f").unwrap();
        }
        drop((file, memory));
        std::fs::remove_dir_all(&directory).ok();
    }
}

/// Threads that share row groups, small ones and one large one, read each row once.
#[test]
fn threads_read_each_row_once() {
    let directory = directory("threads");
    let value =
        "CASE WHEN i % 11 != 0 THEN [{'a': i, 'b': 'text ' || i % 900}, NULL, {'a': NULL, 'b': 'x'}][:i % 4] END";
    for (group, rows) in [(2048, 50_001), (122_880, 122_880), (122_880, 121_111)] {
        let path = directory.join(format!("{group}-{rows}.db"));
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        for statement in [
            format!("ATTACH '{}' AS f (ROW_GROUP_SIZE {group})", path.display()),
            format!("CREATE TABLE f.t AS SELECT i, {value} AS v FROM range({rows}) r(i)"),
            "DETACH f".to_string(),
            format!("ATTACH '{}' AS f (READ_ONLY)", path.display()),
            "SET threads = 16".to_string(),
        ] {
            connection.query(&statement).unwrap();
        }
        for filter in ["true", "i % 1000 = 0", "i % 10 = 3", "i % 2048 > 2040"] {
            let sql = format!(
                "SELECT count(*) FROM (SELECT i, v, count(*) AS times FROM f.t WHERE {filter} GROUP BY ALL) x
                 FULL JOIN (SELECT i, {value} AS v FROM range({rows}) r(i) WHERE {filter}) y USING (i)
                 WHERE times IS DISTINCT FROM 1 OR x.v IS DISTINCT FROM y.v OR y.i IS NULL"
            );
            for _ in 0..3 {
                assert_eq!(one(&mut connection, &sql), "0", "groups of {group}, {rows} rows: {sql}");
            }
        }
    }
    std::fs::remove_dir_all(&directory).ok();
}
