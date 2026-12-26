//! Quantiles of so many values that threads look for them together ([`KeptQuantile`]) are those of the values in order,
//! at sizes around the one from which on they do, and of few groups too.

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

/// The values of row `i` of a table, NULL in every seventh.
const COLUMNS: &[(&str, &str)] = &[
    ("mixed", "(i * 7919) % 1000003"),
    ("ascending", "i"),
    ("descending", "-i"),
    ("same", "5"),
    ("few", "i % 3"),
    ("small", "(i % 200)::UTINYINT"),
    ("huge", "((i * 7919) % 1000003)::HUGEINT * 1000000000000000000000"),
    ("double", "((i * 7919) % 1000003 - 500000) / 8"),
    ("single", "(((i * 7919) % 1000003 - 500000) / 8)::FLOAT"),
    // (a tenth are NaN, a tenth infinite)
    (
        "odd",
        "CASE i % 10 WHEN 0 THEN 'nan' WHEN 1 THEN 'inf' WHEN 2 THEN '-inf' ELSE i::VARCHAR END::DOUBLE",
    ),
    ("price", "(((i * 7919) % 1000003) / 100)::DECIMAL(12, 2)"),
    ("day", "DATE '2000-01-01' + ((i * 7919) % 10007)::INTEGER"),
    ("moment", "TIMESTAMP '2000-01-01' + to_seconds((i * 7919) % 1000003)"),
    ("text", "'text ' || ((i * 7919) % 1000003)"),
    ("span", "to_days(((i * 7919) % 1009)::INTEGER)"),
];

#[test]
fn quantiles_are_those_of_the_values_in_order() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    let columns: Vec<String> = COLUMNS
        .iter()
        .map(|(name, value)| format!("CASE WHEN i % 7 > 0 THEN {value} END AS {name}"))
        .collect();
    let columns = columns.join(", ");
    // of 131,071, 131,072 and 131,073 values that are not NULL, and of many
    for count in [131_071_i64, 131_072, 131_073, 400_000] {
        let total = count * 7 / 6;
        let total = (total - 2..total + 4)
            .find(|total| total - (total + 6) / 7 == count)
            .unwrap();
        c.query(&format!(
            "CREATE OR REPLACE TABLE t AS SELECT i, {columns} FROM range({total}) r(i)"
        ))
        .unwrap();
        for (name, _) in COLUMNS {
            let at = |fraction: f64| ((fraction * count as f64).ceil() as i64 - 1).max(0);
            let fractions = [0.0, 0.001, 0.5, 0.99, 1.0];
            let wanted: Vec<String> = fractions
                .iter()
                .map(|&f| format!("(SELECT v FROM o WHERE place = {})::VARCHAR", at(f)))
                .collect();
            let expected = rows(
                &mut c,
                &format!(
                    "WITH o AS MATERIALIZED (SELECT v, row_number() OVER () - 1 AS place FROM \
                     (SELECT {name} AS v FROM t WHERE {name} IS NOT NULL ORDER BY v)) SELECT {}, count(*) FROM o",
                    wanted.join(", ")
                ),
            );
            assert_eq!(expected[0][5], count.to_string());
            let one_by_one: Vec<String> = fractions
                .iter()
                .map(|f| format!("quantile_disc({name}, {f})::VARCHAR"))
                .collect();
            let one_by_one = format!("SELECT {}, count({name}) FROM t", one_by_one.join(", "));
            let all = format!(
                "SELECT {}, count FROM (SELECT quantile_disc({name}, {fractions:?}) AS q, count({name}) AS count FROM t)",
                (1..6)
                    .map(|i| format!("q[{i}]::VARCHAR"))
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            for threads in [1, 8] {
                c.query(&format!("SET threads = {threads}")).unwrap();
                assert_eq!(
                    rows(&mut c, &one_by_one),
                    expected,
                    "{name}, {count} values, {threads} threads"
                );
                assert_eq!(
                    rows(&mut c, &all),
                    expected,
                    "{name}, {count} values, {threads} threads, a list"
                );
            }
        }
    }
}

/// Forms of the quantiles, of which the ones on the right go by values in order.
#[test]
fn other_forms_give_what_ordered_values_give() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query(
        "CREATE TABLE t AS SELECT i, i % 4 AS g, ((i * 7919) % 1000003) / 8 AS d, (i * 7919) % 300007 AS n \
         FROM range(1200000) r(i)",
    )
    .unwrap();
    let middle =
        |values: &str| format!("(SELECT (l[len(l) // 2] + l[len(l) // 2 + 1]) / 2 FROM (SELECT {values} AS l FROM t))");
    let pairs = [
        ("SELECT median(d) FROM t".to_string(), format!("SELECT {}", middle("list(d ORDER BY d)"))),
        (
            "SELECT median(d) FILTER (i % 2 = 0) FROM t".into(),
            format!("SELECT {}", middle("list(d ORDER BY d) FILTER (i % 2 = 0)")),
        ),
        (
            "SELECT quantile_disc(n, 0.25) FILTER (i > 900000) FROM t".into(),
            "SELECT list(n ORDER BY n)[75000] FROM t WHERE i > 900000 AND i <= 1200000".into(),
        ),
        (
            "SELECT quantile_disc(DISTINCT n, 0.5) FROM t".into(),
            "SELECT l[(len(l) + 1) // 2] FROM (SELECT list(DISTINCT n ORDER BY n) AS l FROM t)".into(),
        ),
        (
            "SELECT g, median(d) FROM t GROUP BY g ORDER BY g".into(),
            "SELECT g, (l[150000] + l[150001]) / 2 FROM (SELECT g, list(d ORDER BY d) AS l FROM t GROUP BY g) ORDER BY g"
                .into(),
        ),
        (
            "SELECT DISTINCT median(d) OVER () FROM t WHERE i < 300000".into(),
            "SELECT (l[150000] + l[150001]) / 2 FROM (SELECT list(d ORDER BY d) AS l FROM t WHERE i < 300000)".into(),
        ),
    ];
    for (sql, expected) in &pairs {
        c.query("SET threads = 1").unwrap();
        let expected = rows(&mut c, expected);
        for threads in [1, 8] {
            c.query(&format!("SET threads = {threads}")).unwrap();
            assert_eq!(rows(&mut c, sql), expected, "{sql}, {threads} threads");
        }
    }
    // nearly all rows in one morsel's part of the input, a few in the others
    for threads in [1, 8] {
        c.query(&format!("SET threads = {threads}")).unwrap();
        let sql = "SELECT median(i) FROM t WHERE i < 250000 OR i % 100000 = 0";
        assert_eq!(rows(&mut c, sql), [["125004.0"]], "{threads} threads");
    }
}

#[test]
fn a_memory_limit_changes_no_quantile() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("CREATE TABLE t AS SELECT i % 3 AS g, ((i * 7919) % 1000003) / 8 AS d FROM range(1500000) r(i)")
        .unwrap();
    let sql = "SELECT g, median(d), quantile_disc(d, 0.9) FROM t GROUP BY g ORDER BY g";
    let expected = rows(&mut c, sql);
    c.query("SET threads = 8").unwrap();
    // (38 MB are enough for it)
    c.query("SET memory_limit = '80MB'").unwrap();
    assert_eq!(rows(&mut c, sql), expected);
}

/// With hardly more memory than the values take that are kept, the search still finds its places, and a query that has not
/// even that fails with the out-of-memory error.
#[test]
fn a_search_needs_little_beside_the_values() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query("SET threads = 1").unwrap();
    let sql = |aggregates: &str| {
        format!("SELECT {aggregates} FROM (SELECT ((i * 7919) % 1000003)::DOUBLE AS d FROM range(1000000) r(i))")
    };
    let searches = [
        "median(d)",
        "quantile_disc(d, 0.01)",
        "quantile_cont(d, [0.1, 0.5, 0.9])::VARCHAR",
    ]
    .map(sql);
    let expected = searches.each_ref().map(|search| rows(&mut c, search));
    // `mad` keeps the same values, and selects among them in place: the least limit it has enough with, in KB
    let keeps = sql("mad(d)");
    let (mut little, mut enough) = (4_000, 128_000);
    while enough - little > 50 {
        let limit = (little + enough) / 2;
        c.query(&format!("SET memory_limit = '{limit}KB'")).unwrap();
        match c.query(&keeps) {
            Ok(_) => enough = limit,
            Err(error) => {
                assert!(error.to_string().contains("Out of Memory"), "{error}");
                little = limit;
            }
        }
    }
    assert!(little > 8_000 && enough < 64_000, "{enough} KB for 8,000 of values");
    c.query(&format!("SET memory_limit = '{}KB'", enough + 400)).unwrap();
    for (search, expected) in searches.iter().zip(&expected) {
        assert_eq!(&rows(&mut c, search), expected, "{search} in {enough} + 400 KB");
    }
    c.query(&format!("SET memory_limit = '{little}KB'")).unwrap();
    let error = c.query(&searches[0]).map(|_| ()).unwrap_err().to_string();
    assert!(error.contains("Out of Memory"), "{error}");
}

/// Many quantiles at once, more than one pass looks for, in a list and from the greatest value on.
#[test]
fn many_quantiles_are_those_one_by_one() {
    let mut c = Database::open_in_memory().unwrap().connect().unwrap();
    c.query(
        "CREATE TABLE t AS SELECT i, ((i * 7919) % 1000003) / 8 AS d, i % 3 AS few, i AS up, i % 2 AS g \
         FROM range(600000) r(i)",
    )
    .unwrap();
    for count in [2, 3, 10, 101] {
        let fractions: Vec<f64> = (0..count)
            .map(|i| f64::from(i * 37 % count) / f64::from(count - 1))
            .collect();
        // (a zero on its own has no sign in SQL, and is of the ascending order)
        let down: Vec<f64> = fractions.iter().map(|f| -f.max(0.001)).collect();
        for (name, sign) in [("d", 1), ("few", 1), ("up", 1), ("d", -1)] {
            let list = if sign == 1 { &fractions } else { &down };
            for form in ["quantile_cont", "quantile_disc"] {
                c.query("SET threads = 8").unwrap();
                let single: Vec<String> = list.iter().map(|f| format!("{form}({name}, {f:?})")).collect();
                let single = format!("SELECT [{}]::VARCHAR FROM t", single.join(", "));
                let single = rows(&mut c, &single);
                let all = format!("SELECT {form}({name}, {list:?})::VARCHAR FROM t");
                assert_eq!(rows(&mut c, &all), single, "{all}");
                c.query("SET threads = 1").unwrap();
                assert_eq!(rows(&mut c, &all), single, "{all}, one thread");
                // of groups of 300,000 values each
                let grouped = format!("SELECT {form}({name}, {list:?})::VARCHAR FROM t GROUP BY g ORDER BY g");
                let one = rows(&mut c, &grouped);
                c.query("SET threads = 8").unwrap();
                assert_eq!(rows(&mut c, &grouped), one, "{grouped}");
            }
        }
    }
}
