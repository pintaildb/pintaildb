//! `first`, `last` and `any_value` ordered by several columns give the value of the first or last row in that order,
//! for values of any type.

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

/// Expressions of `i`, some of them NULL.
const VALUES: &[(&str, &str)] = &[
    ("tiny", "(i % 100)::TINYINT"),
    ("big", "i * 1000003"),
    ("huge", "i::HUGEINT * 1000000007 * 1000000007"),
    ("flt", "(i / 7)::FLOAT"),
    (
        "dbl",
        "CASE i % 5 WHEN 0 THEN '-0.0'::DOUBLE WHEN 1 THEN 'nan'::DOUBLE ELSE i / 7 END",
    ),
    (
        "ends",
        "(CASE i % 4 WHEN 0 THEN 'inf' WHEN 1 THEN '-inf' WHEN 2 THEN 'nan' ELSE '-0.0' END)::FLOAT",
    ),
    ("flag", "i % 3 = 0"),
    // equal as they compare, but not the same
    (
        "month",
        "CASE WHEN i % 2 = 0 THEN INTERVAL '1 month' ELSE INTERVAL '30 days' END",
    ),
    (
        "span",
        "to_days((i % 50)::INTEGER) - to_months((i % 9)::INTEGER) + to_microseconds(i)",
    ),
    ("id", "md5(i::VARCHAR)::UUID"),
    ("money", "(i / 100)::DECIMAL(12, 2)"),
    ("day", "DATE '2020-01-01' + (i % 3000)::INTEGER"),
    ("tz", "'12:00:00+01'::TIMETZ"),
    (
        "mood",
        "(CASE WHEN i % 2 = 0 THEN 'happy' ELSE 'sad' END)::ENUM('sad', 'happy')",
    ),
    ("name", "'a longer text with number ' || i"),
    ("pair", "{'a': i / 3, 'b': 'text ' || i}"),
    ("many", "[i, i + 1]"),
];

const ORDERS: &[&str] = &[
    "k, i",
    "k DESC NULLS LAST, i",
    "t, d DESC, i DESC",
    "d, i",
    "f, i DESC",
    "t COLLATE NOCASE DESC, long NULLS FIRST, i",
];

#[test]
fn values_of_any_type_come_from_the_first_and_last_row() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("SET threads = 1").unwrap();
    let values: Vec<String> = VALUES
        .iter()
        .map(|(name, value)| format!("CASE WHEN i % 11 > 0 THEN {value} END AS {name}"))
        .collect();
    c.query(&format!(
        "CREATE TABLE t AS SELECT i, (i * 7919) % 1500 AS g, CASE WHEN i % 7 > 0 THEN (i * 31) % 20 END AS k, \
         (CASE WHEN i % 3 = 0 THEN 'TEXT ' ELSE 'text ' END) || (i % 4) AS t, \
         CASE WHEN i % 9 > 0 THEN repeat('the same start, ', 5) || (i % 6) END AS long, ((i * 13) % 5)::DOUBLE AS d, i % 2 = 0 AS f, {} FROM range(20000) r(i)",
        values.join(", ")
    ))
    .unwrap();
    for order in ORDERS {
        // the values of a group in order, NULLs too, and without them
        c.query("SET threads = 1").unwrap();
        c.query(&format!(
            "CREATE OR REPLACE TABLE sorted AS SELECT * FROM t ORDER BY {order}"
        ))
        .unwrap();
        let of = |first: &str, last: &str, any: &str| -> String {
            let columns = VALUES.iter().map(|(name, _)| {
                [first, last, any]
                    .map(|aggregate| aggregate.replace('#', name))
                    .join(", ")
            });
            columns.collect::<Vec<_>>().join(", ")
        };
        let expected = of("list(#)[1]", "list(#)[-1]", "(list(#) FILTER (# IS NOT NULL))[1]");
        let actual = of(
            &format!("first(# ORDER BY {order})"),
            &format!("last(# ORDER BY {order})"),
            &format!("any_value(# ORDER BY {order})"),
        );
        for (groups, by) in [("g, ", " GROUP BY g ORDER BY g"), ("", "")] {
            c.query("SET threads = 1").unwrap();
            let expected = rows(&mut c, &format!("SELECT {groups}{expected} FROM sorted{by}"));
            for threads in [1, 8] {
                c.query(&format!("SET threads = {threads}")).unwrap();
                let actual = rows(&mut c, &format!("SELECT {groups}{actual} FROM t{by}"));
                assert_eq!(actual.len(), expected.len());
                for (actual, expected) in actual.iter().zip(&expected) {
                    assert_eq!(actual, expected, "{order}, {threads} threads");
                }
            }
        }
    }
}

#[test]
fn sort_keys_are_those_of_each_row() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    // a BLOB of several keys, a BIGINT of short ones; each row's as if it were alone
    for keys in [
        "i, 'ASC NULLS FIRST', s, 'DESC NULLS LAST'",
        "i::SMALLINT, 'DESC NULLS LAST', i % 2 = 0, 'ASC NULLS FIRST'",
        "to_days(i::INTEGER), 'ASC NULLS LAST'",
    ] {
        let query = |source: &str| format!("SELECT create_sort_key({keys})::VARCHAR FROM {source} t(i, s)");
        let source = "(SELECT CASE WHEN i % 5 > 0 THEN i END, repeat('x', (i % 30)::INTEGER) FROM range(3000) r(i))";
        let all = rows(&mut c, &query(source));
        assert_eq!(all.len(), 3000);
        for i in [0usize, 1, 7, 29, 2047, 2048, 2999] {
            let value = if i % 5 > 0 {
                format!("{i}::BIGINT")
            } else {
                "NULL::BIGINT".into()
            };
            let one = format!("(SELECT {value}, '{}')", "x".repeat(i % 30));
            assert_eq!(rows(&mut c, &query(&one))[0], all[i], "{keys}, row {i}");
        }
    }
}

#[test]
fn filters_and_a_low_memory_limit_change_nothing() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    let directory = std::env::temp_dir().join(format!("pintail-first-by-several-{}", std::process::id()));
    c.query(&format!("SET temp_directory = '{}'", directory.display()))
        .unwrap();
    c.query("SET threads = 1").unwrap();
    c.query(
        "CREATE TABLE t AS SELECT i, (i * 7919) % 200000 AS g, i % 20 AS k, i / 3 AS d, i % 7 < 4 AS f \
         FROM range(400000) r(i)",
    )
    .unwrap();
    let query = "SELECT count(*), count(a), sum(a), sum(b), count_if(c), sum(z) FROM (SELECT g, \
                 first(d ORDER BY k, i) FILTER (f) AS a, last(d ORDER BY k DESC, i) AS b, \
                 any_value(f ORDER BY k, i DESC) AS c, first(DISTINCT k ORDER BY k) AS z FROM t GROUP BY g)";
    let over_sorted = "SELECT count(*), count(a), sum(a), sum(b), count_if(c), sum(z) FROM (SELECT g, \
                       min_by(d, k * 1000000 + i) FILTER (f) AS a, max_by(d, i - k * 1000000) AS b, \
                       min_by(f, k * 1000000 - i) AS c, min(k) AS z FROM t GROUP BY g)";
    let expected = rows(&mut c, over_sorted);
    for (threads, limit) in [(1, "4GB"), (8, "4GB"), (4, "40MB")] {
        c.query(&format!("SET threads = {threads}")).unwrap();
        c.query(&format!("SET memory_limit = '{limit}'")).unwrap();
        assert_eq!(rows(&mut c, query), expected, "{threads} threads, {limit}");
    }
    drop(c);
    let _ = std::fs::remove_dir_all(&directory);
}
