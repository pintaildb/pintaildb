//! Aggregates that each take the joined rows of one name, and groups of several integers whose ranges are learned from
//! the rows, must give what the same queries give in a form that takes neither shortcut.

use pintaildb::{Connection, Database};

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

#[test]
fn sums_by_the_name_of_a_joined_row() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    for sql in [
        "CREATE TABLE facts AS SELECT i, (i * 7919 % 2100)::INTEGER AS day, CASE WHEN i % 11 = 0 THEN NULL \
         ELSE (i % 1009 - 300)::DECIMAL(7,2) END AS price, (i % 10)::INTEGER AS store FROM range(150000) r(i)",
        "CREATE TABLE days AS SELECT i::INTEGER AS day, i // 7 AS week, CASE WHEN i % 31 = 0 THEN NULL ELSE \
         ['Sunday', 'Monday', 'Tuesday', 'Wednesday', 'Thursday', 'Friday', 'Saturday'][i % 7 + 1] END AS name, \
         CASE WHEN i % 2 = 0 THEN 'even' ELSE 'odd' END AS half FROM range(2000) r(i)",
    ] {
        rows(&mut connection, sql);
    }
    // conditions that share no row, that share some, that no row meets, of two columns, and of other kinds between them
    let select = |name: &str, join: &str, groups: &str| {
        let mut columns = Vec::new();
        for day in [
            "Sunday",
            "Monday",
            "Tuesday",
            "Wednesday",
            "Thursday",
            "Friday",
            "Saturday",
            "never",
        ] {
            columns.push(format!("sum(CASE WHEN {name} = '{day}' THEN price END)"));
            columns.push(format!("count(*) FILTER ({name} <> '{day}')"));
        }
        for other in [
            "max(CASE WHEN {name} > 'Monday' THEN i END)",
            "sum(price) FILTER (half = 'odd')",
            "avg(price) FILTER (half = 'even')",
            "sum(i) FILTER (i % 3 = 0)",
            "count(DISTINCT store) FILTER ({name} = 'Friday')",
            "list(i ORDER BY i DESC) FILTER ({name} = 'Sunday' AND i < 900)",
            "sum(price)",
        ] {
            columns.push(other.replace("{name}", name));
        }
        let (by, order) = match groups {
            "" => ("", ""),
            _ => ("GROUP BY ", " ORDER BY ALL"),
        };
        let listed = if groups.is_empty() {
            String::new()
        } else {
            format!("{groups}, ")
        };
        format!(
            "SELECT {listed}{} FROM facts {join} days USING (day) {by}{groups}{order}",
            columns.join(", ")
        )
    };
    for threads in [1, 4] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for join in ["JOIN", "LEFT JOIN"] {
            for groups in ["", "week", "week, store", "store"] {
                let plain = rows(&mut connection, &select("name", join, groups));
                let made = rows(
                    &mut connection,
                    &select("(CASE WHEN i >= 0 THEN name END)", join, groups),
                );
                assert_eq!(plain, made, "{threads} {join} {groups}");
            }
        }
    }
}

#[test]
fn groups_of_integers_whose_ranges_grow() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // the text of the groups is grouped by strings
    let cases = [
        // ranges that go up, down and both ways, with NULLs
        ("(i // 100)::INTEGER", "(i % 7)::TINYINT"),
        (
            "(-(i // 100))::INTEGER",
            "CASE WHEN i % 5 = 0 THEN NULL ELSE (i % 3)::SMALLINT END",
        ),
        (
            "(CASE WHEN i % 2 = 0 THEN i // 200 ELSE -(i // 200) END)::BIGINT",
            "(i % 2)::UTINYINT",
        ),
        // the ends of the types
        (
            "(9223372036854775807 - i % 9)::BIGINT",
            "(-9223372036854775807 - 1 + i % 4)::BIGINT",
        ),
        ("(18446744073709551615::UBIGINT - (i % 9)::UBIGINT)", "(i % 4)::UBIGINT"),
        ("(127 - i % 3)::TINYINT", "(-128 + i % 3)::TINYINT"),
        // only NULLs first, a value far off late, and too many values
        (
            "CASE WHEN i < 20000 THEN NULL ELSE (i % 50)::INTEGER END",
            "(i % 3)::INTEGER",
        ),
        (
            "CASE WHEN i = 90000 THEN 2000000000 ELSE (i % 50)::INTEGER END",
            "(i % 3)::INTEGER",
        ),
        ("(i * 7919 % 100003)::INTEGER", "(i % 13)::INTEGER"),
        ("(i % 400)::INTEGER", "(i * 31 % 300)::INTEGER"),
    ];
    for (a, b) in cases {
        rows(&mut connection, "DROP TABLE IF EXISTS t");
        rows(
            &mut connection,
            &format!("CREATE TABLE t AS SELECT i, {a} AS a, {b} AS b FROM range(100000) r(i)"),
        );
        for threads in [1, 4] {
            rows(&mut connection, &format!("SET threads = {threads}"));
            let of = |groups: &str| {
                format!(
                    "SELECT count(*), sum(c), sum(c * c), bit_xor(hash(a, b, c, s, m)) FROM (SELECT min(a) AS a, min(b) AS b, \
                     count(*) AS c, sum(i) AS s, min(i) AS m FROM t GROUP BY {groups})"
                )
            };
            let learned = rows(&mut connection, &of("a, b"));
            assert_eq!(
                learned,
                rows(&mut connection, &of("a::VARCHAR, b::VARCHAR")),
                "{threads} {a}, {b}"
            );
        }
    }
}
