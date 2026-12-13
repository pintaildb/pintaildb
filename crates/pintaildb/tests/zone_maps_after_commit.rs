//! A commit that replaces a table's rows says nothing of which moved; a write after it says only what it did itself.
//! The zone maps scans skip vectors by must not outlive the commit: here a scan skipped the vector that, after the
//! deletes moved rows forward, held a row it wanted.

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
fn zones_of_rows_moved_by_a_commit_are_not_kept() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    for append_after_commit in [true, false] {
        rows(
            &mut connection,
            "CREATE OR REPLACE TABLE c AS SELECT i AS id, i AS o FROM range(20000) r(i)",
        );
        // the zones of every vector, as they are before the deletes
        rows(&mut connection, "SELECT count(*) FROM c WHERE id > 7 AND o > 7");
        rows(&mut connection, "BEGIN");
        rows(&mut connection, "DELETE FROM c WHERE o < 1000 AND o % 3 = 0");
        rows(&mut connection, "COMMIT");
        if append_after_commit {
            rows(
                &mut connection,
                "INSERT INTO c SELECT i, i FROM range(0, 1000) r(i) WHERE i % 3 = 0",
            );
        }
        let expected = rows(
            &mut connection,
            "SELECT count(*), string_agg(o::VARCHAR, ',' ORDER BY o) FROM c WHERE (o + 0) % 4096 = 5",
        );
        assert_eq!(expected[0][1], "5,4101,8197,12293,16389");
        assert_eq!(
            rows(
                &mut connection,
                "SELECT count(*), string_agg(o::VARCHAR, ',' ORDER BY o) FROM c WHERE o % 4096 = 5"
            ),
            expected,
            "append after commit: {append_after_commit}"
        );
        assert_eq!(
            rows(&mut connection, "SELECT count(*) FROM c WHERE o BETWEEN 4000 AND 4200"),
            vec![vec!["201".to_string()]]
        );
    }
}
