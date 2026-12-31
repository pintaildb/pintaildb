//! A Top-N over a GROUP BY of a key and other columns of its table groups by the key alone where no two rows of the
//! table share a key, and reads the other columns for the rows it keeps. The result has to be that of the plan without
//! it, above all where the key does repeat, in the file, in rows added since, or in those of the transaction itself.

use pintaildb::{Connection, Database};

const ITEMS: usize = 60_000;
const CUSTOMERS: usize = 6_000;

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

/// Items of customers, each of whom has a nation. The last items have a customer that is not there, or none.
fn create(connection: &mut Connection) {
    for sql in [
        "CREATE TABLE nation (n_key INTEGER, n_name VARCHAR)".to_string(),
        "INSERT INTO nation SELECT i, 'nation ' || i FROM range(25) r(i)".to_string(),
        "CREATE TABLE customer (c_key INTEGER, c_name VARCHAR, c_nation INTEGER, c_balance DECIMAL(15,2), c_note VARCHAR)"
            .to_string(),
        format!(
            "INSERT INTO customer SELECT i, 'customer ' || i, i % 25, i % 1000, \
             CASE WHEN i % 7 > 0 THEN repeat('note ', i % 5) || i END FROM range({CUSTOMERS}) r(i)"
        ),
        "CREATE TABLE item (i_key BIGINT, i_customer INTEGER, i_price DECIMAL(15,2), i_flag VARCHAR)".to_string(),
        format!(
            "INSERT INTO item SELECT i, CASE WHEN i % 1000 > 0 THEN (i * 7919) % {} END, (i * 31) % 10007, \
             CASE WHEN i % 4 = 0 THEN 'R' ELSE 'N' END FROM range({ITEMS}) r(i)",
            CUSTOMERS + 100
        ),
    ] {
        connection.query(&sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
}

const TOTALS: &str = "SELECT c_key, c_name, sum(i_price * 2) AS total, count(*) AS items, min(i_key), max(i_key), \
                      avg(i_price) AS mean, c_balance, n_name, c_note FROM customer, item, nation \
                      WHERE c_key = i_customer AND c_nation = n_key \
                      GROUP BY c_key, c_name, c_balance, n_name, c_note";

/// `sql` as it is, and without the passes this is about; and whether the first plan reads the customers twice, as only
/// this makes it do.
fn both(connection: &mut Connection, sql: &str) -> (Vec<Vec<String>>, bool) {
    let mut found: Option<Vec<Vec<String>>> = None;
    for threads in [1, 8] {
        connection.query(&format!("SET threads={threads}")).unwrap();
        connection
            .query("SET disabled_optimizers='late_materialization,partial_aggregate_pushdown'")
            .unwrap();
        let expected = rows(connection, sql);
        connection.query("SET disabled_optimizers=''").unwrap();
        let got = rows(connection, sql);
        assert_eq!(got, expected, "{threads} threads: {sql}");
        if let Some(before) = &found {
            assert_eq!(&got, before, "{threads} threads: {sql}");
        }
        found = Some(got);
    }
    let plan = rows(connection, &format!("EXPLAIN {sql}")).concat().join("\n");
    (found.unwrap(), plan.matches("main.customer").count() == 2)
}

/// [`both`], of a query whose plan changes, or not, as `late` says.
fn check(connection: &mut Connection, sql: &str, late: bool) -> Vec<Vec<String>> {
    let (rows, is_late) = both(connection, sql);
    assert_eq!(is_late, late, "{sql}");
    rows
}

#[test]
fn results_are_those_of_all_groups() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    create(&mut connection);
    let mut late = |sql: &str| check(&mut connection, sql, true);
    let top = late(&format!("{TOTALS} ORDER BY total DESC, c_key LIMIT 20"));
    assert_eq!(top.len(), 20);
    let next = late(&format!("{TOTALS} ORDER BY total DESC, c_key LIMIT 15 OFFSET 5"));
    assert_eq!(next, top[5..]);
    // a text it orders by is read early, the others late
    late(&format!("{TOTALS} ORDER BY n_name DESC, total, c_key LIMIT 10"));
    late(&format!("{TOTALS} ORDER BY c_balance, mean DESC, c_key LIMIT 10"));
    // by the key of the other side, computed columns, and an aggregate only the order reads
    late(
        "SELECT upper(c_name) || i_customer AS label, length(c_note), max(i_key) + 1 FROM item JOIN customer \
         ON i_customer = c_key GROUP BY i_customer, c_name, c_note ORDER BY sum(i_price) DESC, i_customer LIMIT 7",
    );
    // a filter of the items
    late(&format!(
        "{} ORDER BY total DESC, c_key LIMIT 20",
        TOTALS.replace("WHERE", "WHERE i_flag = 'R' AND")
    ));
    // in a subquery
    late(&format!(
        "SELECT count(*), max(c_name), sum(total) FROM ({TOTALS} ORDER BY total DESC, c_key LIMIT 20)"
    ));
}

#[test]
fn plans_that_stay_as_they_are() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    create(&mut connection);
    for sql in [
        // no limit, a large one, no text to read late, and one it orders by
        format!("{TOTALS} ORDER BY total DESC, c_key"),
        format!("{TOTALS} ORDER BY total DESC, c_key LIMIT 2000"),
        "SELECT c_key, c_balance, sum(i_price) AS total FROM customer JOIN item ON c_key = i_customer \
         GROUP BY ALL ORDER BY total DESC, c_key LIMIT 5"
            .to_string(),
        "SELECT c_key, c_name, sum(i_price) FROM customer JOIN item ON c_key = i_customer \
         GROUP BY ALL ORDER BY c_name LIMIT 5"
            .to_string(),
        // the key is no group: customers of one name and note are one group
        "SELECT n_name, left(c_name, 10) AS name, c_note, sum(i_price) AS total FROM customer, item, nation \
         WHERE c_key = i_customer AND c_nation = n_key GROUP BY ALL ORDER BY total DESC, ALL LIMIT 5"
            .replace(", ALL LIMIT", ", name, n_name, c_note LIMIT"),
        // DISTINCT within a group, which is a GROUP BY of its own
        "SELECT c_key, c_name, count(DISTINCT i_price) AS prices FROM customer JOIN item ON c_key = i_customer \
         GROUP BY ALL ORDER BY prices DESC, c_key LIMIT 9"
            .to_string(),
        // customers of a few nations, which many items to group have no customer in
        format!(
            "{} ORDER BY total DESC, c_key LIMIT 20",
            TOTALS.replace("WHERE", "WHERE i_flag = 'R' AND c_nation < 5 AND")
        ),
        // an outer join, which keeps customers without items
        "SELECT c_key, c_name, sum(i_price) AS total FROM customer LEFT JOIN item ON c_key = i_customer \
         GROUP BY ALL ORDER BY total DESC NULLS FIRST, c_key LIMIT 5"
            .to_string(),
        // a sum that reads the customer, and a group of the items
        "SELECT c_key, c_name, sum(i_price + c_balance) AS total FROM customer JOIN item ON c_key = i_customer \
         GROUP BY ALL ORDER BY total DESC, c_key LIMIT 5"
            .to_string(),
        "SELECT c_key, c_name, i_flag, sum(i_price) AS total FROM customer JOIN item ON c_key = i_customer \
         GROUP BY ALL ORDER BY total DESC, c_key, i_flag LIMIT 5"
            .to_string(),
        "SELECT c_key, c_name, sum(i_price) AS total FROM customer JOIN item ON c_key = i_customer \
         GROUP BY GROUPING SETS ((c_key, c_name), ()) ORDER BY total DESC, c_key LIMIT 5"
            .to_string(),
    ] {
        check(&mut connection, &sql, false);
    }
}

#[test]
fn a_key_that_repeats() {
    let sql = format!("{TOTALS} ORDER BY total DESC, c_key, c_name, n_name LIMIT 20");
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    create(&mut connection);
    let best: i64 = check(&mut connection, &sql, true)[0][0].parse().unwrap();
    let copy = |change: &str| format!("INSERT INTO customer SELECT {change} FROM customer WHERE c_key = {best}");
    let undo = format!("DELETE FROM customer WHERE c_key = {best} AND rowid >= {CUSTOMERS}");
    // the same row again: one group of twice the items
    connection.query(&copy("*")).unwrap();
    let doubled = check(&mut connection, &sql, false);
    assert_eq!(doubled[0][0], best.to_string());
    connection.query(&undo).unwrap();
    let single = check(&mut connection, &sql, true);
    assert_ne!(single, doubled);
    // the same key with another name: two groups
    connection.query(&copy("* REPLACE ('other' AS c_name)")).unwrap();
    let two = check(&mut connection, &sql, false);
    assert_eq!((&two[0][0], &two[1][0]), (&best.to_string(), &best.to_string()));
    connection.query(&undo).unwrap();
    check(&mut connection, &sql, true);
    // a key that an UPDATE makes equal to another
    connection
        .query(&format!(
            "UPDATE customer SET c_key = {best} WHERE c_key = {}",
            (best + 1) % CUSTOMERS as i64
        ))
        .unwrap();
    check(&mut connection, &sql, false);
    // keys that are NULL can repeat, as they join nothing
    connection
        .query(&format!(
            "UPDATE customer SET c_key = NULL WHERE c_key = {best} OR c_key = 3"
        ))
        .unwrap();
    check(&mut connection, &sql, true);
    // a second nation of a number: its customers are in two groups
    connection
        .query("INSERT INTO nation VALUES (3, 'another'), (30, 'unused')")
        .unwrap();
    check(&mut connection, &sql, false);
    connection.query("DELETE FROM nation WHERE n_name = 'another'").unwrap();
    check(&mut connection, &sql, true);
}

#[test]
fn rows_of_a_transaction() {
    let sql = format!("{TOTALS} ORDER BY total DESC, c_key, c_name LIMIT 20");
    let path = std::env::temp_dir().join(format!("late_group_columns_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&path);
    let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
    create(&mut connection);
    connection.query("CHECKPOINT").unwrap();
    let before = check(&mut connection, &sql, true);
    let add = "INSERT INTO customer SELECT * REPLACE ('other' AS c_name) FROM customer WHERE c_key % 10 = 0";
    connection.query("BEGIN").unwrap();
    assert_eq!(check(&mut connection, &sql, true), before);
    connection.query(add).unwrap();
    let within = check(&mut connection, &sql, false);
    assert_ne!(within, before);
    connection.query("ROLLBACK").unwrap();
    assert_eq!(check(&mut connection, &sql, true), before);
    connection.query("BEGIN").unwrap();
    connection.query(add).unwrap();
    connection.query("COMMIT").unwrap();
    assert_eq!(check(&mut connection, &sql, false), within);
    drop(connection);
    // from the file, where nothing is known of the rows yet
    let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
    assert_eq!(check(&mut connection, &sql, false), within);
    connection.query("DELETE FROM customer WHERE c_name = 'other'").unwrap();
    assert_eq!(check(&mut connection, &sql, true), before);
    connection.query("CHECKPOINT").unwrap();
    drop(connection);
    let mut connection = Database::open(&path, false).unwrap().connect().unwrap();
    assert_eq!(check(&mut connection, &sql, true), before);
    drop(connection);
    let _ = std::fs::remove_file(&path);
}

#[test]
fn texts_changed_in_a_transaction() {
    let sql = format!("{TOTALS} ORDER BY total DESC, c_key LIMIT 20");
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    create(&mut connection);
    let before = check(&mut connection, &sql, true);
    connection.query("BEGIN").unwrap();
    // the rows after a deleted one are in other places
    let (first, second) = (&before[0][0], &before[1][0]);
    connection
        .query(&format!("DELETE FROM customer WHERE c_key IN (0, 1, 2, {first})"))
        .unwrap();
    connection
        .query(&format!(
            "UPDATE customer SET c_name = 'changed', c_note = NULL WHERE c_key = {second}"
        ))
        .unwrap();
    let after = check(&mut connection, &sql, true);
    assert_eq!(
        (&after[0][0], after[0][1].as_str(), after[0][9].as_str()),
        (second, "changed", "NULL")
    );
    connection.query("ROLLBACK").unwrap();
    assert_eq!(check(&mut connection, &sql, true), before);
}

#[test]
fn a_prepared_query_after_another_connection_wrote() {
    let sql = format!("{TOTALS} ORDER BY total DESC, c_key, c_name LIMIT 20");
    let database = Database::open_in_memory().unwrap();
    let (mut connection, mut other) = (database.connect().unwrap(), database.connect().unwrap());
    create(&mut connection);
    connection.query(&format!("PREPARE top AS {sql}")).unwrap();
    let before = rows(&mut connection, "EXECUTE top");
    assert_eq!(before, check(&mut connection, &sql, true));
    other
        .query("INSERT INTO customer SELECT * REPLACE ('other' AS c_name) FROM customer WHERE c_key % 10 = 0")
        .unwrap();
    let after = rows(&mut connection, "EXECUTE top");
    assert_ne!(after, before);
    assert_eq!(after, check(&mut connection, &sql, false));
}

#[test]
fn tables_of_another_database_are_not_checked() {
    let sql = format!("{TOTALS} ORDER BY total DESC, c_key LIMIT 20");
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    create(&mut connection);
    connection.query("ATTACH ':memory:' AS second").unwrap();
    connection
        .query("CREATE TABLE second.customer AS FROM customer")
        .unwrap();
    // others can change them while the query runs, which has the lock of its own database alone
    check(
        &mut connection,
        &sql.replace("customer, item", "second.customer, item"),
        false,
    );
    check(&mut connection, &sql, true);
    connection.query("CREATE TABLE second.item AS FROM item").unwrap();
    connection.query("CREATE TABLE second.nation AS FROM nation").unwrap();
    connection.query("USE second").unwrap();
    check(&mut connection, &sql, true);
}

/// With `USE second` the first database is another one, by whichever way it is named, and others may change it meanwhile.
#[test]
fn the_first_database_is_not_checked_while_another_is_in_use() {
    let first = format!("{TOTALS} ORDER BY total DESC, c_key LIMIT 20");
    let sql = first.replace("customer, item", "memory.customer, item");
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    create(&mut connection);
    check(&mut connection, &sql, true);
    connection.query("ATTACH ':memory:' AS second").unwrap();
    for table in ["customer", "item", "nation"] {
        connection
            .query(&format!("CREATE TABLE second.{table} AS FROM {table}"))
            .unwrap();
    }
    connection.query("USE second").unwrap();
    check(&mut connection, &first, true);
    check(&mut connection, &sql, false);

    // each customer twice, and once again: the result is that of one or the other (two rows of a key come in any order)
    let sorted = |connection: &mut Connection| {
        let mut rows = rows(connection, &sql);
        rows.sort();
        rows
    };
    let twice = "INSERT INTO customer SELECT c_key, c_name, c_nation, c_balance, 'twice' FROM customer";
    let once = "DELETE FROM customer WHERE c_note = 'twice'";
    let mut other = database.connect().unwrap();
    let with_once = sorted(&mut connection);
    other.query(twice).unwrap();
    let with_twice = sorted(&mut connection);
    other.query(once).unwrap();
    assert_ne!(with_once, with_twice);
    assert_eq!(sorted(&mut connection), with_once);
    // (a number of rounds, so that it ends if the queries fail)
    let writer = std::thread::spawn(move || {
        for _ in 0..50 {
            other.query(twice).unwrap();
            other.query(once).unwrap();
        }
    });
    while !writer.is_finished() {
        let got = sorted(&mut connection);
        assert!(got == with_once || got == with_twice, "{got:?}");
    }
    writer.join().unwrap();
}

#[test]
fn keys_that_take_too_much_memory_to_check() {
    let sql = format!("{TOTALS} ORDER BY total DESC, c_key LIMIT 20");
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    create(&mut connection);
    check(&mut connection, &sql, true);
    connection
        .query("INSERT INTO customer VALUES (2000000000, 'far', 1, 1, 'away')")
        .unwrap();
    check(&mut connection, &sql, false);
}
