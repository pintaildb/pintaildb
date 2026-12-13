//! A long `IN` list on a column of a Parquet file becomes a MARK join, and the scan still gets the list as an
//! optional filter, so that it reads only the row groups whose statistics (or row numbers) can hold its values.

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

fn plan(connection: &mut Connection, sql: &str) -> String {
    rows(connection, &format!("EXPLAIN ANALYZE {sql}")).concat().concat()
}

/// Of each scan in the plan of `sql`, the row groups it scanned, and how many there are.
fn scanned(connection: &mut Connection, sql: &str) -> Vec<(usize, usize)> {
    plan(connection, sql)
        .split("Row Groups Scanned: ")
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
fn long_in_list_prunes_row_groups_of_a_parquet_file() {
    let directory = std::env::temp_dir().join(format!("pintail-parquet-in-list-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("t.parquet");
    let file = path.to_str().unwrap();
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    rows(
        &mut connection,
        &format!("COPY (SELECT i AS id, 'x' || i AS s FROM range({ROWS}) r(i)) TO '{file}' (ROW_GROUP_SIZE {GROUP})"),
    );
    let groups = ROWS / GROUP;
    // ten values in four row groups, far from one another, so not a range
    let values = "15, 17, 25003, 25009, 150000, 150001, 150100, 399990, 399991, 399999";
    for column in ["id", "file_row_number"] {
        let sql = format!(
            "SELECT count(*), count(DISTINCT s), sum(id) FROM read_parquet('{file}', file_row_number = true) \
             WHERE {column} IN ({values})"
        );
        assert_eq!(rows(&mut connection, &sql), [["10", "10", "1700125"]], "{column}");
        let text = plan(&mut connection, &sql);
        assert!(text.contains("MARK"), "{column}: the IN is a MARK join\n{text}");
        assert!(text.contains("optional:"), "{column}: the scan has the IN\n{text}");
        assert_eq!(scanned(&mut connection, &sql), [(4, groups)], "{column}");
    }
    // `SELECT *` too, the shape a Top-N's late materialization fetches with
    let sql =
        format!("SELECT * FROM read_parquet('{file}', file_row_number = true) WHERE file_row_number IN ({values})");
    assert_eq!(rows(&mut connection, &sql).len(), 10);
    assert_eq!(scanned(&mut connection, &sql), [(4, groups)]);
    // with another filter on the scan, which goes below the join and into the scan as well
    let sql = format!("SELECT count(*) FROM read_parquet('{file}') WHERE id IN ({values}) AND s <> 'x15'");
    assert_eq!(rows(&mut connection, &sql), [["9"]]);
    assert_eq!(scanned(&mut connection, &sql), [(4, groups)]);
    std::fs::remove_dir_all(&directory).ok();
}
