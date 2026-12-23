//! A CSV or JSON file written by several threads has the bytes one thread writes, and reads as the rows it was made of.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

/// The files at `path`, or below it, by their path from there.
fn files(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let mut found = BTreeMap::new();
    let mut waiting = vec![path.to_path_buf()];
    while let Some(next) = waiting.pop() {
        if next.is_dir() {
            waiting.extend(std::fs::read_dir(&next).unwrap().map(|entry| entry.unwrap().path()));
        } else {
            let name = next.strip_prefix(path).unwrap().display().to_string();
            found.insert(name, std::fs::read(&next).unwrap());
        }
    }
    found
}

fn directory(name: &str) -> PathBuf {
    let directory = std::env::temp_dir().join(format!("pintail-csv-threads-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&directory);
    std::fs::create_dir_all(&directory).unwrap();
    directory
}

/// Writes `query` with `options` on 1 and on several threads: the files, the same each time.
fn written(connection: &mut Connection, directory: &Path, query: &str, options: &str) -> BTreeMap<String, Vec<u8>> {
    let mut expected: Option<BTreeMap<String, Vec<u8>>> = None;
    for threads in [1, 3, 8] {
        run(connection, &format!("SET threads = {threads}"));
        let path = directory.join(format!("out{threads}"));
        run(
            connection,
            &format!("COPY ({query}) TO '{}' (FORMAT {options})", path.display()),
        );
        let written = files(&path);
        match &expected {
            None => expected = Some(written),
            Some(expected) => assert!(*expected == written, "{query}, {options}: {threads} threads"),
        }
        if path.is_dir() {
            std::fs::remove_dir_all(&path).unwrap();
        } else {
            std::fs::remove_file(&path).unwrap();
        }
    }
    expected.unwrap()
}

#[test]
fn files_are_the_same_on_any_number_of_threads() {
    let directory = directory("same");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // rows of several morsels
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT i, i / 8 AS d, (i / 100)::DECIMAL(12, 2) AS p, i % 3 = 0 AS b, \
         CASE WHEN i % 5 = 0 THEN NULL WHEN i % 7 = 0 THEN 'a, \"b\"' ELSE 'text ' || i END AS s, \
         DATE '2020-01-01' + (i % 900)::INTEGER AS day, 'p' || (i % 4) AS part FROM range(260000) r(i)",
    );
    run(&mut connection, "SET partitioned_write_flush_threshold = 20000");
    for (query, options) in [
        ("FROM t", "csv"),
        ("FROM t", "csv, COMPRESSION gzip"),
        ("FROM t WHERE hash(i) % 100 = 0 OR i > 250000", "csv"),
        // a source of one thread
        ("FROM t ORDER BY hash(i)", "csv"),
        ("FROM t LIMIT 100000", "csv"),
        ("FROM t", "csv, FILE_SIZE_BYTES 1000000"),
        ("FROM t", "csv, PARTITION_BY (part)"),
        ("FROM t", "csv, PARTITION_BY (part), FILE_SIZE_BYTES 500000"),
        ("FROM t", "csv, PARTITION_BY (part), ORDER_BY (s, i)"),
        ("FROM t WHERE i % 10 = 0", "json"),
        ("FROM t WHERE i % 10 = 0", "json, ARRAY true"),
        ("FROM t WHERE i % 10 = 0", "json, ARRAY true, PARTITION_BY (part)"),
    ] {
        let files = written(&mut connection, &directory, query, options);
        assert_eq!(
            files.len() > 1,
            options.contains("PARTITION") || options.contains("FILE_SIZE"),
            "{options}"
        );
    }
    // and they hold the rows, in order
    let path = directory.join("t.csv");
    run(&mut connection, &format!("COPY t TO '{}'", path.display()));
    let read = format!(
        "read_csv('{}', types = {{'p': 'DECIMAL(12, 2)'}}, nullstr = '')",
        path.display()
    );
    for (from, without) in [("t", read.as_str()), (read.as_str(), "t")] {
        let sql = format!("SELECT count(*) FROM (FROM {from} EXCEPT ALL FROM {without})");
        assert_eq!(text(&mut connection, &sql), "0");
    }
    let lines = std::fs::read_to_string(&path).unwrap();
    for (i, line) in lines.lines().skip(1).enumerate() {
        assert_eq!(line.split(',').next(), Some(i.to_string().as_str()));
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// Numbers are quoted where their text has what separates values, or is that of a NULL.
#[test]
fn numbers_are_quoted_where_needed() {
    let directory = directory("quotes");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let query = "SELECT -1 AS a, 2.5::DOUBLE AS b, DATE '2020-01-02' AS c, NULL::INTEGER AS d, true AS e";
    for (options, expected) in [
        ("csv, HEADER false", "-1,2.5,2020-01-02,,true\n"),
        ("csv, HEADER false, DELIMITER '-'", "\"-1\"-2.5-\"2020-01-02\"--true\n"),
        ("csv, HEADER false, NULLSTR 'true'", "-1,2.5,2020-01-02,true,\"true\"\n"),
        ("csv, HEADER false, FORCE_QUOTE (a, d)", "\"-1\",2.5,2020-01-02,,true\n"),
    ] {
        let files = written(&mut connection, &directory, query, options);
        let text = String::from_utf8(files[""].clone()).unwrap();
        assert_eq!(text, expected, "{options}");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// An error in the rows, or of the file, ends the copy on any number of threads.
#[test]
fn errors_end_the_copy() {
    let directory = directory("errors");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT i, 'x' || i AS s FROM range(500000) r(i)",
    );
    for threads in [1, 8] {
        run(&mut connection, &format!("SET threads = {threads}"));
        let path = directory.join("out.csv");
        let sql = format!(
            "COPY (SELECT i, CASE WHEN i = 400000 THEN error('bad row') ELSE s END FROM t) TO '{}'",
            path.display()
        );
        let error = connection.query(&sql).expect_err("a bad row").to_string();
        assert!(error.contains("bad row"), "{error}");
        let sql = format!("COPY t TO '{}/none/out.csv'", directory.display());
        let error = connection.query(&sql).expect_err("no such directory").to_string();
        assert!(error.contains("Cannot open file"), "{error}");
    }
    std::fs::remove_dir_all(&directory).unwrap();
}

/// A column of each type has the texts of the cast to VARCHAR, or of strftime where the COPY has a format for the type,
/// quoted where they need it: with NULLs, of some of the rows, and of partitions.
#[test]
fn files_have_the_texts_of_the_values() {
    const MOMENT: &str = "TIMESTAMP '1999-12-28 23:58:59' + to_seconds(i * 86399) + to_microseconds(i % 4 * 250)";
    // columns that a format of dates or of timestamps is for, and others
    let days = [
        "DATE '1999-12-28' + i::INTEGER",
        "CASE i % 50 WHEN 0 THEN DATE 'infinity' WHEN 1 THEN DATE '-infinity' ELSE DATE '2020-02-28' END",
    ];
    let moments = [
        MOMENT.to_string(),
        "CASE i % 50 WHEN 0 THEN TIMESTAMP 'infinity' WHEN 1 THEN TIMESTAMP '-infinity' ELSE '2020-01-02 03:04:05' END"
            .to_string(),
        format!("({MOMENT})::TIMESTAMPTZ"),
        "CASE i % 50 WHEN 0 THEN TIMESTAMPTZ 'infinity' ELSE TIMESTAMPTZ '2020-06-30 23:59:50+02' END".to_string(),
        format!("({MOMENT})::TIMESTAMP_NS"),
    ];
    let others = [
        format!("({MOMENT})::TIMESTAMP_S"),
        format!("({MOMENT})::TIMESTAMP_MS"),
        format!("({MOMENT})::TIME"),
        format!("({MOMENT})::TIMESTAMPTZ::TIMETZ"),
    ];
    let others = others.iter().map(String::as_str).chain([
        "i % 2 = 0",
        "(i % 200 - 100)::SMALLINT",
        "i * 1000003 - 5000",
        "(i - 9)::HUGEINT * 10000000000000000000",
        "((i - 50) / 4)::DECIMAL(20, 3)",
        "sqrt(i) - 3",
        "(sqrt(i) - 3)::FLOAT",
        "to_months(i::INTEGER % 30 - 15) + to_days(i::INTEGER % 3) - to_microseconds(i * 77777)",
        "md5(i::VARCHAR)::UUID",
        "('b' || (i % 128) || '\\x00\\xFF\"')::BLOB",
        "(i % 9)::INTEGER::BIT",
        "(['a,b', 'sad', '#ok'])[1 + i % 3]::ENUM ('a,b', 'sad', '#ok')",
        "(['', 'plain', 'a, b', 'say \"hi\"', 'two' || chr(10) || 'lines', 'NULL', '#1', 'é', chr(13), 'a\\b'])[1 + i % 10]",
        "[i, NULL, -i]",
        "(['it''s', NULL, '', 'x' || i, ' led', 'null', 'a, \"b\"'])[:i % 8]",
        "[DATE '2020-01-01' + i::INTEGER]",
        "[i, i + 1]::BIGINT[2]",
        "{'a': i, 'it''s': ['x,y', NULL], 'at': TIMESTAMP '2020-01-01 10:00:00', 'none': NULL}",
        "row(i, 'a b')",
        "row(i)",
        "MAP {'k' || i: i % 3 = 0, 'a,b': NULL}",
        "[{'a': [i]}, NULL, {'a': NULL}]",
        "union_value(num := i)",
        "[union_value(str := 'a, b' || i)]",
        "('{\"a\": ' || i || '}')::JSON",
        "['{\"a\": 1}'::JSON]",
        "NULL",
        "42::HUGEINT",
    ]);
    let directory = directory("texts");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let mut columns: Vec<(String, &str)> = Vec::new();
    let mut add = |prefix: &str, expression: &str, function| {
        let name = format!("{prefix}{}", columns.len());
        columns.push((name.clone(), function));
        // 11 is of no other cycle of the values
        format!(", CASE WHEN i % 11 <> 5 THEN {expression} END AS {name}")
    };
    let mut sql = "CREATE TABLE t AS SELECT i, i % 3 AS part".to_string();
    sql.extend(days.iter().map(|day| add("d", day, "day")));
    sql.extend(moments.iter().map(|moment| add("m", moment, "moment")));
    sql.extend(others.map(|other| add("o", other, "")));
    run(&mut connection, &(sql + " FROM range(5000) r(i)"));
    let mut lines = 0;
    for zone in ["UTC", "America/New_York"] {
        // (a time zone needs ICU)
        if connection.query(&format!("SET TimeZone = '{zone}'")).is_err() && zone != "UTC" {
            continue;
        }
        for (options, day, moment) in [
            ("csv", None, None),
            ("csv, NULLSTR 'NULL', FORCE_QUOTE *", None, None),
            ("csv, DELIMITER '-', QUOTE '''', ESCAPE '^'", None, None),
            // letters of intervals and UUIDs
            ("csv, DELIMITER 'd', NULLSTR 'mon'", None, None),
            ("csv, DATEFORMAT '%d/%m/%Y'", Some("%d/%m/%Y"), None),
            ("csv, TIMESTAMPFORMAT '%d/%m/%Y %H:%M'", None, Some("%d/%m/%Y %H:%M")),
            (
                "csv, DATEFORMAT '%A, %-d %B', TIMESTAMPFORMAT '\"%c\", %f %z %Z'",
                Some("%A, %-d %B"),
                Some("\"%c\", %f %z %Z"),
            ),
        ] {
            let texts: String = columns
                .iter()
                .map(|(name, kind)| {
                    let format = match *kind {
                        "day" => day,
                        "moment" => moment,
                        _ => None,
                    };
                    match format {
                        Some(format) => format!(", strftime({name}, '{format}') AS {name}"),
                        None => format!(", {name}::VARCHAR AS {name}"),
                    }
                })
                .collect();
            for (partitions, rows) in [("", ""), ("", "WHERE i % 7 = 3"), (", PARTITION_BY (part)", "")] {
                let options = format!("{options}{partitions}");
                let mut copy = |query: String| {
                    let path = directory.join("out");
                    run(
                        &mut connection,
                        &format!("COPY ({query}) TO '{}' (FORMAT {options})", path.display()),
                    );
                    let files = files(&path);
                    match path.is_dir() {
                        true => std::fs::remove_dir_all(&path).unwrap(),
                        false => std::fs::remove_file(&path).unwrap(),
                    }
                    files
                };
                let values = copy(format!("SELECT * FROM t {rows}"));
                let texts = copy(format!("SELECT i, part{texts} FROM t {rows}"));
                assert!(values.keys().eq(texts.keys()), "{options}");
                for (value, text) in values.values().zip(texts.values()) {
                    let split = |bytes: &[u8]| -> Vec<String> {
                        let text = String::from_utf8_lossy(bytes);
                        text.split('\n').map(str::to_string).collect()
                    };
                    let (value, text) = (split(value), split(text));
                    lines += value.len();
                    for (value, text) in value.iter().zip(&text) {
                        assert_eq!(value, text, "{options} {rows} in {zone}");
                    }
                    assert_eq!(value.len(), text.len(), "{options}");
                }
            }
        }
    }
    assert!(lines > 60_000, "{lines}");
    std::fs::remove_dir_all(&directory).unwrap();
}

/// What a format gives, spelled out: an infinite date or timestamp has no fields to format.
#[test]
fn formats_of_dates_and_timestamps() {
    let directory = directory("formats");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let query = "SELECT unnest([DATE '2020-01-02', NULL, 'infinity', '-infinity']) AS d, \
                 unnest([TIMESTAMP '2020-01-02 03:04:05.678', NULL, 'infinity', '-infinity']) AS t";
    let options = "csv, HEADER false, NULLSTR '-', DATEFORMAT '%d.%m.%y', TIMESTAMPFORMAT '%H:%M, %g'";
    let files = written(&mut connection, &directory, query, options);
    let text = String::from_utf8(files[""].clone()).unwrap();
    assert_eq!(
        text,
        "02.01.20,\"03:04, 678\"\n-,-\ninfinity,infinity\n-infinity,-infinity\n"
    );
    std::fs::remove_dir_all(&directory).unwrap();
}
