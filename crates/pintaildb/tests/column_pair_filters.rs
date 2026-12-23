//! A filter that compares two columns of integers of one type (TPC-H Q12's `l_commitdate < l_receiptdate`) keeps
//! the rows where they compare as asked, on its own or after other conjuncts: never a row with a NULL in either, and
//! the same rows whatever the type. The expected counts are worked out here from the formulas that fill the table.

use pintaildb::{Connection, Database};

const ROWS: i64 = 10_000;

fn count(connection: &mut Connection, sql: &str) -> i64 {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    assert_eq!((result.row_count(), result.column_count()), (1, 1), "{sql}");
    result
        .value(0, 0)
        .try_to_string()
        .unwrap()
        .parse()
        .unwrap_or_else(|e| panic!("{sql}: {e}"))
}

/// `a` of row `i`.
fn a(i: i64) -> i64 {
    (i * 37) % 101
}

/// `b` of row `i`: NULL for every 11th row.
fn b(i: i64) -> Option<i64> {
    (i % 11 != 0).then_some((i * 53) % 97)
}

/// `c` of row `i`.
fn c(i: i64) -> i64 {
    (i * 17) % 89
}

fn table(connection: &mut Connection, ty: &str) {
    connection
        .query(&format!(
            "CREATE OR REPLACE TABLE t AS SELECT \
             ((i * 37) % 101)::{ty} AS a, \
             CASE WHEN i % 11 = 0 THEN NULL ELSE ((i * 53) % 97)::{ty} END AS b, \
             ((i * 17) % 89)::{ty} AS c \
             FROM range({ROWS}) r(i)"
        ))
        .unwrap();
}

#[test]
fn two_columns_compare_as_their_values() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    let ops: [(&str, fn(i64, i64) -> bool); 6] = [
        ("=", |x, y| x == y),
        ("<>", |x, y| x != y),
        ("<", |x, y| x < y),
        ("<=", |x, y| x <= y),
        (">", |x, y| x > y),
        (">=", |x, y| x >= y),
    ];
    for ty in [
        "TINYINT", "SMALLINT", "INTEGER", "BIGINT", "HUGEINT", "UTINYINT", "UBIGINT",
    ] {
        table(&mut connection, ty);
        for (op, holds) in ops {
            let expected = (0..ROWS).filter(|&i| b(i).is_some_and(|b| holds(a(i), b))).count() as i64;
            let sql = format!("SELECT count(*) FROM t WHERE a {op} b");
            assert_eq!(count(&mut connection, &sql), expected, "{ty}: {sql}");
            // after another pair, on the rows it kept
            let expected = (0..ROWS)
                .filter(|&i| c(i) < a(i) && b(i).is_some_and(|b| holds(a(i), b)))
                .count() as i64;
            let sql = format!("SELECT count(*) FROM t WHERE c < a AND a {op} b");
            assert_eq!(count(&mut connection, &sql), expected, "{ty}: {sql}");
            // after a conjunct of another kind
            let expected = (0..ROWS)
                .filter(|&i| (a(i) + c(i)) % 3 == 0 && b(i).is_some_and(|b| holds(b, c(i))))
                .count() as i64;
            let sql = format!("SELECT count(*) FROM t WHERE (a::BIGINT + c::BIGINT) % 3 = 0 AND b {op} c");
            assert_eq!(count(&mut connection, &sql), expected, "{ty}: {sql}");
        }
    }
}

#[test]
fn dates_compare_as_days() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE TABLE d AS SELECT DATE '1994-01-01' + ((i * 37) % 101)::INTEGER AS ship, \
             DATE '1994-01-01' + ((i * 53) % 97)::INTEGER AS commit, \
             CASE WHEN i % 11 = 0 THEN NULL ELSE DATE '1994-01-01' + ((i * 17) % 89)::INTEGER END AS receipt \
             FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    let ship = |i: i64| (i * 37) % 101;
    let commit = |i: i64| (i * 53) % 97;
    let receipt = |i: i64| (i % 11 != 0).then_some((i * 17) % 89);
    let expected = (0..ROWS)
        .filter(|&i| receipt(i).is_some_and(|r| commit(i) < r) && ship(i) < commit(i))
        .count() as i64;
    let sql = "SELECT count(*) FROM d WHERE commit < receipt AND ship < commit";
    assert_eq!(count(&mut connection, sql), expected, "{sql}");
}
