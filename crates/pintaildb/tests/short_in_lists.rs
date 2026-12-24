//! `x IN (constants)` above a scan: up to four constants are an OR of comparisons, more are a MARK join with the
//! constants, and both look each value up in the constants. They must keep the rows that `x = constant` keeps for one
//! of the constants, whatever the type and the number of constants, and give NULL where SQL has it.

use pintaildb::{Connection, Database};

const ROWS: i64 = 10_000;

fn connect() -> Connection {
    Database::open_in_memory().unwrap().connect().unwrap()
}

fn single(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!((result.row_count(), result.column_count()), (1, 1), "{sql}");
    result.value(0, 0).try_to_string().unwrap_or_else(|_| "NULL".into())
}

fn count(connection: &mut Connection, sql: &str) -> i64 {
    single(connection, sql).parse().unwrap()
}

/// Each type with an expression that makes a value of it from `v`, an integer from 0 to 99.
const TYPES: &[(&str, &str)] = &[
    ("TINYINT", "v - 50"),
    ("SMALLINT", "(v - 50) * 300"),
    ("INTEGER", "v - 50"),
    ("INTEGER", "(v - 50) * 40000000"),
    ("BIGINT", "(v - 50) * 100000000000000000"),
    ("HUGEINT", "(v - 50)::HUGEINT * 1000000000000000000000000"),
    ("UTINYINT", "v + 150"),
    ("UINTEGER", "v * 40000000"),
    ("UBIGINT", "v::UBIGINT * 180000000000000000"),
    ("DECIMAL(4,1)", "(v - 50) / 10"),
    ("DECIMAL(18,3)", "(v - 50) * 1000000000"),
    ("DATE", "DATE '1970-01-20' + (v - 50)::INTEGER"),
    ("TIMESTAMP", "TIMESTAMP '1970-01-20' + to_days((v - 50)::INTEGER)"),
    ("INTERVAL", "to_days(v::INTEGER)"),
    ("UUID", "md5(v::VARCHAR)::UUID"),
    ("DOUBLE", "(v - 50) / 3"),
    ("VARCHAR", "repeat(chr((97 + v % 26)::INTEGER), (v % 30)::INTEGER) || v"),
    ("VARCHAR", "'s' || v"),
    ("BLOB", "('b' || v)::BLOB"),
    ("BIT", "v::INTEGER::BIT"),
    ("BOOLEAN", "v % 2 = 0"),
];

#[test]
fn every_type_and_length() {
    let mut connection = connect();
    for (ty, value) in TYPES {
        connection
            .query(&format!(
                "CREATE OR REPLACE TABLE t AS SELECT i, CASE WHEN i % 11 = 0 THEN NULL ELSE ({value})::{ty} END AS x \
                 FROM (SELECT i, i * 7 % 100 AS v FROM range({ROWS}) r(i))"
            ))
            .unwrap();
        let nulls = count(&mut connection, "SELECT count(*) FROM t WHERE x IS NULL");
        for length in [2, 4, 5, 16, 17, 60] {
            let mut constants: Vec<String> = (0..length)
                .map(|c| {
                    let v = c * 100 / length;
                    let text = format!(
                        "SELECT '''' || (({value})::{ty})::VARCHAR || '''::{ty}' FROM (SELECT {v}::BIGINT AS v)"
                    );
                    single(&mut connection, &text)
                })
                .collect();
            constants.sort();
            constants.dedup();
            let expected: i64 = constants
                .iter()
                .map(|c| count(&mut connection, &format!("SELECT count(*) FROM t WHERE x = {c}")))
                .sum();
            assert!(expected > 0, "{ty}: rows are in the list");
            let list = constants.join(", ");
            for filter in [
                format!("x IN ({list})"),
                format!("x IN ({list}, NULL)"),
                format!("x IN ({list}) AND i >= 0"),
            ] {
                let sql = format!("SELECT count(*) FROM t WHERE {filter}");
                assert_eq!(count(&mut connection, &sql), expected, "{ty}: {sql}");
            }
            // the values themselves: true, false and NULL
            for (list, no, unknown) in [
                (list.clone(), ROWS - nulls - expected, nulls),
                (format!("{list}, NULL"), 0, ROWS - expected),
            ] {
                let sql = format!(
                    "SELECT count(*) FILTER (WHERE m) || ' ' || count(*) FILTER (WHERE NOT m) || ' ' || count(*) FILTER (WHERE m IS NULL) \
                     FROM (SELECT x IN ({list}) AS m FROM t)"
                );
                assert_eq!(
                    single(&mut connection, &sql),
                    format!("{expected} {no} {unknown}"),
                    "{ty}: {sql}"
                );
            }
        }
    }
}

#[test]
fn no_rows() {
    let mut connection = connect();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, (i % 1000) * 2 AS near, (i % 1000) * 2000000014 AS far, 'k' || (i % 1000) AS s \
             FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    connection.query("CREATE TABLE nothing AS FROM t LIMIT 0").unwrap();
    connection
        .query("CREATE TABLE nulls AS SELECT NULL::BIGINT AS near FROM range(3000)")
        .unwrap();
    for length in [2, 4, 5, 16, 17, 400] {
        let odd = |factor: i64| {
            (0..length)
                .map(|c| ((c * 2 + 1) * factor).to_string())
                .collect::<Vec<_>>()
                .join(", ")
        };
        let even = (0..length).map(|c| (c * 2).to_string()).collect::<Vec<_>>().join(", ");
        let texts = (0..length).map(|c| format!("'n{c}'")).collect::<Vec<_>>().join(", ");
        for from in [
            format!("t WHERE near IN ({})", odd(1)),
            format!("t WHERE far IN ({})", odd(1_000_000_007)),
            format!("t WHERE s IN ({texts})"),
            format!("nothing WHERE near IN ({even})"),
            format!("nulls WHERE near IN ({even})"),
        ] {
            assert_eq!(
                count(&mut connection, &format!("SELECT count(*) FROM {from}")),
                0,
                "{from}"
            );
        }
        // and every row
        let all = (0..1000.max(length))
            .map(|c| (c * 2).to_string())
            .collect::<Vec<_>>()
            .join(", ");
        assert_eq!(
            count(
                &mut connection,
                &format!("SELECT count(*) FROM t WHERE near IN ({all})")
            ),
            ROWS
        );
    }
}

/// ORs of comparisons that are a list, and ones that only look like it.
#[test]
fn ors_of_comparisons() {
    let mut connection = connect();
    connection
        .query("CREATE TABLE n AS SELECT unnest([-1, 0, 1, 2, 3, 100, NULL])::INTEGER AS x, unnest([1, 1, 1, 0, 0, 0, 0]) AS y")
        .unwrap();
    connection
        .query("CREATE TABLE f AS SELECT unnest(['0.0', '-0.0', 'nan', '-nan', 'inf', '1.5', NULL]::DOUBLE[]) AS x")
        .unwrap();
    connection.query("CREATE TABLE c (x VARCHAR COLLATE NOCASE)").unwrap();
    connection
        .query("INSERT INTO c VALUES ('a'), ('A'), ('b'), ('B'), ('c'), (NULL)")
        .unwrap();
    for (from, kept) in [
        ("n WHERE x = 1 OR x = 2", 2),
        ("n WHERE x = 1 OR x = 1 OR x = 7", 1),
        ("n WHERE 1 = x OR x = 2 OR x = 100", 3),
        ("n WHERE x = 1 OR y = 1", 3),
        ("n WHERE x = 1 OR y = 0", 5),
        ("n WHERE x = 1 OR x > 2", 3),
        ("n WHERE x = 1 OR x = NULL", 1),
        ("n WHERE x = 1 OR x = 2 OR x IS NULL", 3),
        ("n WHERE x + 1 = 1 OR x + 1 = 2", 2),
        ("n WHERE x + 1 = 1 OR x + 2 = 2", 1),
        ("n WHERE x IN (1, 2.5)", 1),
        ("n WHERE x IN ('1', '2')", 2),
        ("n WHERE x IN (1, 3000000000)", 1),
        ("n WHERE (x IN (1, 2)) IS NULL", 1),
        ("n WHERE (x IN (1, NULL)) IS NULL", 6),
        ("n WHERE x IN (1, 2) AND y = 0", 1),
        ("f WHERE x IN ('0'::DOUBLE, '9'::DOUBLE)", 2),
        ("f WHERE x IN ('-0.0'::DOUBLE, 'nan'::DOUBLE)", 4),
        ("c WHERE x IN ('A', 'C')", 3),
        ("c WHERE x IN ('A', 'C', 'd', 'e', 'f')", 3),
    ] {
        assert_eq!(
            count(&mut connection, &format!("SELECT count(*) FROM {from}")),
            kept,
            "{from}"
        );
    }
}

/// EXPLAIN ANALYZE shows the filter as the query has it, and the rows it keeps.
#[test]
fn plans_show_the_filter() {
    let mut connection = connect();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i % 100 AS x FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    let mut plan = |list: &str| {
        let sql = format!("EXPLAIN ANALYZE SELECT count(*) FROM t WHERE x IN ({list})");
        connection.query(&sql).unwrap().value(1, 0).try_to_string().unwrap()
    };
    let short = plan("1, 5, 9");
    assert!(short.contains("(x = 1) OR (x = 5) OR (x = 9)"), "{short}");
    assert!(short.contains("300 rows") && short.contains("10,000 rows"), "{short}");
    let long = plan("1, 5, 9, 20, 44, 60, 97");
    assert!(
        long.contains("MARK") && long.contains("700 rows") && long.contains("10,000 rows"),
        "{long}"
    );
}
