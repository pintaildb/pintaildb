//! Joins of many tables on one key are planned in time that grows with the tables, not twice as long with each.

use pintaildb_database::{ClientContext, DatabaseInstance};
use std::sync::mpsc;
use std::time::Duration;

/// Far more than these take (well under a second in a debug build on a free machine), and far less than what doubles
/// with each join.
const LIMIT: Duration = Duration::from_secs(60);

/// `SELECT count(*)` of a chain of `joins` joins, each on the key of the table before.
fn chain(joins: usize, table: impl Fn(usize) -> String) -> String {
    let mut sql = format!("SELECT count(*) FROM {} t0(a)", table(0));
    for i in 1..=joins {
        sql += &format!(" JOIN {} t{i}(a) ON t{}.a = t{i}.a", table(i), i - 1);
    }
    sql
}

/// The one number that the last of `statements` gives, which all have to run within [`LIMIT`].
fn number_in_time(name: &str, statements: Vec<String>) -> i64 {
    let (sender, receiver) = mpsc::channel();
    std::thread::Builder::new()
        .stack_size(64 << 20)
        .spawn(move || {
            let mut context = ClientContext::new(DatabaseInstance::new());
            let mut number = 0;
            for sql in statements {
                let result = context.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
                if result.row_count() == 1 {
                    number = result.value(0, 0).try_to_string().unwrap().parse().unwrap_or(0);
                }
            }
            sender.send(number).unwrap();
        })
        .unwrap();
    match receiver.recv_timeout(LIMIT) {
        Ok(number) => number,
        Err(mpsc::RecvTimeoutError::Timeout) => panic!("{name}: not done after {LIMIT:?}"),
        Err(mpsc::RecvTimeoutError::Disconnected) => panic!("{name}: the query failed"),
    }
}

#[test]
fn a_hundred_joins_on_one_key() {
    let sql = chain(100, |_| "range(5)".into());
    assert_eq!(number_in_time("100 joins", vec![sql]), 5);
}

/// The joins as written, where each has an equality with every table before it, and stored tables, which take filters.
#[test]
fn joins_in_the_order_written() {
    let mut statements = vec!["SET disabled_optimizers = 'join_order'".to_string()];
    // of 0..20, table i has the keys from i % 7 on
    for i in 0..=40 {
        statements.push(format!(
            "CREATE TABLE s{i} AS SELECT i AS a FROM range({}, 20) r(i)",
            i % 7
        ));
    }
    statements.push(chain(40, |i| format!("s{i}")));
    assert_eq!(number_in_time("40 joins as written", statements), 14);
}
