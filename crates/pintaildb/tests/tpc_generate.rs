//! `dbgen(...)` and `dsdgen(...)` in a FROM clause: the scan gives no rows, and its run creates the benchmark's
//! tables and fills them, as `CALL dbgen(...)` does.

use pintaildb::{Database, Value};

fn count(connection: &mut pintaildb::Connection, sql: &str) -> Value {
    connection.query(sql).unwrap().value(0, 0)
}

#[test]
fn dbgen_in_a_from_clause_fills_the_tables() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    // the scan itself has one column and no rows
    let result = connection.query("SELECT * FROM dbgen(sf = 0.01)").unwrap();
    assert_eq!(result.names, vec!["Success"]);
    assert_eq!(result.row_count(), 0);
    // the same rows as CALL dbgen(sf = 0.01)
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM lineitem"),
        Value::bigint(60175)
    );
    assert_eq!(count(&mut connection, "SELECT count(*) FROM region"), Value::bigint(5));
    // committed: another connection sees them
    let mut other = db.connect().unwrap();
    assert_eq!(count(&mut other, "SELECT count(*) FROM orders"), Value::bigint(15000));
    // run again, it appends again (the tables are IF NOT EXISTS)
    connection.query("SELECT count(*) FROM dbgen(sf = 0.01)").unwrap();
    assert_eq!(count(&mut connection, "SELECT count(*) FROM region"), Value::bigint(10));
}

#[test]
fn dbgen_in_a_from_clause_takes_its_options() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection.query("CREATE SCHEMA tpch").unwrap();
    connection
        .query("SELECT * FROM dbgen(sf = 0, schema = 'tpch', suffix = '_x')")
        .unwrap();
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM tpch.lineitem_x"),
        Value::bigint(0)
    );
    let error = connection
        .query("SELECT * FROM dbgen(sf = 0.01, children = 2)")
        .unwrap_err();
    assert!(
        error.message.contains("Step must be defined when children are defined"),
        "{error}"
    );
    let error = connection.query("SELECT * FROM dbgen(sf = NULL)").unwrap_err();
    assert!(
        error.message.contains("Cannot use NULL as function argument"),
        "{error}"
    );
}

#[test]
fn dsdgen_in_a_from_clause_fills_the_tables() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection.query("SELECT * FROM dsdgen(sf = 0.01)").unwrap();
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM store_sales"),
        Value::bigint(28810)
    );
    // an existing table is an error, or replaced with overwrite
    assert!(connection.query("SELECT * FROM dsdgen(sf = 0)").is_err());
    connection
        .query("SELECT * FROM dsdgen(sf = 0, overwrite = true)")
        .unwrap();
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM store_sales"),
        Value::bigint(0)
    );
}

#[test]
fn dbgen_in_a_from_clause_refuses_a_read_only_database() {
    let dir = std::env::temp_dir().join(format!("pintail_tpc_generate_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let file = dir.join("read_only.db");
    {
        let db = Database::open(&file, false).unwrap();
        db.connect().unwrap().query("CREATE TABLE t (i INTEGER)").unwrap();
    }
    let db = Database::open(&file, true).unwrap();
    let error = db.connect().unwrap().query("SELECT * FROM dbgen(sf = 0)").unwrap_err();
    assert!(error.message.contains("read-only"), "{error}");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// The tables of the database that the connection is in.
fn tables(connection: &mut pintaildb::Connection) -> Value {
    count(
        connection,
        "SELECT coalesce(string_agg(table_name, ',' ORDER BY table_name), '') FROM pintaildb_tables() \
         WHERE database_name = current_database()",
    )
}

/// A `region` table, which dbgen fills last, that takes only its first rows; one is there.
const REGION: &str = "CREATE TABLE region (r_regionkey INTEGER CHECK (r_regionkey < 3 OR r_regionkey = 100), \
                      r_name VARCHAR, r_comment VARCHAR)";
const REGION_ROW: &str = "INSERT INTO region VALUES (100, 'old', 'row')";

/// Only `region` with its one row is there, and it takes others.
fn only_region_is_left(connection: &mut pintaildb::Connection) {
    assert_eq!(tables(connection), Value::varchar("region"));
    assert_eq!(
        count(connection, "SELECT max(r_name) FROM region"),
        Value::varchar("old")
    );
    assert_eq!(count(connection, "SELECT count(*) FROM region"), Value::bigint(1));
}

fn folder(name: &str) -> std::path::PathBuf {
    let dir = std::env::temp_dir().join(format!("pintail_tpc_generate_{name}_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_failed_dbgen_leaves_nothing() {
    for call in [
        "CALL dbgen(sf = 0.01)",
        "SELECT * FROM dbgen(sf = 0.01)",
        "CREATE TABLE made AS SELECT * FROM dbgen(sf = 0.01)",
        "CREATE VIEW made AS SELECT * FROM dbgen(sf = 0.01); SELECT * FROM made; ",
        "PREPARE p AS SELECT * FROM dbgen(sf = 0.01); EXECUTE p",
    ] {
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        connection.query(REGION).unwrap();
        connection.query(REGION_ROW).unwrap();
        let error = connection.query(call).unwrap_err();
        assert!(error.message.contains("CHECK constraint"), "{call}: {error}");
        connection.query("DROP VIEW IF EXISTS made").unwrap();
        only_region_is_left(&mut connection);
        only_region_is_left(&mut db.connect().unwrap());
        // nothing is in the way of the next one
        connection.query("DROP TABLE region").unwrap();
        connection.query("CALL dbgen(sf = 0.01)").unwrap();
        assert_eq!(
            count(&mut connection, "SELECT count(*) FROM lineitem"),
            Value::bigint(60175)
        );
    }
}

#[test]
fn a_query_that_fails_after_dbgen_leaves_nothing() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for query in [
        "SELECT error('after ' || count(*)) FROM dbgen(sf = 0)",
        "SELECT error('after ' || (SELECT count(*) FROM dbgen(sf = 0)))",
    ] {
        let error = connection.query(query).unwrap_err();
        assert!(error.message.contains("after 0"), "{error}");
        assert_eq!(tables(&mut connection), Value::varchar(""));
    }
}

#[test]
fn a_failed_dbgen_keeps_the_rows_of_tables_that_were_there() {
    let dir = folder("rows");
    let file = dir.join("rows.db");
    // small row groups, so that rows go to the file while the tables are filled
    let attach = format!("ATTACH '{}' AS d (ROW_GROUP_SIZE 2048)", file.display());
    let sums = "SELECT (SELECT count(*) || ' ' || sum(l_orderkey) || ' ' || max(l_comment) FROM lineitem) || ' ' || \
                (SELECT count(*) || ' ' || sum(o_totalprice) FROM orders) || ' ' || (SELECT count(*) FROM region)";
    let first;
    {
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        connection.query(&attach).unwrap();
        connection.query("USE d").unwrap();
        connection.query("CALL dbgen(sf = 0.01)").unwrap();
        connection
            .query("CREATE UNIQUE INDEX one_region ON region (r_regionkey)")
            .unwrap();
        connection.query("CHECKPOINT").unwrap();
        // and rows that are only in the log
        connection
            .query("INSERT INTO lineitem SELECT * FROM lineitem LIMIT 1000")
            .unwrap();
        first = count(&mut connection, sums);
        for call in ["CALL dbgen(sf = 0.01)", "SELECT * FROM dbgen(sf = 0.01)"] {
            let error = connection.query(call).unwrap_err();
            assert!(error.message.contains("uplicate key"), "{error}");
            assert_eq!(count(&mut connection, sums), first, "{call}");
            assert_eq!(
                count(
                    &mut connection,
                    "SELECT count(*) FROM lineitem WHERE l_orderkey <= 60000"
                ),
                Value::bigint(61175)
            );
        }
        // what comes after it is added to the same rows
        connection
            .query("INSERT INTO lineitem SELECT * FROM lineitem LIMIT 1000")
            .unwrap();
        connection
            .query("DELETE FROM lineitem WHERE rowid >= (SELECT max(rowid) - 999 FROM lineitem)")
            .unwrap();
        assert_eq!(count(&mut connection, sums), first);
    }
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection.query(&format!("ATTACH '{}' AS d", file.display())).unwrap();
    connection.query("USE d").unwrap();
    assert_eq!(count(&mut connection, sums), first);
    drop(connection);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_dsdgen_leaves_nothing_and_brings_back_what_it_replaced() {
    for call in ["CALL dsdgen", "SELECT * FROM dsdgen"] {
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        // one of the last tables is there: an error once the tables before it are made
        connection.query("CREATE TABLE web_site (i INTEGER)").unwrap();
        connection.query(&format!("{call}(sf = 0)")).unwrap_err();
        assert_eq!(tables(&mut connection), Value::varchar("web_site"));
        // one that is no table can't be replaced
        connection.query("DROP TABLE web_site").unwrap();
        connection.query("CREATE VIEW web_site AS SELECT 1").unwrap();
        connection
            .query("CREATE TABLE call_center AS SELECT 42 AS answer")
            .unwrap();
        connection
            .query(&format!("{call}(sf = 0, overwrite = true)"))
            .unwrap_err();
        assert_eq!(tables(&mut connection), Value::varchar("call_center"));
        assert_eq!(
            count(&mut connection, "SELECT answer FROM call_center"),
            Value::integer(42)
        );
    }
}

#[test]
fn an_interrupted_dbgen_leaves_nothing() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for call in ["CALL dbgen(sf = 0.1)", "SELECT * FROM dbgen(sf = 0.1)"] {
        // long enough to make the tables, too short to fill them
        connection.query("SET max_execution_time = 50").unwrap();
        connection.query(call).unwrap_err();
        connection.query("RESET max_execution_time").unwrap();
        assert_eq!(tables(&mut connection), Value::varchar(""));
    }
}

#[test]
fn a_failed_dbgen_fails_its_transaction() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection.query(REGION).unwrap();
    connection.query(REGION_ROW).unwrap();
    connection.query("BEGIN").unwrap();
    connection.query("CREATE TABLE t (i INTEGER)").unwrap();
    connection.query("CALL dbgen(sf = 0.01)").unwrap_err();
    assert!(connection.query("SELECT 1").is_err());
    connection.query("ROLLBACK").unwrap();
    only_region_is_left(&mut connection);
    // one that does not fail is rolled back and committed with it
    connection.query("DROP TABLE region").unwrap();
    for (end, regions) in [("ROLLBACK", None), ("COMMIT", Some(5))] {
        connection.query("BEGIN").unwrap();
        connection.query("CALL dbgen(sf = 0.01)").unwrap();
        connection.query(end).unwrap();
        match regions {
            None => assert_eq!(tables(&mut connection), Value::varchar("")),
            Some(rows) => assert_eq!(
                count(&mut connection, "SELECT count(*) FROM region"),
                Value::bigint(rows)
            ),
        }
    }
}

#[test]
fn dbgen_in_an_attached_database_is_a_statement_of_that_database() {
    let dir = folder("attached");
    let file = dir.join("a.db");
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection.query(&format!("ATTACH '{}' AS a", file.display())).unwrap();
    let call = "CALL dbgen(sf = 0.01, catalog = 'a')";
    let a_tables = "SELECT count(*) FROM pintaildb_tables() WHERE database_name = 'a'";
    // it fails there
    connection.query(&REGION.replace("region (", "a.region (")).unwrap();
    connection
        .query(&REGION_ROW.replace("INTO region", "INTO a.region"))
        .unwrap();
    connection.query(call).unwrap_err();
    assert_eq!(count(&mut connection, a_tables), Value::bigint(1));
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM a.region"),
        Value::bigint(1)
    );
    connection.query("DROP TABLE a.region").unwrap();
    // a transaction rolls it back
    connection.query("BEGIN").unwrap();
    connection.query(call).unwrap();
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM a.region"),
        Value::bigint(5)
    );
    connection.query("ROLLBACK").unwrap();
    assert_eq!(count(&mut connection, a_tables), Value::bigint(0));
    // done, it is durable: the files as they are now have it
    connection.query(call).unwrap();
    assert_eq!(tables(&mut connection), Value::varchar(""));
    let copy = dir.join("copy.db");
    std::fs::copy(&file, &copy).unwrap();
    let log = dir.join("a.db.wal");
    if log.exists() {
        std::fs::copy(&log, dir.join("copy.db.wal")).unwrap();
    }
    let copied = Database::open(&copy, false).unwrap();
    assert_eq!(
        count(&mut copied.connect().unwrap(), "SELECT count(*) FROM lineitem"),
        Value::bigint(60175)
    );
    let error = connection.query("CALL dbgen(sf = 0, catalog = 'nope')").unwrap_err();
    assert!(error.message.contains("Catalog \"nope\" does not exist!"), "{error}");
    drop(copied);
    drop(connection);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_failed_dbgen_leaves_nothing_in_a_file() {
    let dir = folder("file");
    let file = dir.join("f.db");
    let copy_to = |name: &str| {
        let copy = dir.join(name);
        std::fs::copy(&file, &copy).unwrap();
        let log = dir.join("f.db.wal");
        if log.exists() {
            std::fs::copy(&log, dir.join(format!("{name}.wal"))).unwrap();
        }
        copy
    };
    let mut copies = Vec::new();
    {
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        // small row groups, so that rows go to the file while the tables are filled
        connection
            .query(&format!("ATTACH '{}' AS f (ROW_GROUP_SIZE 2048)", file.display()))
            .unwrap();
        connection.query("USE f").unwrap();
        connection.query(REGION).unwrap();
        connection.query(REGION_ROW).unwrap();
        for (i, call) in ["CALL dbgen(sf = 0.01)", "SELECT * FROM dbgen(sf = 0.01)"]
            .iter()
            .enumerate()
        {
            connection.query(call).unwrap_err();
            only_region_is_left(&mut connection);
            copies.push(copy_to(&format!("failed{i}.db")));
            // nor does a commit after it write them
            connection.query("CREATE TABLE after (i INTEGER)").unwrap();
            connection.query("DROP TABLE after").unwrap();
            copies.push(copy_to(&format!("later{i}.db")));
        }
        connection.query("USE memory").unwrap();
        connection.query("DETACH f").unwrap();
    }
    copies.push(file);
    for file in copies {
        let db = Database::open(&file, false).unwrap();
        only_region_is_left(&mut db.connect().unwrap());
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_streamed_query_runs_dbgen_once() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    connection
        .query("CREATE VIEW made AS SELECT count(*) AS rows FROM dbgen(sf = 0)")
        .unwrap();
    for (runs, query) in ["SELECT * FROM dbgen(sf = 0.01)", "SELECT * FROM dbgen(sf = 0.01), made"]
        .iter()
        .enumerate()
    {
        connection.query_stream(query, |_| Ok(())).unwrap();
        assert_eq!(
            count(&mut connection, "SELECT count(*) FROM region"),
            Value::bigint(5 * (runs as i64 + 1))
        );
    }
}
