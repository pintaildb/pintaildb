//! What a window keeps in memory counts against the memory limit, as C++'s does: `pintaildb_memory()` shows it as
//! `WINDOW` while the rows leave, and nothing once the query is done.

use pintaildb::{Connection, Database};

const ROWS: usize = 500_000;

/// The bytes of windows, in memory and as if they were in a temporary file.
fn held(connection: &mut Connection) -> usize {
    let sql = "SELECT memory_usage_bytes + temporary_storage_bytes FROM pintaildb_memory() WHERE tag = 'WINDOW'";
    let result = connection.query(sql).unwrap();
    result.value(0, 0).try_to_string().unwrap().parse().unwrap()
}

#[test]
fn the_rows_of_a_window_count_while_they_leave() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let mut other = db.connect().unwrap();
    for (threads, limit) in [(1, "4GB"), (4, "4GB"), (4, "5MB")] {
        connection.query(&format!("SET threads = {threads}")).unwrap();
        connection.query(&format!("SET memory_limit = '{limit}'")).unwrap();
        assert_eq!(held(&mut other), 0);
        let (mut most, mut calls) = (0, 0);
        connection
            .query_stream(
                &format!(
                    "SELECT i, row_number() OVER (PARTITION BY i % 1000 ORDER BY i DESC) AS r FROM range({ROWS}) t(i)"
                ),
                |_| {
                    calls += 1;
                    if calls % 50 == 1 {
                        most = most.max(held(&mut other));
                    }
                    Ok(())
                },
            )
            .unwrap();
        // the number, its place in the order and the result
        let least = ROWS * 24;
        assert!(
            (least..3 * least).contains(&most),
            "{threads} threads, {limit}: {most} bytes"
        );
        assert_eq!(held(&mut other), 0, "{threads} threads, {limit}");
    }
}
