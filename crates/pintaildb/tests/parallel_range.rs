//! `range` and `generate_series` make their values on threads, a morsel each, and give them in order.

use pintaildb::{Connection, Database};

fn value(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|error| panic!("{sql}: {error}"));
    result.collection.get_value(0, 0).unwrap().try_to_string().unwrap()
}

#[test]
fn ranges_on_threads_give_their_values_in_order() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    connection.query("SET threads = 8").unwrap();
    // rows that aren't where `range` would have put them, in the result and in a table made of it
    let out_of_place = "SELECT count(*) FROM (SELECT i, row_number() OVER () - 1 AS n FROM range(1000003) r(i)) \
                        WHERE i <> n";
    assert_eq!(value(&mut connection, out_of_place), "0");
    connection
        .query("CREATE TABLE t AS SELECT i FROM generate_series(7, 3000007, 3) g(i)")
        .unwrap();
    assert_eq!(
        value(&mut connection, "SELECT count(*) FROM t WHERE i <> 7 + 3 * rowid"),
        "0"
    );
    assert_eq!(value(&mut connection, "SELECT count(*) FROM t"), "1000001");
    assert_eq!(
        value(&mut connection, "SELECT sum(i) FROM range(300000, -300000, -1) r(i)"),
        "300000"
    );
    assert_eq!(
        value(
            &mut connection,
            "SELECT i FROM range(10, 2000010, 2) r(i) LIMIT 1 OFFSET 300000"
        ),
        "600010"
    );
}
