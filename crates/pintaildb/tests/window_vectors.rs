//! Windows over several vectors of rows: ranks, running and whole aggregates, and windows of different orders in one
//! operator, whose results go back to their rows. Each is compared with a join and an aggregate that say the same.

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
fn windows_agree_with_joins() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // partitions of strings longer than a key's first 16 bytes that differ only after them; orders with ties and NULLs
    rows(
        &mut connection,
        "CREATE TABLE t AS SELECT i AS id, 'a partition with a long name ' || (i * 7 % 60) AS p, \
           CASE WHEN i % 13 = 0 THEN NULL ELSE i * 31 % 40 END AS o, \
           CASE WHEN i % 5 = 0 THEN NULL ELSE (i * 17 % 1000)::INTEGER END AS v, \
           ((i * 13 % 500) / 4)::DECIMAL(9, 2) AS price, (i % 64)::DOUBLE / 4 AS d, 'text ' || (i * 11 % 700) AS s \
         FROM range(7000) r(i)",
    );
    for aggregate in [
        "sum(v)",
        "avg(v)",
        "count(v)",
        "count(*)",
        "sum(price)",
        "sum(d)",
        "min(v)",
        "max(s)",
        "stddev(d)",
    ] {
        let joined = aggregate.replace("(v)", "(b.v)").replace("(price)", "(b.price)");
        let joined = joined.replace("(d)", "(b.d)").replace("(s)", "(b.s)");
        let round = |value: &str| match aggregate {
            "stddev(d)" => format!("round({value}, 9)"),
            _ => value.to_string(),
        };
        // by rows in the order of `id`, by peers, and over the whole partition
        for (over, on) in [
            ("ORDER BY id ROWS UNBOUNDED PRECEDING", "b.id <= a.id"),
            ("ORDER BY id ROWS BETWEEN 2 PRECEDING AND CURRENT ROW", "true"),
            ("ORDER BY o NULLS LAST", "(a.o IS NULL OR b.o <= a.o)"),
            ("", "true"),
        ] {
            let window = round(&format!("{aggregate} OVER (PARTITION BY p {over})"));
            let sql = format!("SELECT id, {window} FROM t ORDER BY id");
            let expected = if over.contains("2 PRECEDING") {
                let numbered = "(SELECT *, (SELECT count(*) FROM t c WHERE c.p = t.p AND c.id <= t.id) AS n FROM t)";
                format!(
                    "SELECT a.id, {} FROM {numbered} a JOIN {numbered} b ON a.p = b.p AND b.n BETWEEN a.n - 2 AND a.n \
                     GROUP BY a.id ORDER BY a.id",
                    round(&joined)
                )
            } else {
                format!(
                    "SELECT a.id, {} FROM t a JOIN t b ON a.p = b.p AND {on} GROUP BY a.id ORDER BY a.id",
                    round(&joined)
                )
            };
            assert!(rows(&mut connection, &sql) == rows(&mut connection, &expected), "{sql}");
        }
    }
}

#[test]
fn ranks_of_different_orders_go_back_to_their_rows() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(
        &mut connection,
        "CREATE TABLE t AS SELECT i AS id, i % 3 AS p, i * 37 % 900 AS o, 'row number ' || i AS s FROM range(6000) r(i)",
    );
    let sql = "SELECT id, s, row_number() OVER (PARTITION BY p ORDER BY o, id), rank() OVER (PARTITION BY p ORDER BY o), \
                 dense_rank() OVER (PARTITION BY p ORDER BY o), cume_dist() OVER (PARTITION BY p ORDER BY o), \
                 percent_rank() OVER (PARTITION BY p ORDER BY o), sum(o) OVER (PARTITION BY p) FROM t ORDER BY id";
    let expected = "SELECT a.id, 'row number ' || a.id, \
                 count(*) FILTER (b.o < a.o OR (b.o = a.o AND b.id <= a.id)), count(*) FILTER (b.o < a.o) + 1, \
                 count(DISTINCT b.o) FILTER (b.o < a.o) + 1, count(*) FILTER (b.o <= a.o) / count(*), \
                 count(*) FILTER (b.o < a.o) / (count(*) - 1), sum(b.o) \
                 FROM t a JOIN t b ON a.p = b.p GROUP BY a.id, a.o ORDER BY a.id";
    assert!(rows(&mut connection, sql) == rows(&mut connection, expected));
}

/// Rows of a partition whose order keys tie keep the order they came in, as a stable sort keeps them: on one thread,
/// the order of the table. Partitions of strings take ranks, which with an order key of a few bytes make the whole key
/// of a row; so do partitions of integers.
#[test]
fn ties_keep_the_order_rows_came_in() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    rows(&mut connection, "SET threads = 1");
    rows(
        &mut connection,
        "CREATE TABLE t AS SELECT i AS id, 'a partition with a long name ' || (i * 7 % 60) AS p, (i % 60)::BIGINT AS q, \
           CASE WHEN i % 13 = 0 THEN NULL ELSE i * 31 % 40 END AS o \
         FROM range(70000) r(i)",
    );
    for partition in ["p", "q", "p, q"] {
        let sql = format!(
            "SELECT count(*) FROM (SELECT row_number() OVER (PARTITION BY {partition} ORDER BY o) AS by_order, \
               row_number() OVER (PARTITION BY {partition} ORDER BY o, id) AS by_id FROM t) WHERE by_order <> by_id"
        );
        assert_eq!(rows(&mut connection, &sql), vec![vec!["0".to_string()]], "{sql}");
    }
}
