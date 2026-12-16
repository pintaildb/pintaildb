//! A Top-N over a Parquet file skips the row groups its boundary rules out, and the semi join of its late
//! materialization reads only the row groups that hold the rows it kept, by their row numbers.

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

/// Of each scan in the plan of `sql`, the row groups it scanned, and how many there are.
fn scanned(connection: &mut Connection, sql: &str) -> Vec<(usize, usize)> {
    let plan = rows(connection, &format!("EXPLAIN ANALYZE {sql}")).concat().concat();
    plan.split("Row Groups Scanned: ")
        .skip(1)
        .map(|rest| {
            let mut numbers = rest
                .split(|c: char| !c.is_ascii_digit())
                .filter(|n| !n.is_empty())
                .map(|n| n.parse().unwrap());
            (numbers.next().unwrap(), numbers.next().unwrap())
        })
        .collect()
}

const ROWS: usize = 400_000;
const GROUP: usize = 10_000;

#[test]
fn top_n_skips_row_groups_of_a_parquet_file() {
    let directory = std::env::temp_dir().join(format!("pintail-parquet-top-n-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("t.parquet");
    let file = path.to_str().unwrap();
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    // `d` falls from the first row to the last, so the first row group holds the largest values; `v` repeats
    rows(
        &mut connection,
        &format!(
            "COPY (SELECT i AS id, ({ROWS} - i)::DOUBLE AS d, i % 1000 AS v, 'x' || i AS s FROM range({ROWS}) r(i)) \
             TO '{file}' (ROW_GROUP_SIZE {GROUP})"
        ),
    );
    let groups = ROWS / GROUP;
    for threads in [1, 4] {
        rows(&mut connection, &format!("SET threads = {threads}"));
        for (order, reference) in [
            ("d DESC", "d + 0 DESC"),
            ("d ASC", "d + 0 ASC"),
            ("v DESC, id", "v + 0 DESC, id"),
        ] {
            // the late materialization: the Top-N on `d` alone, then a semi join for the other columns by row number
            let sql = |order: &str| format!("SELECT * FROM read_parquet('{file}') ORDER BY {order} LIMIT 10");
            assert_eq!(
                rows(&mut connection, &sql(order)),
                rows(&mut connection, &sql(reference)),
                "{threads} {order}"
            );
        }
        // the largest values are in the first row group: the Top-N reads it, and the semi join only it
        let plans = scanned(
            &mut connection,
            &format!("SELECT * FROM read_parquet('{file}') ORDER BY d DESC LIMIT 10"),
        );
        assert_eq!(plans.len(), 2, "{threads}: {plans:?}");
        for (read, total) in plans {
            assert_eq!(total, groups);
            assert!(read <= threads + 1, "{threads}: read {read} of {total}");
        }
    }
    // a filter on the row numbers reads the row groups that hold them
    let sql = format!(
        "SELECT count(*), min(id), max(id) FROM read_parquet('{file}', file_row_number = true) \
         WHERE file_row_number BETWEEN 25000 AND 25099"
    );
    assert_eq!(rows(&mut connection, &sql), [["100", "25000", "25099"]]);
    assert_eq!(scanned(&mut connection, &sql), [(1, groups)]);
    std::fs::remove_dir_all(&directory).ok();
}
