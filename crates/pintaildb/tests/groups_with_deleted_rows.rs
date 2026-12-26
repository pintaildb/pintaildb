//! A filter skips the row groups of a file that it rules out also where rows of them were deleted, and no row that
//! matches is lost: whatever was deleted, changed and added, before and after a checkpoint, in a transaction, from
//! another connection, on one thread and on several.

use pintaildb::{Connection, Database};

const GROUP: i64 = 8192;
/// Enough for a scan on several threads.
const GROUPS: i64 = 10;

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

/// How many row groups a query reads, and of how many.
fn scanned(connection: &mut Connection, sql: &str) -> (usize, usize) {
    let plan = rows(connection, &format!("EXPLAIN ANALYZE {sql}")).concat().concat();
    // the statistics of the table can rule out a filter before there is a scan
    let Some((_, rest)) = plan.split_once("Row Groups Scanned: ") else {
        assert!(plan.contains("Empty Result"), "no scan of row groups: {sql}\n{plan}");
        return (0, 0);
    };
    let mut numbers = rest.split(|c: char| !c.is_ascii_digit()).filter(|n| !n.is_empty());
    let mut next = || numbers.next().unwrap().parse().unwrap();
    (next(), next())
}

/// The columns of row `i`: numbers and texts that grow with the row group, some with NULLs or cut in the statistics,
/// nested ones, and one that says nothing of the row group.
fn columns() -> String {
    format!(
        "i, i // {GROUP} AS g, i % 100 AS every, (i * 3)::DOUBLE / 4 AS d, \
         CASE WHEN i // {GROUP} % 3 = 1 THEN NULL WHEN i % 7 = 0 THEN NULL ELSE i::INTEGER END AS n, \
         chr((97 + i // {GROUP})::INTEGER) || i AS s, \
         chr((97 + i // {GROUP})::INTEGER) || ' a text that is longer than what statistics keep ' || i AS long, \
         DATE '2000-01-01' + (i // 10)::INTEGER AS day, \
         CASE WHEN i % 11 = 0 THEN NULL ELSE [i, i + 1, i + 2][:i % 4] END AS l, \
         array_value(i, i + 5) AS a, MAP {{1: i, 2: i + 7}} AS m, {{'x': i, 'y': i % 5}} AS st"
    )
}

fn filters() -> Vec<String> {
    let at = 3 * GROUP + 17;
    let (from, to) = (5 * GROUP - 10, 5 * GROUP + 10);
    [
        format!("i = {at}"),
        format!("i BETWEEN {from} AND {to}"),
        format!("i IN ({at}, {}, -5)", 7 * GROUP),
        format!("i < {GROUP} OR i > {}", 8 * GROUP),
        "i < 0".into(),
        "i >= 1000000".into(),
        format!("d > {}", 7 * GROUP),
        format!("n = {}", 3 * GROUP + 18),
        "n IS NULL".into(),
        format!("n IS NOT NULL AND i < {}", 3 * GROUP),
        "s = 'd24593'".into(),
        "s LIKE 'e%'".into(),
        "long >= 'i a text'".into(),
        format!("day = DATE '2000-01-01' + {}", at / 10),
        "every = 200".into(),
        "every = 3".into(),
        format!("list_contains(l, {at})"),
        "list_contains(l, -1)".into(),
        format!("l[1] = {at}"),
        "len(l) = 3".into(),
        "l IS NULL".into(),
        format!("a[2] < {GROUP}"),
        format!("list_contains(map_values(m), {at})"),
        format!("st.x = {at}"),
        format!("rowid = {at}"),
        format!("rowid BETWEEN {from} AND {to}"),
        format!("rowid > {} AND every = 5", 9 * GROUP),
        "note = 'changed'".into(),
        "note IS NULL".into(),
    ]
    .into()
}

fn check(what: &str, connection: &mut Connection) {
    for threads in [1, 8] {
        rows(connection, &format!("SET threads = {threads}"));
        for filter in filters() {
            // the condition of an aggregate skips nothing
            let expected = rows(
                connection,
                &format!("SELECT count(*) FILTER ({filter}), sum(i) FILTER ({filter}) FROM t"),
            );
            let sql = format!("SELECT count(*), sum(i) FROM t WHERE {filter}");
            assert_eq!(rows(connection, &sql), expected, "{what}, {threads} threads: {sql}");
            // rows that go out one by one, with their ids
            let found = rows(connection, &format!("SELECT rowid, i FROM t WHERE {filter}"));
            assert_eq!(
                found.len().to_string(),
                expected[0][0],
                "{what}, {threads} threads: {sql}"
            );
        }
        for (filter, order) in [
            ("i % 3 = 1", "i DESC"),
            ("every > 5", "i"),
            ("every != 7", "d DESC"),
            ("true", "i DESC"),
        ] {
            let top = format!("SELECT i FROM t WHERE {filter} ORDER BY {order} LIMIT 5");
            // sorted whole: no boundary for the scan
            let all = format!("SELECT i FROM t WHERE {filter} ORDER BY {order}");
            let expected: Vec<_> = rows(connection, &all).into_iter().take(5).collect();
            assert_eq!(rows(connection, &top), expected, "{what}, {threads} threads: {top}");
        }
    }
}

/// With every row group in the file, and rows of each deleted, filters by its bounds read few of them.
fn check_groups(what: &str, connection: &mut Connection, groups: usize) {
    let at = 3 * GROUP + 17;
    for threads in [1, 8] {
        rows(connection, &format!("SET threads = {threads}"));
        for (filter, most) in [
            (format!("i = {at}"), 1),
            (format!("i BETWEEN {} AND {}", 5 * GROUP - 10, 5 * GROUP + 10), 2),
            (format!("d > {}", (9 * GROUP) as f64 * 0.75), 1),
            ("s = 'd24593'".into(), 1),
            ("every = 200".into(), 0),
            (format!("list_contains(l, {at})"), 1),
            ("list_contains(l, -1)".into(), 0),
            (format!("a[2] < {GROUP}"), 1),
            (format!("list_contains(map_values(m), {at})"), 1),
            (format!("rowid = {at}"), 1),
            ("every = 3".into(), groups),
        ] {
            let sql = format!("SELECT count(*), sum(i) FROM t WHERE {filter}");
            let (read, of) = scanned(connection, &sql);
            assert!(
                of == groups || of == 0,
                "{what}, {threads} threads: {sql} has {of} row groups"
            );
            assert!(
                read <= most,
                "{what}, {threads} threads: {sql} reads {read} of {of} row groups"
            );
        }
    }
}

#[test]
fn filters_skip_groups_with_deleted_rows_and_lose_no_row() {
    let directory = std::env::temp_dir().join(format!("pintail_deleted_groups_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("t.db").display().to_string();
    let open = || {
        let _ = std::fs::remove_file(&path);
        let database = Database::open_in_memory().unwrap();
        let mut connection = database.connect().unwrap();
        // the deleted rows stay in their row groups
        rows(&mut connection, "SET GLOBAL max_vacuum_tasks = 0");
        rows(
            &mut connection,
            &format!("ATTACH '{path}' AS f (ROW_GROUP_SIZE {GROUP})"),
        );
        rows(&mut connection, "USE f");
        (database, connection)
    };
    for seed in 0..3 {
        let (database, mut connection) = open();
        let connection = &mut connection;
        let what = |step: &str| format!("seed {seed}, {step}");
        rows(
            connection,
            &format!(
                "CREATE TABLE t AS SELECT {}, NULL::VARCHAR AS note FROM range({}) r(i)",
                columns(),
                GROUPS * GROUP
            ),
        );
        rows(connection, "CHECKPOINT");
        let mut other = database.connect().unwrap();
        rows(&mut other, "USE f");

        // few rows of each row group, or many
        let rate = [500, 10, 2][seed];
        rows(connection, "BEGIN");
        rows(
            connection,
            &format!("DELETE FROM t WHERE hash(i + {seed}) % {rate} = 0"),
        );
        check(&what("deleted in a transaction"), connection);
        check(&what("deleted by another"), &mut other);
        rows(connection, "COMMIT");
        check(&what("deleted"), connection);
        check(&what("deleted by another before"), &mut other);
        check_groups(&what("deleted"), connection, GROUPS as usize);
        rows(connection, "CHECKPOINT");
        check(&what("deleted, after a checkpoint"), connection);
        check_groups(&what("deleted, after a checkpoint"), connection, GROUPS as usize);

        // values outside of the bounds of the row group in the file, in one column and in nested ones
        rows(
            connection,
            &format!("UPDATE t SET note = 'changed', i = i + 1000000 WHERE g = 4 AND hash(i + {seed}) % 100 < 3"),
        );
        rows(
            connection,
            &format!("UPDATE t SET l = [-1], every = 200 WHERE g IN (2, 6) AND hash(i + {seed}) % 100 > 97"),
        );
        check(&what("updated"), connection);
        // rows of all kinds after the others, and some of them deleted
        rows(connection, "BEGIN");
        rows(
            connection,
            &format!(
                "INSERT INTO t SELECT {}, 'new' FROM range({}, {}) r(i)",
                columns(),
                2 * GROUP,
                5 * GROUP + 99
            ),
        );
        rows(
            connection,
            &format!("DELETE FROM t WHERE hash(i + 7 + {seed}) % 50 = 0"),
        );
        check(&what("added in a transaction"), connection);
        check(&what("added by another"), &mut other);
        rows(connection, "COMMIT");
        check(&what("added"), connection);
        rows(connection, "CHECKPOINT");
        check(&what("added, after a checkpoint"), connection);

        // whole row groups, the first and last rows of others
        rows(
            connection,
            &format!("DELETE FROM t WHERE g = 7 OR i % {GROUP} IN (0, {})", GROUP - 1),
        );
        check(&what("whole row groups deleted"), connection);
        // which changes rows where they are, beside others that go
        rows(
            connection,
            &format!(
                "MERGE INTO t USING (SELECT x * 1009 AS i FROM range(70) r(x)) u ON t.i = u.i \
                 WHEN MATCHED AND t.i % 2 = {} THEN DELETE \
                 WHEN MATCHED THEN UPDATE SET n = {}, l = [-1], a = [-5, 5]",
                seed % 2,
                3 * GROUP + 18
            ),
        );
        check(&what("merged"), connection);
        rows(connection, "CHECKPOINT");
        check(&what("merged, after a checkpoint"), connection);
        rows(&mut other, "USE memory");
        drop(other);
        rows(connection, "USE memory");
        rows(connection, "DETACH f");
        rows(connection, &format!("ATTACH '{path}' AS f (ROW_GROUP_SIZE {GROUP})"));
        rows(connection, "USE f");
        check(&what("opened again"), connection);
    }
    let _ = std::fs::remove_dir_all(&directory);
}

#[test]
fn a_sample_draws_the_same_rows_as_of_a_copy() {
    let mut connection = Database::open_in_memory().unwrap().connect().unwrap();
    let directory = std::env::temp_dir().join(format!("pintail_deleted_sample_{}", std::process::id()));
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("t.db").display().to_string();
    rows(&mut connection, "SET max_vacuum_tasks = 0");
    rows(
        &mut connection,
        &format!("ATTACH '{path}' AS f (ROW_GROUP_SIZE {GROUP})"),
    );
    rows(&mut connection, "CREATE TABLE f.t AS SELECT i FROM range(80000) r(i)");
    rows(&mut connection, "CHECKPOINT f");
    rows(&mut connection, "DELETE FROM f.t WHERE i % 1000 = 3");
    rows(&mut connection, "CREATE TABLE copy AS SELECT i FROM f.t ORDER BY i");
    for sample in ["10% (system, 42)", "10% (bernoulli, 42)"] {
        let of = |table: &str| format!("SELECT count(*), sum(i) FROM (SELECT i FROM {table} TABLESAMPLE {sample})");
        let expected = rows(&mut connection, &of("copy"));
        assert_eq!(rows(&mut connection, &of("f.t")), expected, "{sample}");
    }
    let _ = std::fs::remove_dir_all(&directory);
}
