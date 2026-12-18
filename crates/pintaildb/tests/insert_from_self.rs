//! `INSERT INTO t` of a query that reads `t` inserts what the table held when the statement started, not the rows it
//! adds itself: of a table still in its file, whose scan runs while the appended rows come after those of the file.

use pintaildb::{Connection, Database};

const ROWS: i64 = 600_000;

fn numbers(connection: &mut Connection, sql: &str) -> Vec<i64> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.column_count())
        .map(|column| result.value(column, 0).try_to_string().unwrap().parse().unwrap())
        .collect()
}

/// Runs `body` on a table `t` of `ROWS` rows that nothing has read from its file yet, at 1 and at 8 threads.
fn on_stored_table(name: &str, body: impl Fn(&mut Connection)) {
    let query = format!("SELECT i, (i % 7)::TINYINT AS k FROM range({ROWS}) r(i)");
    on_stored_table_of(name, &query, body);
}

/// [`on_stored_table`] of a table `t` with the rows of `query`.
fn on_stored_table_of(name: &str, query: &str, body: impl Fn(&mut Connection)) {
    let directory = std::env::temp_dir().join(format!("pintaildb-insert-self-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    for threads in [1, 8] {
        let path = directory.join(format!("{threads}.db"));
        let _ = std::fs::remove_file(&path);
        {
            let db = Database::open(&path, false).unwrap();
            let mut connection = db.connect().unwrap();
            connection.query(&format!("CREATE TABLE t AS {query}")).unwrap();
            connection.query("CHECKPOINT").unwrap();
        }
        let db = Database::open(&path, false).unwrap();
        let mut connection = db.connect().unwrap();
        connection.query(&format!("SET threads = {threads}")).unwrap();
        body(&mut connection);
    }
    let _ = std::fs::remove_dir_all(&directory);
}

/// The rows that have `k = 9`, which only the INSERTs of these tests give, and the sum of their `i`.
const INSERTED: &str = "SELECT count(*), coalesce(sum(i), 0)::BIGINT FROM t WHERE k = 9";

#[test]
fn a_filtered_self_insert_reads_the_rows_from_before_it() {
    on_stored_table("filtered", |connection| {
        connection
            .query("INSERT INTO t SELECT * FROM t WHERE i < 5000")
            .unwrap();
        assert_eq!(numbers(connection, "SELECT count(*) FROM t"), [ROWS + 5000]);
        // again, with rows after those of the file, and a filter that the rows it adds pass too
        connection
            .query("INSERT INTO t SELECT i, 9 FROM t WHERE i >= 0")
            .unwrap();
        let count = ROWS + 5000;
        let sum = ROWS * (ROWS - 1) / 2 + 5000 * 4999 / 2;
        assert_eq!(numbers(connection, INSERTED), [count, sum]);
    });
}

#[test]
fn an_unfiltered_self_insert_reads_the_rows_from_before_it() {
    on_stored_table("unfiltered", |connection| {
        connection.query("INSERT INTO t SELECT i, 9 FROM t").unwrap();
        assert_eq!(numbers(connection, INSERTED), [ROWS, ROWS * (ROWS - 1) / 2]);
        connection.query("INSERT INTO t SELECT * FROM t").unwrap();
        assert_eq!(numbers(connection, "SELECT count(*) FROM t"), [4 * ROWS]);
    });
}

#[test]
fn a_self_insert_in_a_transaction_reads_what_the_transaction_did_before_it() {
    on_stored_table("transaction", |connection| {
        connection.query("BEGIN").unwrap();
        connection.query("DELETE FROM t WHERE i % 3 = 0").unwrap();
        connection
            .query("INSERT INTO t SELECT i + 1000000, 1 FROM range(300000) r(i)")
            .unwrap();
        connection
            .query("INSERT INTO t SELECT i, 9 FROM t WHERE i % 2 = 0")
            .unwrap();
        // the even ones of the file not divisible by 3, and of the rows the transaction added
        let of_file = (0..ROWS).filter(|i| i % 3 != 0 && i % 2 == 0);
        let added = (1_000_000..1_300_000).filter(|i| i % 2 == 0);
        let kept: Vec<i64> = of_file.chain(added).collect();
        let expected = [kept.len() as i64, kept.iter().sum()];
        assert_eq!(numbers(connection, INSERTED), expected);
        connection.query("COMMIT").unwrap();
        assert_eq!(numbers(connection, INSERTED), expected);
        // rolled back, nothing stays of it
        connection.query("BEGIN").unwrap();
        connection.query("INSERT INTO t SELECT * FROM t WHERE k = 9").unwrap();
        assert_eq!(numbers(connection, INSERTED), [2 * expected[0], 2 * expected[1]]);
        connection.query("ROLLBACK").unwrap();
        assert_eq!(numbers(connection, INSERTED), expected);
    });
}

/// A scan marks the VARIANTs of a row group that is stored shredded as such, which it has to ask of the rows it started
/// with: here four row groups in the file and the transaction's rows after them, whose last group the INSERT adds to
/// and writes out of memory while the scan is still to read it. The plan of an INSERT extracts fields above the scan
/// for now; if they come to be pushed into it, the query of fields alone reads them by row group, apart from the column.
#[test]
fn a_self_insert_of_a_variant_and_its_field_reads_the_rows_from_before_it() {
    const STORED: i64 = 4 * 122_880;
    const ADDED: i64 = 130_000;
    let rows = |from: i64, to: i64| {
        format!(
            "SELECT i, (i % 7)::TINYINT AS k, {{'a': i, 'b': 'x' || i}}::VARIANT AS v FROM range({from}, {to}) r(i)"
        )
    };
    // of the rows inserted: how many, the sum of their `i`, and how many have another `i` in their VARIANT
    let inserted = "SELECT count(*), sum(i)::BIGINT, count(*) FILTER (WHERE v.a::BIGINT IS DISTINCT FROM i \
                    OR v.b::VARCHAR IS DISTINCT FROM 'x' || i) FROM t WHERE k = 9";
    let total = STORED + ADDED;
    on_stored_table_of("variant", &rows(0, STORED), |connection| {
        for (select, expected) in [
            // only the fields
            (
                "SELECT v.a::BIGINT, 9, {'a': v.a::BIGINT, 'b': v.b::VARCHAR}::VARIANT FROM t",
                [total, total * (total - 1) / 2, 0],
            ),
            ("SELECT i, 9, v FROM t", [total, total * (total - 1) / 2, 0]),
            (
                "SELECT v.a::BIGINT, 9, v FROM t WHERE i >= 1000",
                [total - 1000, total * (total - 1) / 2 - 1000 * 999 / 2, 0],
            ),
        ] {
            connection.query("BEGIN").unwrap();
            connection
                .query(&format!("INSERT INTO t {}", rows(STORED, total)))
                .unwrap();
            connection.query(&format!("INSERT INTO t {select}")).unwrap();
            assert_eq!(numbers(connection, inserted), expected, "{select}");
            connection.query("ROLLBACK").unwrap();
            assert_eq!(numbers(connection, "SELECT count(*) FROM t"), [STORED]);
        }
    });
}
