//! A filter above a window that is partitioned by a part of a date keeps the infinite dates, which have no such part.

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
fn infinite_dates_stay() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection.query("CREATE TABLE t(d DATE)").unwrap();
    connection
        .query("INSERT INTO t VALUES ('2019-01-01'), ('2020-01-01'), ('infinity')")
        .unwrap();
    for part in ["year(d)", "date_part('year', d)", "extract(year FROM d)"] {
        let mut filtered = |filter: &str| {
            let sql = format!(
                "SELECT d, n FROM (SELECT d, count(*) OVER (PARTITION BY {part}) AS n FROM t) WHERE {filter} ORDER BY d"
            );
            rows(&mut connection, &sql)
        };
        assert_eq!(filtered("d >= DATE '2020-01-01'"), ["2020-01-01|1", "infinity|1"]);
        assert_eq!(
            filtered("d <= DATE 'infinity'"),
            ["2019-01-01|1", "2020-01-01|1", "infinity|1"]
        );
        assert_eq!(filtered("d <> DATE '2020-01-01'"), ["2019-01-01|1", "infinity|1"]);
        assert_eq!(filtered("d = DATE '2020-01-01'"), ["2020-01-01|1"]);
    }
}
