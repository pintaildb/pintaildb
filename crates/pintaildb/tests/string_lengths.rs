//! `length`, `strlen` and `octet_length` of strings, read as they lie in their vectors: of NULLs, ASCII and
//! characters of more than one byte, inlined and longer strings, of a table (whose strings of few values come with
//! their dictionary), of a constant, of a BLOB, and of a Parquet file the scan reads the byte lengths of.

use pintaildb::{Connection, Database};

fn rows(connection: &mut Connection, sql: &str) -> Vec<Vec<String>> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| {
                    let value = result.value(column, row);
                    if value.is_null() {
                        "NULL".into()
                    } else {
                        value.try_to_string().unwrap()
                    }
                })
                .collect()
        })
        .collect()
}

fn one(connection: &mut Connection, sql: &str) -> Vec<String> {
    rows(connection, sql).remove(0)
}

const STRINGS: [&str; 6] = [
    "",
    "abc",
    "погода в москве",
    "a long string of only ASCII",
    "ü",
    "日本語のテキスト",
];

#[test]
fn lengths_of_strings_count_characters_and_bytes() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let list = STRINGS.iter().map(|s| format!("'{s}'")).collect::<Vec<_>>().join(", ");
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE [{list}][i % 6 + 1] END AS s \
             FROM range(100000) r(i)"
        ))
        .unwrap();
    // the sums the strings give, a seventh of the rows NULL
    let (mut characters, mut bytes, mut nulls) = (0usize, 0usize, 0usize);
    for i in 0..100_000usize {
        if i % 7 == 0 {
            nulls += 1;
            continue;
        }
        let string = STRINGS[i % 6];
        characters += string.chars().count();
        bytes += string.len();
    }
    let expected = vec![
        characters.to_string(),
        bytes.to_string(),
        bytes.to_string(),
        nulls.to_string(),
    ];
    let sql = "SELECT sum(length(s)), sum(strlen(s)), sum(octet_length(encode(s))), \
               count(*) FILTER (WHERE length(s) IS NULL) FROM t";
    assert_eq!(one(&mut connection, sql), expected);
    // each row's own, through a filter that keeps some
    for (i, string) in STRINGS.iter().enumerate().skip(1) {
        let sql = format!("SELECT DISTINCT length(s), strlen(s) FROM t WHERE i % 7 <> 0 AND i % 6 = {i}");
        assert_eq!(
            rows(&mut connection, &sql),
            vec![vec![string.chars().count().to_string(), string.len().to_string()]],
            "{string}"
        );
    }
    // a constant, and NULL
    assert_eq!(
        one(
            &mut connection,
            "SELECT length('日本語'), strlen('日本語'), length(NULL::VARCHAR)"
        ),
        vec!["3", "9", "NULL"]
    );

    // a Parquet file whose byte lengths the scan reads in place of the strings
    let dir = std::env::temp_dir().join(format!("pintaildb-string-lengths-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("t.parquet");
    let path = path.to_str().unwrap();
    connection
        .query(&format!("COPY t TO '{path}' (FORMAT parquet)"))
        .unwrap();
    let sql = format!("SELECT sum(strlen(s)), count(*) FILTER (WHERE strlen(s) IS NULL) FROM read_parquet('{path}')");
    assert_eq!(one(&mut connection, &sql), vec![bytes.to_string(), nulls.to_string()]);
    let sql = format!("SELECT sum(length(s)) FROM read_parquet('{path}')");
    assert_eq!(one(&mut connection, &sql), vec![characters.to_string()]);
    // a column of PLAIN pages (each string its own), and of a dictionary, read as lengths beside a filter on another
    // column, and BLOBs
    let plain = dir.join("plain.parquet");
    let plain = plain.to_str().unwrap();
    connection
        .query(&format!(
            "COPY (SELECT i, CASE WHEN i % 7 = 0 THEN NULL ELSE s || i::VARCHAR END AS s, \
                          CASE WHEN i % 5 = 0 THEN NULL ELSE encode(s || i::VARCHAR) END AS b FROM t) \
             TO '{plain}' (FORMAT parquet)"
        ))
        .unwrap();
    let encodings = format!("SELECT DISTINCT encodings FROM parquet_metadata('{plain}') WHERE path_in_schema = 's'");
    assert_eq!(rows(&mut connection, &encodings), vec![vec!["PLAIN".to_string()]]);
    for (file, column) in [(plain, "s || i::VARCHAR"), (path, "s")] {
        for filter in ["true", "i % 3 = 0", "i BETWEEN 1000 AND 5000"] {
            let read = format!(
                "SELECT sum(strlen(s)), count(*) FILTER (WHERE strlen(s) IS NULL) FROM read_parquet('{file}') \
                 WHERE {filter}"
            );
            let expected =
                format!("SELECT sum(strlen({column})), count(*) FILTER (WHERE s IS NULL) FROM t WHERE {filter}");
            assert_eq!(
                rows(&mut connection, &read),
                rows(&mut connection, &expected),
                "{file} {filter}"
            );
        }
    }
    let read = format!("SELECT sum(octet_length(b)), count(b) FROM read_parquet('{plain}')");
    let expected = "SELECT sum(strlen(s || i::VARCHAR)), count(*) FROM t WHERE s IS NOT NULL AND i % 5 <> 0";
    assert_eq!(rows(&mut connection, &read), rows(&mut connection, expected));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// `sum(length(s))`, through each name of the function, and the lengths one by one.
fn lengths(connection: &mut Connection) -> Vec<String> {
    let sql = "SELECT sum(length(s)), sum(len(s)), sum(char_length(s)), sum(character_length(s)), \
               count(*) FILTER (WHERE length(s) IS NULL), max(length(s)) FROM t";
    one(connection, sql)
}

fn expected(strings: &[Option<&str>]) -> Vec<String> {
    let characters = || strings.iter().flatten().map(|s| s.chars().count());
    let sum = characters().sum::<usize>().to_string();
    let nulls = strings.iter().filter(|s| s.is_none()).count().to_string();
    let longest = characters().max().unwrap().to_string();
    vec![sum.clone(), sum.clone(), sum.clone(), sum, nulls, longest]
}

const ASCII: [Option<&str>; 4] = [
    Some(""),
    Some("short"),
    None,
    Some("an ASCII string that is not inlined"),
];
const UNICODE: &str = "日本語のテキスト, not inlined";

/// `length` of a column whose statistics say it is ASCII gives the bytes in the strings' headers. Characters beyond
/// ASCII that come after the statistics were gathered, in any way, are still counted as characters.
#[test]
fn lengths_of_an_ascii_column_that_gets_unicode() {
    let mut with_unicode = ASCII.to_vec();
    with_unicode.push(Some(UNICODE));
    let file = std::env::temp_dir().join(format!("pintaildb-ascii-lengths-{}.db", std::process::id()));
    for path in [None, Some(&file)] {
        let database = match path {
            None => Database::open_in_memory().unwrap(),
            Some(path) => {
                std::fs::remove_file(path).ok();
                Database::open(path, false).unwrap()
            }
        };
        let mut connection = database.connect().unwrap();
        let mut other = database.connect().unwrap();
        let fill = format!(
            "CREATE OR REPLACE TABLE t AS SELECT i, s FROM (VALUES (1, ''), (2, 'short'), (3, NULL), (4, '{}')) v(i, s)",
            ASCII[3].unwrap()
        );
        let insert = format!("INSERT INTO t VALUES (5, '{UNICODE}')");
        // what adds the unicode, and whether a checkpoint comes before it
        for checkpoint in [false, true] {
            connection.query(&fill).unwrap();
            if checkpoint {
                connection.query("CHECKPOINT").unwrap();
            }
            let prepared = connection
                .prepare("SELECT sum(length(s)) FROM t WHERE length(s) > 0")
                .unwrap();
            let run = |connection: &mut Connection| {
                let result = connection.execute(&prepared, &[]).unwrap();
                result.value(0, 0).try_to_string().unwrap()
            };
            assert_eq!(lengths(&mut connection), expected(&ASCII));
            assert_eq!(run(&mut connection), expected(&ASCII)[0]);

            // rolled back: only the transaction that wrote it sees it
            connection.query("BEGIN").unwrap();
            connection.query(&insert).unwrap();
            assert_eq!(lengths(&mut connection), expected(&with_unicode));
            assert_eq!(run(&mut connection), expected(&with_unicode)[0]);
            assert_eq!(lengths(&mut other), expected(&ASCII));
            connection.query("ROLLBACK").unwrap();
            assert_eq!(lengths(&mut connection), expected(&ASCII));

            // committed, beside a transaction that began before
            other.query("BEGIN").unwrap();
            assert_eq!(lengths(&mut other), expected(&ASCII));
            connection.query(&insert).unwrap();
            assert_eq!(lengths(&mut connection), expected(&with_unicode));
            assert_eq!(run(&mut connection), expected(&with_unicode)[0]);
            assert_eq!(lengths(&mut other), expected(&ASCII));
            other.query("COMMIT").unwrap();
            assert_eq!(lengths(&mut other), expected(&with_unicode));

            // gone again, for all but a transaction that began before
            other.query("BEGIN").unwrap();
            assert_eq!(lengths(&mut other), expected(&with_unicode));
            connection.query("DELETE FROM t WHERE i = 5").unwrap();
            if checkpoint {
                // (a file can't be checkpointed while the other transaction reads)
                connection.query("CHECKPOINT").ok();
            }
            assert_eq!(lengths(&mut connection), expected(&ASCII));
            assert_eq!(lengths(&mut other), expected(&with_unicode));
            other.query("COMMIT").unwrap();
            assert_eq!(lengths(&mut other), expected(&ASCII));

            // an update, whose RETURNING reads the new values
            connection.query(&fill).unwrap();
            assert_eq!(lengths(&mut connection), expected(&ASCII));
            let update = format!("UPDATE t SET s = '{UNICODE}' WHERE i = 2 RETURNING length(s)");
            assert_eq!(one(&mut connection, &update), vec![UNICODE.chars().count().to_string()]);
            let mut updated = ASCII;
            updated[1] = Some(UNICODE);
            assert_eq!(lengths(&mut connection), expected(&updated));
            let insert = format!("INSERT INTO t VALUES (6, '{UNICODE}') RETURNING length(s)");
            assert_eq!(one(&mut connection, &insert), vec![UNICODE.chars().count().to_string()]);
        }
        drop(connection);
        drop(other);
        drop(database);
        // the statistics the file keeps
        if let Some(path) = path {
            let database = Database::open(path, false).unwrap();
            let mut connection = database.connect().unwrap();
            let strings = [Some(""), Some(UNICODE), None, ASCII[3], Some(UNICODE)];
            assert_eq!(lengths(&mut connection), expected(&strings));
            connection
                .query("UPDATE t SET s = 'ASCII' WHERE s IS NOT NULL")
                .unwrap();
            assert_eq!(one(&mut connection, "SELECT sum(length(s)) FROM t"), vec!["20"]);
        }
    }
    std::fs::remove_file(&file).ok();
}

/// Strings of nested values, of joins and unions, and of expressions that make other strings of an ASCII column.
#[test]
fn lengths_of_what_is_made_of_an_ascii_column() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query("CREATE TABLE a AS SELECT i, 'value ' || i AS s, {'f': 'field ' || i} AS n FROM range(3000) r(i)")
        .unwrap();
    connection
        .query("CREATE TABLE u AS SELECT i, 'wörter ' || i AS s FROM range(3000) r(i)")
        .unwrap();
    for (sql, length) in [
        ("SELECT DISTINCT length(s) FROM a WHERE i = 7", "7"),
        ("SELECT DISTINCT length(n.f) FROM a WHERE i = 7", "7"),
        ("SELECT length(replace(s, 'value', 'é')) FROM a WHERE i = 7", "3"),
        ("SELECT length(s || 'é') FROM a WHERE i = 7", "8"),
        (
            "SELECT length(CASE WHEN i = 7 THEN 'ééé' ELSE s END) FROM a WHERE i = 7",
            "3",
        ),
        (
            "SELECT length(coalesce(nullif(s, 'value 7'), 'ééé')) FROM a WHERE i = 7",
            "3",
        ),
        (
            "SELECT max(length(s)) FROM (SELECT s FROM a UNION ALL SELECT s FROM u)",
            "11",
        ),
        (
            "SELECT length(a.s) + length(u.s) FROM a JOIN u USING (i) WHERE i = 7",
            "15",
        ),
        (
            "SELECT length(substring(u.s, 1, 3)) FROM a JOIN u USING (i) WHERE i = 7",
            "3",
        ),
        (
            "WITH RECURSIVE r(s, n) AS (SELECT s, 0 FROM a WHERE i = 7 UNION ALL SELECT s || 'é', n + 1 FROM r \
             WHERE n < 3) SELECT max(length(s)) FROM r",
            "10",
        ),
    ] {
        assert_eq!(one(&mut connection, sql), vec![length], "{sql}");
    }
    // a plan shows the same call, however it runs
    for table in ["a", "u"] {
        let plan = one(&mut connection, &format!("EXPLAIN SELECT length(s) FROM {table}")).join("\n");
        assert!(plan.contains("length(s)"), "{plan}");
    }
}
