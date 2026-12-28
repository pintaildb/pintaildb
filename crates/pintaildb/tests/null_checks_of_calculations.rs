//! A check for NULL does not compute what cannot be NULL, and a NULL in a BETWEEN does not compute the bounds.

use pintaildb::{Connection, Database};

/// The rows of `sql`, each with its values between bars.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            let values: Vec<String> = (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect();
            values.join("|")
        })
        .collect()
}

#[test]
fn calculations_that_overflow() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE t(c INTEGER, v VARCHAR)",
        "INSERT INTO t VALUES (2000000000, 'a'), (1, 'b')",
    ] {
        connection.query(sql).unwrap();
    }
    for (sql, expected) in [
        ("SELECT 2147483647 + 1 IS NOT NULL", "true"),
        ("SELECT count(*) FROM t WHERE c * 1000 IS NOT NULL", "2"),
        ("SELECT count(*) FROM t WHERE c * 1000 IS NULL", "0"),
        (
            "SELECT count(*) FROM t WHERE NOT (NULL::INTEGER BETWEEN c * 1000 AND 1)",
            "0",
        ),
        (
            "SELECT count(*) FROM t WHERE NULL NOT BETWEEN c * 1000 AND c * 1000",
            "0",
        ),
        (
            "SELECT count(*) FROM t WHERE (NULL BETWEEN c * 1000 AND 1) IS NULL",
            "2",
        ),
    ] {
        assert_eq!(rows(&mut connection, sql), [expected], "{sql}");
    }
    connection.query("INSERT INTO t VALUES (NULL, NULL)").unwrap();
    assert!(
        connection
            .query("SELECT count(*) FROM t WHERE c * 1000 IS NULL")
            .is_err()
    );
    assert!(
        connection
            .query("SELECT count(*) FROM t WHERE 5 BETWEEN c * 1000 AND 10")
            .is_err()
    );
}
