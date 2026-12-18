//! An UPDATE reads the fields of STRUCT and VARIANT columns that it needs, not the columns whole, as a SELECT does, and
//! leaves the same rows as when it reads them whole: of columns it changes in place, and of those it moves rows for.

use pintaildb::{Connection, Database};

fn run(connection: &mut Connection, sql: &str) {
    connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The rows of `sql`, the values of each separated by `|`.
fn rows(connection: &mut Connection, sql: &str) -> Vec<String> {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    (0..result.row_count())
        .map(|row| {
            (0..result.column_count())
                .map(|column| result.value(column, row).try_to_string().unwrap())
                .collect::<Vec<_>>()
                .join("|")
        })
        .collect()
}

/// Each UPDATE, and the fields its plan says the scans read.
const UPDATES: &[(&str, &[&str])] = &[
    ("UPDATE t SET x = v.a::BIGINT", &["v.a"]),
    // filters of the scan on a column whose field the UPDATE reads, and on another
    (
        "UPDATE t SET x = v.n.m::BIGINT + s.p WHERE s.p < 6000 AND i % 3 = 1",
        &["v.n.m", "s.p"],
    ),
    ("UPDATE t SET x = u.v.a::BIGINT FROM u WHERE u.i = t.i", &["v.a"]),
    ("UPDATE t SET x = t.s.p + u.s.p FROM u WHERE u.s.p = t.s.p", &["s.p"]),
    // the column itself changes, from a field of it: the rows move to the end
    ("UPDATE t SET s = {'p': s.p + 1, 'q': {'r': s.q.r}}", &["s.p", "s.q.r"]),
    ("UPDATE t SET v = v.n WHERE i % 2 = 0", &["v.n"]),
    // the key changes: rows are deleted and inserted
    ("UPDATE k SET id = id + 1000000, x = v.a::BIGINT", &["v.a"]),
    // the rows go out whole, those columns too
    (
        "UPDATE t SET x = v.a::BIGINT, y = s.q.r WHERE i < 5000 RETURNING i, x, y, v, s",
        &["v.a", "s.q.r"],
    ),
];

#[test]
fn an_update_reads_the_fields_it_needs_on_one_thread() {
    check(1);
}

#[test]
fn an_update_reads_the_fields_it_needs_on_threads() {
    check(8);
}

fn check(threads: usize) {
    let directory = std::env::temp_dir().join(format!("pintaildb-update-extracts-{threads}-{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("source.db");
    let _ = std::fs::remove_file(&file);
    let columns = "CASE WHEN i % 11 = 0 THEN NULL WHEN i % 5 = 0 THEN {'b': 'only'}::VARIANT \
                   ELSE {'a': i, 'b': 'x' || i, 'n': {'m': i * 2}}::VARIANT END AS v, \
                   CASE WHEN i % 7 = 0 THEN NULL ELSE {'p': i * 3, 'q': {'r': 's' || i}} END AS s, 0::BIGINT AS x, '' AS y";
    // threads only scan tables of more rows than a few vectors have
    let rows_of_t = if threads > 1 { 70_000 } else { 20_000 };
    // row groups of few rows, for a table of several to be updated in little time
    let attach = format!("ATTACH '{}' AS f (ROW_GROUP_SIZE 4096)", file.display());
    let open = || {
        let db = Database::open_in_memory().unwrap();
        let mut connection = db.connect().unwrap();
        run(&mut connection, &attach);
        run(&mut connection, "USE f");
        connection
    };
    {
        let mut connection = open();
        // row groups that are full, and a last one that is not
        run(
            &mut connection,
            &format!("CREATE TABLE t AS SELECT i, {columns} FROM range({rows_of_t}) r(i)"),
        );
        run(
            &mut connection,
            &format!("CREATE TABLE u AS SELECT i, {columns} FROM range(0, 10000, 2) r(i)"),
        );
        run(
            &mut connection,
            "CREATE TABLE k(id BIGINT PRIMARY KEY, v VARIANT, x BIGINT)",
        );
        run(&mut connection, "INSERT INTO k SELECT i, v, x FROM u");
        run(&mut connection, "CHECKPOINT");
    }
    for (update, fields) in UPDATES {
        let table = if update.starts_with("UPDATE k") { "k" } else { "t" };
        let mut updated = |optimizers: &str| {
            // the rows are read from the file each time, which an UPDATE before this one would have loaded
            let mut connection = open();
            run(&mut connection, &format!("SET threads = {threads}"));
            run(&mut connection, &format!("SET disabled_optimizers = '{optimizers}'"));
            if optimizers.is_empty() {
                let plan = rows(&mut connection, &format!("EXPLAIN {update}")).concat();
                for field in *fields {
                    assert!(plan.contains(field), "{update} does not read {field}:\n{plan}");
                }
                assert!(!plan.contains("_extract("), "{update} extracts above the scan:\n{plan}");
            }
            run(&mut connection, "BEGIN");
            let mut returned = rows(&mut connection, update);
            returned.sort();
            let result = rows(
                &mut connection,
                &format!("SELECT count(*), sum(hash({table}::VARCHAR)::HUGEINT) FROM {table}"),
            );
            run(&mut connection, "ROLLBACK");
            (returned, result)
        };
        let whole = updated("unused_columns");
        assert!(updated("") == whole, "{update} on {threads} threads leaves other rows");
    }
    let _ = std::fs::remove_dir_all(&directory);
}
