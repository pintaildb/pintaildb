//! A DELETE and a MERGE INTO read the columns, and of STRUCT and VARIANT columns the fields, that their conditions and
//! actions need, and leave the same rows as when they read all of both tables.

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

/// Each statement, the fields its plan says the scans read.
const STATEMENTS: &[(&str, &[&str])] = &[
    ("DELETE FROM t USING u WHERE u.v.a::BIGINT = t.i", &["v.a"]),
    (
        "DELETE FROM t USING u WHERE u.i = t.i AND u.s.p + t.s.p > 9000 RETURNING *",
        &["s.p"],
    ),
    ("DELETE FROM t WHERE i IN (SELECT v.n.m::BIGINT FROM u)", &["v.n.m"]),
    (
        "MERGE INTO t USING u ON t.i = u.v.a::BIGINT WHEN MATCHED THEN DELETE",
        &["v.a"],
    ),
    (
        "MERGE INTO t USING u ON t.i = u.i WHEN MATCHED THEN UPDATE SET x = u.v.a::BIGINT + t.s.p",
        &["v.a", "s.p"],
    ),
    // an action of each kind, with conditions, on rows of one table, the other, and both
    (
        "MERGE INTO t USING (SELECT i + 3000 AS i, v, s FROM u) u ON t.i = u.i \
         WHEN MATCHED AND u.s.p > 6000 THEN UPDATE SET x = u.s.p, y = t.s.q.r \
         WHEN MATCHED AND t.s.p % 2 = 0 THEN DELETE \
         WHEN MATCHED THEN DO NOTHING \
         WHEN NOT MATCHED BY SOURCE AND t.s.p > 50000 THEN DELETE \
         WHEN NOT MATCHED THEN INSERT (i, x, y) VALUES (u.i, u.v.a::BIGINT, u.s.q.r) RETURNING merge_action, *",
        &["s.p", "s.q.r"],
    ),
    // the column whose field is read changes
    (
        "MERGE INTO t USING u ON t.i = u.i WHEN MATCHED THEN UPDATE SET s = {'p': u.s.p + t.s.p, 'q': {'r': 'new'}}",
        &["s.p"],
    ),
    // a key, whose rows are deleted and inserted
    (
        "MERGE INTO k USING u ON k.id = u.i + 1000 WHEN MATCHED THEN UPDATE SET id = k.id + 1000000, x = k.v.a::BIGINT \
         WHEN NOT MATCHED THEN INSERT VALUES (u.i + 2000000, NULL, u.v.a::BIGINT)",
        &["v.a"],
    ),
];

/// Statements that read a column, or a field of one, only in a subquery that refers to the rows joined.
const WITH_SUBQUERIES: &[&str] = &[
    "MERGE INTO t USING u ON t.i = u.i WHEN MATCHED AND u.i < 40 THEN UPDATE SET x = (SELECT count(*) FROM range(50) r(n) \
     WHERE n < u.z)",
    "MERGE INTO t USING u ON t.i = u.i WHEN MATCHED AND u.i < 40 THEN UPDATE SET x = (SELECT u.v.a::BIGINT + t.s.p), \
     y = (SELECT u.s.q.r)",
    "MERGE INTO t USING u ON t.i = u.i WHEN MATCHED AND u.i < 40 AND EXISTS (FROM range(20) r(n) WHERE n = t.s.p) THEN \
     DELETE",
];

/// Deletes with columns that only filters read, and what their scans give to the operators above: not those columns.
const FILTERED_DELETES: &[(&str, &[&str])] = &[
    ("DELETE FROM t WHERE z % 3 = 0", &[]),
    // this filter stays above the scan, which gives it its columns
    ("DELETE FROM t WHERE s.p = 15 OR z < 5000", &["z, s.p"]),
    (
        "DELETE FROM t WHERE v.a::BIGINT > 9000 AND s.q.r LIKE '%7' RETURNING i, s, rowid",
        &[],
    ),
    ("DELETE FROM t USING u WHERE t.i = u.i AND u.s.p > 9000", &["i", "i"]),
    (
        "DELETE FROM t USING u WHERE t.i = u.i AND t.z < 7000 AND u.z > 100",
        &["i", "i"],
    ),
];

/// Deletes whose filters are read in other places: in joins, in subqueries, in a CTE, through an index.
const OTHER_DELETES: &[&str] = &[
    "DELETE FROM t USING u WHERE t.i = u.i AND t.z + u.z > 9000",
    "DELETE FROM t USING u WHERE t.i < u.i AND u.z < 60 AND t.s.p > 30",
    "DELETE FROM t WHERE i IN (SELECT i FROM u WHERE s.p > 9000) AND z < 9000",
    "DELETE FROM t WHERE NOT EXISTS (FROM u WHERE u.i = t.i AND u.s.p > t.z) RETURNING *",
    "DELETE FROM t WHERE z > (SELECT avg(z) FROM u WHERE u.s.p > 300)",
    "WITH c AS MATERIALIZED (SELECT * FROM u WHERE s.p > 300) DELETE FROM t USING c WHERE t.i = c.i AND c.z < 5000",
    "DELETE FROM t USING u, k WHERE t.i = u.i AND u.i = k.id AND k.v.a::BIGINT > 500 AND u.z < 5000",
    "DELETE FROM t WHERE rowid IN (SELECT rowid FROM t WHERE s.p > 300 ORDER BY z DESC LIMIT 50)",
    "DELETE FROM t",
    "DELETE FROM k WHERE id = 4242",
    "DELETE FROM k WHERE id > 4242 AND v.a::BIGINT % 4 = 0 RETURNING *",
];

#[test]
fn deletes_and_merges_read_the_columns_they_need_on_one_thread() {
    check(1);
}

#[test]
fn deletes_and_merges_read_the_columns_they_need_on_threads() {
    check(8);
}

/// The SQL of a DELETE's plan names the row id by its place among the columns the filters read, as C++ does, though the
/// plan that runs does not have those.
#[test]
fn the_sql_of_a_delete_keeps_the_columns_of_its_filters() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    run(
        &mut connection,
        "CREATE TABLE t AS SELECT i, i AS k FROM range(10) r(i)",
    );
    let sql = rows(&mut connection, "EXPLAIN (SQL) DELETE FROM t WHERE k = 3").concat();
    assert!(sql.contains("r0.rowid AS c1"), "{sql}");
    let plan = rows(&mut connection, "EXPLAIN DELETE FROM t WHERE k = 3").concat();
    assert!(!plan.contains("Projections"), "{plan}");
}

fn check(threads: usize) {
    let directory = std::env::temp_dir().join(format!(
        "pintaildb-delete-merge-extracts-{threads}-{}",
        std::process::id()
    ));
    std::fs::create_dir_all(&directory).unwrap();
    let file = directory.join("source.db");
    let _ = std::fs::remove_file(&file);
    let columns = "CASE WHEN i % 11 = 0 THEN NULL WHEN i % 5 = 0 THEN {'b': 'only'}::VARIANT \
                   ELSE {'a': i, 'b': 'x' || i, 'n': {'m': i * 2}}::VARIANT END AS v, \
                   CASE WHEN i % 7 = 0 THEN NULL ELSE {'p': i * 3, 'q': {'r': 's' || i}} END AS s, 0::BIGINT AS x, '' AS y, i AS z, 'never read' AS unread";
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
    let subqueries = WITH_SUBQUERIES.iter().map(|statement| (*statement, &[][..]));
    let others = OTHER_DELETES.iter().map(|statement| (*statement, &[][..]));
    let filtered = FILTERED_DELETES.iter().map(|(statement, _)| (*statement, &[][..]));
    let statements = STATEMENTS
        .iter()
        .copied()
        .chain(subqueries)
        .chain(others)
        .chain(filtered);
    for (statement, fields) in statements {
        let table = if statement.starts_with("MERGE INTO k") || statement.starts_with("DELETE FROM k") {
            "k"
        } else {
            "t"
        };
        let updated = |optimizers: &str| {
            // the rows are read from the file each time, which a statement before this one would have loaded
            let mut connection = open();
            run(&mut connection, &format!("SET threads = {threads}"));
            run(&mut connection, &format!("SET disabled_optimizers = '{optimizers}'"));
            if optimizers.is_empty() {
                let plan = rows(&mut connection, &format!("EXPLAIN {statement}")).concat();
                for field in fields {
                    assert!(plan.contains(field), "{statement} does not read {field}:\n{plan}");
                }
                if !fields.is_empty() {
                    assert!(
                        !plan.contains("_extract("),
                        "{statement} extracts above the scan:\n{plan}"
                    );
                }
                if let Some((_, expected)) = FILTERED_DELETES.iter().find(|(filtered, _)| *filtered == statement) {
                    let delete = plan.find("Delete").expect("the plan has the delete");
                    let given: Vec<&str> = plan[delete..]
                        .split("Projections: ")
                        .skip(1)
                        .map(|rest| rest.split('│').next().unwrap().trim())
                        .collect();
                    assert_eq!(given, *expected, "{statement}:\n{plan}");
                }
                if !statement.contains("RETURNING") {
                    assert!(
                        !plan.contains("unread"),
                        "{statement} reads a column it does not need:\n{plan}"
                    );
                }
            }
            run(&mut connection, "BEGIN");
            let mut returned = rows(&mut connection, statement);
            returned.sort();
            let result = rows(
                &mut connection,
                &format!("SELECT count(*), sum(hash({table}::VARCHAR)::HUGEINT) FROM {table}"),
            );
            run(&mut connection, "ROLLBACK");
            (returned, result)
        };
        let whole = updated("unused_columns");
        assert!(
            updated("") == whole,
            "{statement} on {threads} threads leaves other rows"
        );
    }
    let _ = std::fs::remove_dir_all(&directory);
}
