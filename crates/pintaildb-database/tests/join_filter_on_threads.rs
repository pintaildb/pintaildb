//! A join whose build side has many keys far apart sets the Bloom filter for the scan of its probe side on all threads:
//! no key may be missing in it, however many threads there are, as the scan drops the rows of a key that is.

use pintaildb_database::{ClientContext, DatabaseInstance};

/// The rows of the build side. Enough that five threads set the filter, in words that they share.
const KEYS: i64 = 300_000;

/// The first row of `sql`, its columns separated by spaces.
fn row(context: &mut ClientContext, sql: &str) -> String {
    let result = context.query(sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    (0..result.column_count())
        .map(|column| {
            result
                .value(column, 0)
                .try_to_string()
                .unwrap_or_else(|_| "NULL".into())
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// `b` with `KEYS` keys of `key`, made of an integer `n`, and `p` with each of them once, among three times as many that
/// `b` doesn't have, in another order.
fn tables(key: &str) -> ClientContext {
    let mut context = ClientContext::new(DatabaseInstance::new());
    for sql in [
        "SET threads = 8".to_string(),
        format!("CREATE TABLE b AS SELECT {key} AS k, i AS v FROM (SELECT i, 4 * i AS n FROM range({KEYS}) t(i))"),
        format!(
            "CREATE TABLE p AS SELECT {key} AS k, n // 4 AS v, 0 AS w \
             FROM (SELECT (i * 7919) % {rows} AS n FROM range({rows}) t(i))",
            rows = 4 * KEYS
        ),
    ] {
        context.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    context
}

#[test]
fn joins_on_keys_far_apart_give_all_rows() {
    let all = format!("{KEYS} {}", KEYS * (KEYS - 1) / 2);
    for key in [
        "n * 1000003",
        "(n * 1009)::INTEGER",
        "DATE '1970-01-01' + (n * 1009)::INTEGER",
    ] {
        let mut context = tables(key);
        for sql in [
            "SELECT count(*), sum(b.v) FROM p JOIN b ON p.k = b.k",
            "SELECT count(*), sum(b.v) FROM p JOIN b ON p.k = b.k AND p.v = b.v",
            "SELECT count(*), sum(v) FROM p WHERE k IN (SELECT k FROM b)",
            "SELECT count(p.k), sum(p.v) FROM p RIGHT JOIN b ON p.k = b.k",
        ] {
            assert_eq!(row(&mut context, sql), all, "{key}: {sql}");
        }
    }
}

#[test]
fn updates_and_deletes_by_such_a_join_reach_all_rows() {
    let mut context = tables("n * 1000003");
    context.query("UPDATE p SET w = 1 FROM b WHERE p.k = b.k").unwrap();
    assert_eq!(row(&mut context, "SELECT sum(w) FROM p"), KEYS.to_string());
    context.query("DELETE FROM p USING b WHERE p.k = b.k").unwrap();
    assert_eq!(
        row(&mut context, "SELECT count(*), sum(w) FROM p"),
        format!("{} 0", 3 * KEYS)
    );
}
