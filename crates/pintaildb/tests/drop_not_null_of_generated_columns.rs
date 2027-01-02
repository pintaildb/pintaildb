//! `DROP NOT NULL` of a column that can't have the constraint changes nothing.

use pintaildb::Database;

#[test]
fn drop_not_null_of_a_generated_column_is_no_error() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for sql in [
        "CREATE TABLE t (g AS (j + 1), j INTEGER NOT NULL)",
        "INSERT INTO t VALUES (1)",
        "ALTER TABLE t ALTER COLUMN g DROP NOT NULL",
    ] {
        connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    }
    assert!(connection.query("INSERT INTO t VALUES (NULL)").is_err());
    connection.query("ALTER TABLE t ALTER COLUMN j DROP NOT NULL").unwrap();
    connection.query("INSERT INTO t VALUES (NULL)").unwrap();
    assert!(
        connection
            .query("ALTER TABLE t ALTER COLUMN nothing DROP NOT NULL")
            .is_err()
    );
}
