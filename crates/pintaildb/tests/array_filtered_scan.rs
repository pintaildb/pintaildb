//! ARRAY columns read from a database file: of the rows a filter leaves only their elements are decoded. The rows must be
//! those of the same table in memory, for each compression of the elements, with NULL arrays and NULL elements, and
//! where rows are at the borders of vectors, segments and row groups.

use pintaildb::{Connection, Database};

/// More rows than a row group has.
const ROWS: usize = 130_000;

fn one(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.try_value(0, 0).unwrap().try_to_string().unwrap()
}

/// Which rows are read: few, runs that cross vectors and the row group, most, all and none.
const FILTERS: [&str; 11] = [
    "true",
    "i % 1000 = 0",
    "i % 10 = 0",
    "i % 2 = 0",
    "i % 100 < 97",
    "i % 2048 IN (0, 1, 2046, 2047)",
    "i BETWEEN 2040 AND 2060",
    "i BETWEEN 122870 AND 122890",
    "i IN (0, 77777, 122879, 122880, 129999)",
    "i >= 129990",
    "i % 1000 = 1000",
];

/// Compares tables with an ARRAY `a` of `ty` in a file and in memory, where `array` makes the array of row `i`. `stored`
/// is how the innermost elements are stored, if they have to be stored so for the test to be of use.
fn reads_the_rows_of_memory(name: &str, ty: &str, array: &str, compression: Option<&str>, stored: Option<&str>) {
    let directory = std::env::temp_dir().join(format!("pintail-array-scan-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("arrays.db");
    let _ = std::fs::remove_file(&path);
    let create = format!("CREATE TABLE t AS SELECT i, ({array})::{ty} AS a FROM range({ROWS}) r(i)");
    {
        let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
        if let Some(compression) = compression {
            connection
                .query(&format!("SET force_compression = '{compression}'"))
                .unwrap();
        }
        connection.query(&create).unwrap();
        connection.query("CHECKPOINT").unwrap();
    }
    let file = Database::open(&path, true).unwrap();
    let mut file = file.connect().unwrap();
    if let Some(stored) = stored {
        let segments = one(
            &mut file,
            "SELECT string_agg(DISTINCT compression, ' ' ORDER BY compression) FROM pragma_storage_info('t')
             WHERE column_name = 'a' AND segment_type NOT IN ('VALIDITY', 'ARRAY')",
        );
        assert_eq!(segments, stored, "{name}");
    }
    let mut memory = Database::open_in_memory().unwrap().connect().unwrap();
    memory.query(&create).unwrap();
    for threads in [1, 4] {
        file.query(&format!("SET threads = {threads}")).unwrap();
        for filter in FILTERS {
            for what in [
                "(count(*), count(a), sum(i), bit_xor(hash(i, a::VARCHAR)))",
                "(sum(len(a)), min(a), max(a))",
                "list(a ORDER BY i)[:50]",
            ] {
                let sql = format!("SELECT {what} FROM t WHERE {filter}");
                assert_eq!(
                    one(&mut file, &sql),
                    one(&mut memory, &sql),
                    "{name}, {threads} threads: {sql}"
                );
            }
        }
        // read without a filter, and with one on the array itself
        for sql in [
            "SELECT (count(a), bit_xor(hash(i, a::VARCHAR))) FROM t",
            "SELECT (count(*), sum(i)) FROM t WHERE a IS NULL",
            "SELECT (count(*), sum(i)) FROM t WHERE a[2] IS NULL AND i % 3 = 0",
            "SELECT list(a ORDER BY i) FROM (SELECT * FROM t LIMIT 20 OFFSET 122870)",
        ] {
            assert_eq!(
                one(&mut file, sql),
                one(&mut memory, sql),
                "{name}, {threads} threads: {sql}"
            );
        }
    }
    drop((file, memory));
    std::fs::remove_dir_all(&directory).ok();
}

/// Arrays of three of `element`, an expression over the row `i` and the place `@` in the array: without NULLs, and with
/// NULL arrays and elements.
fn arrays_of(name: &str, element: &str, ty: &str, compression: Option<&str>, stored: Option<&str>) {
    let of = |element: &str| {
        let elements = ["0", "1", "2"].map(|k| element.replace('@', k)).join(", ");
        format!("array_value({elements})")
    };
    let ty = format!("{ty}[3]");
    reads_the_rows_of_memory(name, &ty, &of(element), compression, stored);
    let nulls = of(&format!("CASE WHEN (i * 3 + @) % 7 != 0 THEN {element} END"));
    let nulls = format!("CASE WHEN i % 11 != 0 THEN {nulls} END");
    reads_the_rows_of_memory(&format!("{name}-nulls"), &ty, &nulls, compression, None);
}

#[test]
fn bit_packed_elements() {
    arrays_of(
        "bitpacked",
        "(i * 3 + @) * 7919 % 100003",
        "INTEGER",
        None,
        Some("BitPacking"),
    );
}

/// Bit-packed as differences, of which those before a value are needed for it.
#[test]
fn elements_packed_as_differences() {
    let steady = "i * 3 + @";
    arrays_of("steady", steady, "BIGINT", Some("bitpacking"), Some("BitPacking"));
    let uneven = "(i * 3 + @) * 1000 + (i * 3 + @) * 7919 % 13";
    arrays_of("uneven", uneven, "BIGINT", Some("bitpacking"), Some("BitPacking"));
}

#[test]
fn uncompressed_elements() {
    let element = "(i * 3 + @) * 7919 % 100003";
    arrays_of(
        "uncompressed",
        element,
        "BIGINT",
        Some("uncompressed"),
        Some("Uncompressed"),
    );
}

#[test]
fn run_length_elements() {
    arrays_of("rle", "(i * 3 + @) // 5000", "INTEGER", Some("rle"), Some("RLE"));
}

#[test]
fn constant_elements() {
    arrays_of("constant", "42", "INTEGER", None, Some("Constant"));
}

#[test]
fn alp_elements() {
    arrays_of("alp", "((i * 3 + @) % 5000) / 4", "DOUBLE", Some("alp"), Some("ALP"));
}

#[test]
fn alprd_elements() {
    arrays_of("alprd", "sqrt(i * 3 + @ + 0.5)", "DOUBLE", Some("alprd"), Some("ALPRD"));
    arrays_of(
        "alprd-float",
        "sqrt(i * 3 + @ + 0.5)",
        "FLOAT",
        Some("alprd"),
        Some("ALPRD"),
    );
}

/// Of an ARRAY of ARRAYs each may be NULL, and so may the elements of the inner ones.
#[test]
fn elements_that_are_arrays() {
    let inner = |place: usize| {
        format!(
            "CASE WHEN (i + {place}) % 5 != 0 THEN array_value(i * 2 + {place}, \
             CASE WHEN i % 3 != 0 THEN i END, -i) END"
        )
    };
    let nulls = format!("CASE WHEN i % 11 != 0 THEN array_value({}, {}) END", inner(0), inner(1));
    reads_the_rows_of_memory("nested-nulls", "BIGINT[3][2]", &nulls, None, None);
    let plain = "array_value(array_value(i, i + 1), array_value(i * 2, 0), array_value(i % 10, -i))";
    reads_the_rows_of_memory("nested", "BIGINT[2][3]", plain, None, Some("BitPacking"));
}

/// Elements that are still decoded with their whole column.
#[test]
fn elements_that_are_no_numbers() {
    arrays_of("texts", "'text ' || (i + @) % 500", "VARCHAR", None, None);
    arrays_of("lists", "[i, NULL, @]", "BIGINT[]", None, None);
}

/// The arrays of [`changed_tables_and_older_files`]: with NULL arrays and elements.
const WITH_NULLS: &str = "CASE WHEN i % 11 != 0 THEN array_value(i / 4, CASE WHEN i % 7 != 0 THEN i / 2 END, -i) END";

/// Files of older storage formats, and rows that change after they were stored: deleted, updated and added ones, in
/// memory beside the file, and once they are written.
#[test]
fn changed_tables_and_older_files() {
    let directory = std::env::temp_dir().join(format!("pintail-array-scan-changed-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let mut memory = Database::open_in_memory().unwrap().connect().unwrap();
    for version in ["v1.0.0", "v1.4.0", "v2.0.0"] {
        let path = directory.join(format!("{version}.db"));
        let _ = std::fs::remove_file(&path);
        let create = |table: &str| {
            format!(
                "CREATE OR REPLACE TABLE {table} AS SELECT i, ({WITH_NULLS})::DOUBLE[3] AS a FROM range({ROWS}) r(i)"
            )
        };
        let attach = format!("ATTACH '{}' AS f (STORAGE_VERSION '{version}')", path.display());
        {
            let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
            connection.query(&attach).unwrap();
            connection.query(&create("f.t")).unwrap();
            connection.query("CHECKPOINT f").unwrap();
        }
        memory.query(&create("t")).unwrap();
        // opened again, so that the rows come from the file
        let mut file = Database::open_in_memory().unwrap().connect().unwrap();
        file.query(&attach).unwrap();
        file.query("USE f").unwrap();
        let compare = |file: &mut Connection, memory: &mut Connection, state: &str| {
            for threads in [1, 4] {
                file.query(&format!("SET threads = {threads}")).unwrap();
                for filter in FILTERS {
                    let sql = format!(
                        "SELECT (count(*), count(a), sum(i), bit_xor(hash(i, a::VARCHAR))) FROM t WHERE {filter}"
                    );
                    assert_eq!(
                        one(file, &sql),
                        one(memory, &sql),
                        "{version}, {state}, {threads} threads: {sql}"
                    );
                }
            }
        };
        compare(&mut file, &mut memory, "as stored");
        for change in [
            // of another column, then of the arrays
            "UPDATE t SET i = i + 1000000 WHERE i % 1000 = 0 AND i > 100000",
            "UPDATE t SET a = array_value(1, NULL, i) WHERE i % 3000 = 0",
            "UPDATE t SET a = NULL WHERE i % 5000 = 1",
            "DELETE FROM t WHERE i % 2048 = 1 OR i BETWEEN 122875 AND 122885",
            "INSERT INTO t SELECT i, array_value(i, i, NULL) FROM range(200000, 203000) r(i)",
        ] {
            file.query(change).unwrap();
            memory.query(change).unwrap();
            compare(&mut file, &mut memory, change);
        }
        file.query("CHECKPOINT f").unwrap();
        compare(&mut file, &mut memory, "written again");
    }
    drop(memory);
    std::fs::remove_dir_all(&directory).ok();
}

/// Threads that share row groups, small ones and one large one, read each row once.
#[test]
fn threads_read_each_row_once() {
    let directory = std::env::temp_dir().join(format!("pintail-array-scan-threads-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    // (row group size, rows): the last groups end within a vector
    for (group, rows) in [(2048, 50_001), (6144, 100_003), (122_880, 122_880), (122_880, 121_111)] {
        let path = directory.join(format!("{group}-{rows}.db"));
        let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
        for statement in [
            format!("ATTACH '{}' AS f (ROW_GROUP_SIZE {group})", path.display()),
            format!("CREATE TABLE f.t AS SELECT i, ({WITH_NULLS})::DOUBLE[3] AS a FROM range({rows}) r(i)"),
            "DETACH f".to_string(),
            format!("ATTACH '{}' AS f (READ_ONLY)", path.display()),
            "SET threads = 8".to_string(),
        ] {
            connection.query(&statement).unwrap();
        }
        for filter in ["true", "i % 1000 = 0", "i % 10 = 3", "i % 2 = 0", "i % 2048 > 2040"] {
            // each row on its own, beside the array it was made of
            let sql = format!(
                "SELECT count(*) FROM (SELECT i, a, count(*) AS times FROM f.t WHERE {filter} GROUP BY ALL) x
                 FULL JOIN (SELECT i, ({WITH_NULLS})::DOUBLE[3] AS a FROM range({rows}) r(i) WHERE {filter}) y USING (i)
                 WHERE times IS DISTINCT FROM 1 OR x.a IS DISTINCT FROM y.a OR y.i IS NULL"
            );
            for _ in 0..5 {
                assert_eq!(one(&mut connection, &sql), "0", "groups of {group}, {rows} rows: {sql}");
            }
        }
    }
    std::fs::remove_dir_all(&directory).ok();
}
