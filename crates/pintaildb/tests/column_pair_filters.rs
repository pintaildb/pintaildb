//! A filter that compares two columns of integers of one type (TPC-H Q12's `l_commitdate < l_receiptdate`) keeps
//! the rows where they compare as asked, on its own or after other conjuncts: never a row with a NULL in either, and
//! the same rows whatever the type. The expected counts are worked out here from the formulas that fill the table.

use pintaildb::{Connection, Database};

const ROWS: i64 = 10_000;

/// A comparison as SQL writes it, and what it says about two values.
type Operator = (&'static str, fn(i64, i64) -> bool);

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
    let ops: [Operator; 6] = [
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

/// Doubles are not compared by the pair of columns: NaN equals NaN and is above every number, and -0.0 equals 0.0.
#[test]
fn doubles_order_nan_last_and_zeros_as_equal() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // every pair of the six values, many times over; 0 and 1 are equal, as -0.0 and 0.0
    let rank = |v: i64| [Some(1), Some(1), Some(0), Some(2), Some(3), None][v as usize];
    connection
        .query(
            "CREATE TABLE f AS SELECT v.x[(i % 6 + 1)::INTEGER] AS a, v.x[((i // 6) % 6 + 1)::INTEGER] AS b \
             FROM range(3600) r(i), \
             (SELECT ['-0.0'::DOUBLE, 0.0::DOUBLE, -1.5::DOUBLE, 2.5::DOUBLE, 'nan'::DOUBLE, NULL::DOUBLE] AS x) v",
        )
        .unwrap();
    let ops: [Operator; 6] = [
        ("=", |x, y| x == y),
        ("<>", |x, y| x != y),
        ("<", |x, y| x < y),
        ("<=", |x, y| x <= y),
        (">", |x, y| x > y),
        (">=", |x, y| x >= y),
    ];
    for (op, holds) in ops {
        let expected = (0..3600)
            .filter(|&i| matches!((rank(i % 6), rank(i / 6 % 6)), (Some(a), Some(b)) if holds(a, b)))
            .count() as i64;
        let sql = format!("SELECT count(*) FROM f WHERE a {op} b");
        assert_eq!(count(&mut connection, &sql), expected, "{sql}");
    }
}

/// The rows themselves, not only how many: all kept, none kept, few left by a filter before, a column of one value,
/// and columns that come out of a join or out of another filter.
#[test]
fn the_rows_kept_are_those_that_compare() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection
        .query(&format!(
            "CREATE TABLE t AS SELECT i, i + 1 AS above, 50 AS one, (i * 37) % 101 AS a, (i * 53) % 97 AS b \
             FROM range({ROWS}) r(i)"
        ))
        .unwrap();
    connection
        .query("CREATE TABLE d AS SELECT i AS k, (i * 7) % 11 AS x, (i * 5) % 13 AS y FROM range(100) r(i)")
        .unwrap();
    let b = |i: i64| (i * 53) % 97;
    let (x, y) = (|k: i64| (k * 7) % 11, |k: i64| (k * 5) % 13);
    type Keeps<'a> = Box<dyn Fn(i64) -> bool + 'a>;
    let cases: Vec<(&str, Keeps<'_>)> = vec![
        ("FROM t WHERE i < above", Box::new(|_| true)),
        ("FROM t WHERE i > above", Box::new(|_| false)),
        (
            "FROM t WHERE i % 1999 = 7 AND a < b",
            Box::new(|i| i % 1999 == 7 && a(i) < b(i)),
        ),
        ("FROM t WHERE i = 4321 AND i < above", Box::new(|i| i == 4321)),
        ("FROM t WHERE i > above AND a < b", Box::new(|_| false)),
        ("FROM t WHERE a < one", Box::new(|i| a(i) < 50)),
        (
            "FROM t WHERE b >= one AND a < b",
            Box::new(|i| b(i) >= 50 && a(i) < b(i)),
        ),
        (
            "FROM t JOIN d ON a = k WHERE x < y",
            Box::new(|i| a(i) < 100 && x(a(i)) < y(a(i))),
        ),
        (
            "FROM (SELECT * FROM t WHERE a % 7 = 3 LIMIT 1000000) WHERE a < b",
            Box::new(|i| a(i) % 7 == 3 && a(i) < b(i)),
        ),
    ];
    for (from, keeps) in cases {
        let rows: Vec<i64> = (0..ROWS).filter(|&i| keeps(i)).collect();
        // the sum of the squares tells apart sets of rows of the same number and sum
        let sql = format!("SELECT count(*) {from}");
        assert_eq!(count(&mut connection, &sql), rows.len() as i64, "{sql}");
        let sql = format!("SELECT coalesce(sum(i), 0)::BIGINT {from}");
        assert_eq!(count(&mut connection, &sql), rows.iter().sum::<i64>(), "{sql}");
        let sql = format!("SELECT coalesce(sum(i * i), 0)::BIGINT {from}");
        assert_eq!(
            count(&mut connection, &sql),
            rows.iter().map(|i| i * i).sum::<i64>(),
            "{sql}"
        );
    }
}
