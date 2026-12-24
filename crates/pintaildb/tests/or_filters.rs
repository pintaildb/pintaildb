//! A filter of parts joined by OR keeps the rows for which one of them is true, in the order they have in the table,
//! whatever the parts are and however many rows the parts before take.

use pintaildb::{Connection, Database};

const ROWS: i64 = 10_000;

/// `a` and `b` are numbers with NULLs, `c` a number without, `d` a date, `s` a text, `n` a text that is a number except
/// where `a` is 3.
fn connect() -> Connection {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, \
                 CASE WHEN i % 11 = 0 THEN NULL ELSE (i * 7 % 100)::INTEGER END AS a, \
                 CASE WHEN i % 13 = 0 THEN NULL ELSE i * 31 % 1000 END AS b, \
                 (i % 50)::SMALLINT AS c, \
                 DATE '2024-01-01' + (i % 300)::INTEGER AS d, \
                 's' || (i % 40) AS s, \
                 CASE WHEN i * 7 % 100 = 3 AND i % 11 <> 0 THEN 'none' ELSE (i % 10)::VARCHAR END AS n \
             FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    connection
}

fn single(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    result.value(0, 0).try_to_string().unwrap()
}

#[test]
fn rows_of_one_part_or_another() {
    let mut connection = connect();
    for filter in [
        "a = 5 OR b = 7",
        "a = 5 OR a = 6 OR b = 7",
        "a IN (5, 70) OR b IN (1, 2, 3)",
        "b = 7 OR a IN (5, 70) OR b = 9 OR a = 11",
        "a < 50 OR b < 500",
        "a BETWEEN 5 AND 9 OR b BETWEEN 100 AND 300",
        "a < 99 OR s = 's7'",
        "a >= 0 OR b >= 0 OR c >= 0",
        "a < 0 OR b < 0",
        "a < b OR c = 4",
        "(a < 10 AND b < 100) OR (a > 90 AND b > 900)",
        "(a = 5 AND (b < 100 OR c = 3)) OR (s LIKE 's1%' AND c < 20) OR d = DATE '2024-02-03'",
        "a IS NULL OR b = 7",
        "s IN ('s1', 's2') OR s LIKE '%9' OR a = 4",
        "s = 's1' OR n = '7'",
        "NOT (a = 5 OR b = 7)",
        "a = NULL OR b = 7 OR a = 5",
        "c = 3 AND (a < 50 OR b < 500)",
        "a = 3 OR n::INTEGER > 8",
    ] {
        let rows = |connection: &mut Connection, sql: String| {
            single(
                connection,
                &format!("SELECT count(*) || ' ' || coalesce(list(i)::VARCHAR, '') FROM ({sql})"),
            )
        };
        let kept = rows(&mut connection, format!("SELECT i FROM t WHERE {filter}"));
        // a CASE gives the filter as a value, but lets a part that fails see only the rows it should
        let expected = rows(
            &mut connection,
            match filter {
                "a = 3 OR n::INTEGER > 8" => {
                    "SELECT i FROM t WHERE CASE WHEN a = 3 THEN true ELSE TRY_CAST(n AS INTEGER) > 8 END".into()
                }
                _ => format!("SELECT i FROM (SELECT i, ({filter}) AS m FROM t) WHERE m IS NOT DISTINCT FROM true"),
            },
        );
        assert_eq!(kept, expected, "{filter}");
    }
}

/// EXPLAIN ANALYZE shows the filter as the query has it.
#[test]
fn plans_show_the_filter() {
    let mut connection = connect();
    let sql = "EXPLAIN ANALYZE SELECT count(*) FROM t WHERE a = 5 OR b = 7 OR a = 6";
    let plan = connection.query(sql).unwrap().value(1, 0).try_to_string().unwrap();
    let plan: String = plan
        .split_whitespace()
        .filter(|part| *part != "│")
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        plan.contains("(a = 5)") && plan.contains("(b = 7)") && plan.contains("(a = 6)"),
        "{plan}"
    );
    let at = |part: &str| plan.find(part).unwrap();
    assert!(at("(a = 5)") < at("(b = 7)") && at("(b = 7)") < at("(a = 6)"), "{plan}");
}
