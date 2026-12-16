//! What is known of a table's columns takes in the rows `CREATE TABLE AS` and `INSERT` append as they are written,
//! from their typed values, and it is what a query that read the rows would find. Each table here has a twin with
//! one more column, of a collated VARCHAR, whose statistics are found only when a query asks for them: the two have
//! to agree on every other column, after every kind of write.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
}

/// Columns of most types, from `i`, with NULLs, ties of -0.0 and 0.0, NaNs, strings that share their first bytes,
/// and nested values.
const COLUMNS: [(&str, &str); 24] = [
    ("i", "i"),
    (
        "small",
        "CASE WHEN i % 7 = 0 THEN NULL ELSE (i % 1000 - 500)::SMALLINT END",
    ),
    ("huge", "i::HUGEINT * i * 99999999"),
    ("tiny", "(abs(i) % 250)::UTINYINT"),
    (
        "d",
        "CASE WHEN i % 11 = 0 THEN -0.0::DOUBLE WHEN i % 13 = 0 THEN 0.0::DOUBLE WHEN i % 997 = 0 THEN 'NaN'::DOUBLE \
         ELSE i / 7.0 - 100 END",
    ),
    ("f", "CASE WHEN i % 5 = 0 THEN -0.0::FLOAT ELSE (i % 100)::FLOAT END"),
    ("zero", "CASE WHEN i % 2 = 0 THEN 0.0::DOUBLE ELSE -0.0::DOUBLE END"),
    ("dec", "(i % 100000 / 100.0)::DECIMAL(9, 2)"),
    ("wide", "(i / 10000.0)::DECIMAL(38, 4)"),
    ("b", "i % 3 = 0"),
    ("day", "DATE '2000-01-01' + (i % 9000)::INTEGER"),
    ("ts", "TIMESTAMP '2020-01-01' + to_seconds(i)"),
    ("tz", "TIMESTAMPTZ '2020-01-01 00:00:00+00' + to_seconds(i * 7)"),
    ("tm", "TIME '00:00:00' + to_seconds(i % 86400)"),
    ("iv", "to_days((i % 40)::INTEGER)"),
    ("id", "md5(i::VARCHAR)::UUID"),
    ("code", "'ORD-' || lpad((i * 7919 % 1000003)::VARCHAR, 10, '0')"),
    ("short", "CASE WHEN i % 4 = 0 THEN NULL ELSE 'k' || (i % 97) END"),
    (
        "text",
        "CASE WHEN i % 9 = 0 THEN 'é' || i ELSE repeat('x', (i % 30)::INTEGER) || i END",
    ),
    ("bytes", "(i % 5000)::VARCHAR::BLOB"),
    (
        "list",
        "CASE WHEN i % 6 = 0 THEN NULL ELSE [i % 10, NULL, -(i % 3)] END",
    ),
    (
        "st",
        "{'a': i % 17, 'b': CASE WHEN i % 3 = 0 THEN NULL ELSE 'v' || (i % 50) END}",
    ),
    ("arr", "[i, i * 2, -i]::BIGINT[3]"),
    ("m", "MAP {'k' || (coalesce(i, 0) % 4): i % 9}"),
];

/// The columns of the rows of `source`, which has a column `i`.
fn select(source: &str, twin: bool) -> String {
    let columns: Vec<String> = COLUMNS
        .iter()
        .map(|(name, expression)| format!("{expression} AS {name}"))
        .collect();
    let twin = if twin { ", 'z' COLLATE NOCASE AS zz" } else { "" };
    format!("SELECT {}{twin} FROM ({source})", columns.join(", "))
}

/// What `stats` gives of `column` of `table`; for a type whose `stats` isn't there yet, the error.
fn stats(connection: &mut Connection, table: &str, column: &str) -> String {
    let sql = format!("SELECT stats({column}) FROM {table} LIMIT 1");
    match connection.query(&sql) {
        Ok(result) => result
            .collection
            .get_value(0, 0)
            .unwrap()
            .try_to_string()
            .unwrap_or_default(),
        Err(error) if error.to_string().contains("not yet ported") => error.to_string(),
        Err(error) => panic!("{sql}: {error}"),
    }
}

/// The twin `u` of `t` gives each column the same statistics.
fn check(connection: &mut Connection, step: &str) {
    for (name, _) in COLUMNS {
        assert_eq!(
            stats(connection, "t", name),
            stats(connection, "u", name),
            "{step}: {name}"
        );
    }
}

#[test]
fn appended_rows_give_the_statistics_a_query_would_find() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(&mut connection, "SET threads = 8");
    for (table, twin) in [("t", false), ("u", true)] {
        let rows = select("SELECT i FROM range(300000) r(i)", twin);
        run(&mut connection, &format!("CREATE TABLE {table} AS {rows}"));
    }
    check(&mut connection, "created");
    let steps = [
        ("inserted", "SELECT i + 1000000 AS i FROM range(250000) r(i)", None),
        ("inserted below", "SELECT -i - 7 AS i FROM range(5000) r(i)", None),
        ("inserted NULLs", "SELECT NULL::BIGINT AS i FROM range(3) r(i)", None),
        ("inserted nothing", "SELECT i FROM range(0) r(i)", None),
        (
            "inserted after a delete",
            "SELECT i + 5000000 AS i FROM range(3000) r(i)",
            Some("DELETE FROM {table} WHERE i % 10 = 3"),
        ),
        (
            "inserted after an update",
            "SELECT i + 7000000 AS i FROM range(3000) r(i)",
            Some("UPDATE {table} SET small = 9999 WHERE i = 17"),
        ),
    ];
    for (step, source, before) in steps {
        for (table, twin) in [("t", false), ("u", true)] {
            if let Some(before) = before {
                run(&mut connection, &before.replace("{table}", table));
            }
            run(
                &mut connection,
                &format!("INSERT INTO {table} {}", select(source, twin)),
            );
        }
        check(&mut connection, step);
    }
}

#[test]
fn a_table_created_empty_takes_in_its_first_rows() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(&mut connection, "SET threads = 8");
    for (table, twin) in [("t", false), ("u", true)] {
        let none = select("SELECT i FROM range(0) r(i)", twin);
        run(&mut connection, &format!("CREATE TABLE {table} AS {none}"));
        let rows = select("SELECT i + 3 AS i FROM range(200000) r(i)", twin);
        run(&mut connection, &format!("INSERT INTO {table} {rows}"));
    }
    check(&mut connection, "first rows");
}

/// `CREATE TABLE AS` from a table sinks on threads, morsel by morsel, and its rows are still in the order of the
/// source, those of each side of a `UNION ALL` after the one before, with the statistics a query would find.
#[test]
fn rows_created_on_threads_keep_their_order() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    run(&mut connection, "SET threads = 8");
    for (table, twin) in [("t", false), ("u", true)] {
        let rows = select("SELECT i FROM range(1000000) r(i)", twin);
        run(&mut connection, &format!("CREATE TABLE {table}_source AS {rows}"));
        // (a filter leaves each morsel with a part of a chunk at its end)
        run(
            &mut connection,
            &format!(
                "CREATE TABLE {table} AS FROM {table}_source WHERE i % 5 <> 1 UNION ALL FROM {table}_source \
                 WHERE i < 10 UNION ALL FROM {table}_source WHERE i = 999999"
            ),
        );
    }
    check(&mut connection, "created on threads");
    let result = connection
        .query(
            "SELECT count(*) FILTER (WHERE i <> CASE WHEN rowid < 800000 THEN rowid // 4 * 5 + [0, 2, 3, 4][rowid % 4 + 1] \
             WHEN rowid < 800010 THEN rowid - 800000 ELSE 999999 END), count(*) FROM t",
        )
        .unwrap();
    let row: Vec<String> = (0..2)
        .map(|column| result.collection.get_value(column, 0).unwrap().try_to_string().unwrap())
        .collect();
    assert_eq!(row, ["0", "800011"]);
}
