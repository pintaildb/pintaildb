//! `count(t.*)` counts the rows of `t`, also those whose columns are all NULL, but not the ones that an outer or positional
//! join made up.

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

/// `a` has 1 to 4; `b` has a row for 1, one of NULLs for 2 and two for 4, of which one has a NULL.
const A: &str = "(VALUES (1), (2), (3), (4)) a(i)";
const B: &str = "(VALUES (1, 10), (2, NULL), (4, 40), (4, NULL)) b(i, x)";
/// A relation whose rows are all NULL.
const N: &str = "(SELECT NULL::INTEGER AS x FROM range(2)) n";

fn check(connection: &mut Connection, cases: &[(String, &[&str])]) {
    for optimizer in [true, false] {
        for threads in [1, 8] {
            connection
                .query(&format!("SET enable_optimizer = {optimizer}"))
                .unwrap();
            connection.query(&format!("SET threads = {threads}")).unwrap();
            for (sql, expected) in cases {
                assert_eq!(
                    rows(connection, sql),
                    *expected,
                    "{sql} (optimizer {optimizer}, {threads} threads)"
                );
            }
        }
    }
}

#[test]
fn rows_of_nulls_count_when_they_match() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE a AS SELECT i::INTEGER AS i FROM range(1, 5) t(i)",
        "CREATE TABLE shadow(rowid INTEGER)",
        "INSERT INTO shadow VALUES (NULL), (NULL)",
        "CREATE MACRO rows_of_n() AS count(n.*)",
        "CREATE MACRO twice() AS 2 * rows_of_n()",
    ] {
        connection.query(sql).unwrap();
    }
    let n = N;
    let cases: Vec<(String, &[&str])> = vec![
        (
            format!("SELECT count(n.*), count(n.x), count(*) FROM {A} LEFT JOIN {n} ON a.i = 2"),
            &["2|0|5"],
        ),
        (
            format!("SELECT count(n.*), count(a.*), count(*) FROM {n} RIGHT JOIN {A} ON a.i = 2"),
            &["2|5|5"],
        ),
        (
            format!("SELECT count(n.*), count(a.*), count(*) FROM {n} FULL JOIN {A} ON a.i > 9"),
            &["2|4|6"],
        ),
        (
            format!("SELECT count(b.*), count(b.x), count(*) FROM {A} LEFT JOIN {B} ON a.i = b.i"),
            &["4|2|5"],
        ),
        // USING and NATURAL
        (
            format!("SELECT count(b.*), count(a.*), count(*) FROM {A} FULL JOIN {B} USING (i)"),
            &["4|5|5"],
        ),
        (
            format!("SELECT count(b.*), count(*) FROM {A} NATURAL LEFT JOIN {B}"),
            &["4|5"],
        ),
        // a table with a column that hides its row id, a table function, a CTE
        (
            "SELECT count(shadow.*), count(shadow.rowid) FROM a LEFT JOIN shadow ON a.i = 2".into(),
            &["2|0"],
        ),
        (
            "SELECT count(r.*), count(*) FROM a LEFT JOIN range(2) r(x) ON a.i = 2".into(),
            &["2|5"],
        ),
        (
            "WITH n AS MATERIALIZED (SELECT NULL::INTEGER AS x FROM range(2)) \
          SELECT count(n.*), count(m.*), count(*) FROM a LEFT JOIN n ON a.i = 2 LEFT JOIN n m ON a.i = 1"
                .into(),
            &["2|2|6"],
        ),
        (
            "WITH n AS NOT MATERIALIZED (SELECT NULL::INTEGER AS x FROM range(2)) \
          SELECT count(n.*), count(m.*), count(*) FROM a LEFT JOIN n ON a.i = 2 LEFT JOIN n m ON a.i = 1"
                .into(),
            &["2|2|6"],
        ),
        // two outer joins, nested on either side
        (
            format!(
                "SELECT count(b.*), count(n.*), count(*) FROM ({A} LEFT JOIN {B} ON a.i = b.i) LEFT JOIN {n} ON b.x = 10"
            ),
            &["5|2|6"],
        ),
        (
            format!(
                "SELECT count(b.*), count(n.*), count(*) FROM {A} LEFT JOIN ({B} LEFT JOIN {n} ON b.x = 10) ON a.i = b.i"
            ),
            &["5|2|6"],
        ),
        (
            format!(
                "SELECT count(a.*), count(b.*), count(n.*) FROM ({A} FULL JOIN {B} ON a.i = b.x) FULL JOIN {n} ON false"
            ),
            &["4|4|2"],
        ),
        // an inner join within the side that is filled up
        (
            format!(
                "SELECT count(b.*), count(n.*), count(*) FROM {A} LEFT JOIN ({B} JOIN {n} ON b.i = 2) ON a.i = b.i"
            ),
            &["2|2|5"],
        ),
        // a self join, and a filter that leaves only rows with a match
        (
            format!("WITH b AS (SELECT * FROM {B}) SELECT count(l.*), count(r.*) FROM b l LEFT JOIN b r ON l.x = r.x"),
            &["4|2"],
        ),
        (
            format!("SELECT count(b.*), count(*) FROM {A} LEFT JOIN {B} ON a.i = b.i WHERE b.i > 1"),
            &["3|3"],
        ),
        (
            format!(
                "SELECT count(n.*) FILTER (WHERE a.i < 3), count(n.*) FILTER (WHERE a.i > 2) FROM {A} LEFT JOIN {n} ON a.i = 2"
            ),
            &["2|0"],
        ),
        (
            format!("SELECT a.i, count(n.*) FROM {A} LEFT JOIN {n} ON a.i = 2 GROUP BY a.i ORDER BY count(n.*), a.i"),
            &["1|0", "3|0", "4|0", "2|2"],
        ),
        (
            format!("SELECT a.i FROM {A} LEFT JOIN {n} ON a.i = 2 GROUP BY a.i HAVING count(n.*) = 2"),
            &["2"],
        ),
        (
            format!(
                "SELECT a.i, count(n.*) OVER (PARTITION BY a.i) FROM {A} LEFT JOIN {n} ON a.i = 2 WHERE a.i < 3 ORDER BY 1"
            ),
            &["1|0", "2|2", "2|2"],
        ),
        (
            format!(
                "SELECT a.i FROM {A} LEFT JOIN {n} ON a.i = 2 QUALIFY count(n.*) OVER (PARTITION BY a.i) = 0 ORDER BY 1"
            ),
            &["1", "3", "4"],
        ),
        // a positional join fills up the shorter side
        (
            format!("SELECT count(n.*), count(a.*), count(*) FROM {A} POSITIONAL JOIN {n}"),
            &["2|4|4"],
        ),
        (
            format!("SELECT count(n.*), count(a.*), count(*) FROM {n} POSITIONAL JOIN {A}"),
            &["2|4|4"],
        ),
        // the count is in a macro
        (
            format!("SELECT rows_of_n(), twice(), count(*) FROM {A} LEFT JOIN {n} ON a.i = 2"),
            &["2|4|5"],
        ),
        // no join to make up rows
        (format!("SELECT count(n.*), count(*) FROM {n}"), &["2|2"]),
        (
            format!("SELECT count(n.*), count(*) FROM {A} JOIN {n} ON a.i = 2"),
            &["2|2"],
        ),
    ];
    check(&mut connection, &cases);
}

#[test]
fn the_operators_of_a_subquery_do_not_see_the_mark() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let count =
        |subquery: &str| format!("SELECT count(s.*), count(*) FROM range(3) a(i) LEFT JOIN ({subquery}) s ON a.i = 1");
    let nulls = "SELECT NULL::INTEGER AS x, j AS y FROM range(3) t(j)";
    let cases: Vec<(String, &[&str])> = vec![
        (count("SELECT DISTINCT NULL::INTEGER AS x FROM range(3)"), &["1|3"]),
        (count(&format!("SELECT DISTINCT ON (x) x FROM ({nulls})")), &["1|3"]),
        (
            count("SELECT NULL::INTEGER AS x FROM range(3) UNION SELECT NULL"),
            &["1|3"],
        ),
        (
            count("SELECT NULL::INTEGER AS x FROM range(3) UNION ALL SELECT NULL"),
            &["4|6"],
        ),
        (
            count("SELECT NULL::INTEGER AS x FROM range(3) INTERSECT ALL SELECT NULL"),
            &["1|3"],
        ),
        (count(&format!("SELECT x FROM ({nulls}) ORDER BY y")), &["3|5"]),
        (count(&format!("SELECT x FROM ({nulls}) ORDER BY y LIMIT 2")), &["2|4"]),
        (count(&format!("SELECT x FROM ({nulls}) LIMIT 1 OFFSET 1")), &["1|3"]),
        (count("SELECT max(NULL::INTEGER) AS x FROM range(3)"), &["1|3"]),
        (count("SELECT NULL::INTEGER AS x, unnest([1, 2]) AS y"), &["2|4"]),
        (count("VALUES (NULL::INTEGER), (NULL)"), &["2|4"]),
        (
            count("FROM (SELECT 1) l(k) LEFT JOIN (SELECT NULL AS z) r ON true SELECT z"),
            &["1|3"],
        ),
    ];
    check(&mut connection, &cases);
}

#[test]
fn dependent_joins_keep_the_mark() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    let cases: Vec<(String, &[&str])> = vec![
        (format!("SELECT o.i, (SELECT count(n.*) FROM (VALUES (1), (2)) k(j) LEFT JOIN {N} ON k.j = o.i) \
                  FROM (VALUES (1), (2), (3)) o(i) ORDER BY 1"),
         &["1|2", "2|2", "3|0"]),
        ("SELECT o.i, (SELECT count(n.*) FROM (VALUES (1), (2)) k(j) \
          LEFT JOIN (SELECT nullif(o.i, o.i) AS x FROM range(o.i)) n ON k.j = 1) FROM (VALUES (0), (1), (2)) o(i) ORDER BY 1".into(),
         &["0|0", "1|1", "2|2"]),
        (format!("SELECT count(n.*), count(*) FROM {A} LEFT JOIN LATERAL (SELECT NULL::INTEGER AS x WHERE a.i > 2) n ON true"),
         &["2|4"]),
        (format!("SELECT a.i, count(n.*) FROM {A} LEFT JOIN LATERAL (SELECT NULL::INTEGER AS x FROM range(a.i) WHERE a.i > 2) n \
                  ON true GROUP BY a.i ORDER BY 1"),
         &["1|0", "2|0", "3|3", "4|4"]),
        // a LATERAL join that reads the marked relation
        (format!("SELECT count(b.*), count(l.y), count(*) FROM {A} LEFT JOIN {B} ON a.i = b.i, LATERAL (SELECT b.x AS y) l"),
         &["4|2|5"]),
    ];
    check(&mut connection, &cases);
}

#[test]
fn a_group_counts_when_it_has_a_row_of_the_struct() {
    let db = Database::open_in_memory().unwrap();
    let mut connection = db.connect().unwrap();
    for sql in [
        "CREATE TABLE l AS SELECT * FROM (VALUES (1), (2), (3)) t(id)",
        "CREATE TABLE r AS SELECT * FROM (VALUES (1, {'x': 1}), (2, NULL)) t(id, st)",
    ] {
        connection.query(sql).unwrap();
    }
    let mut cases: Vec<(String, &[&str])> = Vec::new();
    for r in ["r", "(SELECT * FROM r) r"] {
        let from = format!("FROM l LEFT JOIN {r} ON l.id = r.id");
        cases.push((format!("SELECT count(st.*), count(st) {from}"), &["2|1"]));
        cases.push((
            format!("SELECT DISTINCT count(st.*) OVER () {from} GROUP BY l.id"),
            &["2"],
        ));
        cases.push((
            format!("SELECT DISTINCT count(st.*) OVER () {from} GROUP BY l.id, st"),
            &["2"],
        ));
        cases.push((
            format!("SELECT DISTINCT count(st.*) OVER () {from} GROUP BY st"),
            &["2"],
        ));
        cases.push((
            format!("SELECT l.id, count(st.*) OVER (PARTITION BY l.id) {from} GROUP BY l.id ORDER BY 1"),
            &["1|1", "2|1", "3|0"],
        ));
    }
    check(&mut connection, &cases);
}

#[test]
fn the_mark_stays_hidden() {
    let file = std::env::temp_dir().join(format!("pintaildb_count_of_outer_joins_{}.db", std::process::id()));
    let _ = std::fs::remove_file(&file);
    let query = format!("SELECT count(n.*) AS c, count(*) AS d FROM {A} LEFT JOIN {N} ON a.i = 2");
    let text = {
        let db = Database::open(&file, false).unwrap();
        let mut connection = db.connect().unwrap();
        connection.query(&format!("CREATE VIEW v AS {query}")).unwrap();
        assert_eq!(rows(&mut connection, "FROM v"), ["2|5"]);
        rows(
            &mut connection,
            "SELECT sql FROM pintaildb_views() WHERE view_name = 'v'",
        )
    };
    assert!(text[0].contains("count(n.*)") && !text[0].contains('\u{1}'), "{text:?}");
    let db = Database::open(&file, false).unwrap();
    let mut connection = db.connect().unwrap();
    assert_eq!(rows(&mut connection, "FROM v"), ["2|5"]);
    let from = format!("FROM {A} LEFT JOIN {N} ON a.i = 2");
    // `*` beside the count
    let result = connection
        .query(&format!(
            "SELECT *, COLUMNS(*), n.*, count(n.*) OVER () AS c {from} WHERE a.i = 1"
        ))
        .unwrap();
    assert_eq!(result.column_count(), 6);
    let sql = format!("DESCRIBE SELECT *, count(n.*) OVER () {from}");
    let described = rows(&mut connection, &sql);
    assert_eq!(described.len(), 3, "{described:?}");
    assert!(described[2].starts_with("count(n.*) OVER ()|"), "{described:?}");
    for sql in [
        format!("SELECT count(n.*), missing {from}"),
        format!("SELECT count(n.*), n.missing {from}"),
        format!("SELECT count(n.*) OVER (), count(*) {from}"),
    ] {
        let error = connection.query(&sql).unwrap_err().to_string();
        assert!(!error.contains('\u{1}'), "{sql}: {error}");
    }
    // a query that writes such a name gets an error
    for relation in ["n", "missing", "99999"] {
        let sql = format!("SELECT count(n.*) OVER (), \"{relation}\".\"\u{1}*\" {from}");
        assert!(connection.query(&sql).is_err(), "{sql}");
    }
    let plan = rows(&mut connection, &format!("EXPLAIN SELECT count(n.*) {from}")).join("\n");
    assert!(!plan.contains('\u{1}'), "{plan}");
    // without such a count, or without a join that makes up rows, nothing is added
    for sql in [
        format!("EXPLAIN SELECT count(n.x), count(*) {from}"),
        format!("EXPLAIN SELECT count(n.*) FROM {A} JOIN {N} ON a.i = 2"),
    ] {
        let plan = rows(&mut connection, &sql).join("\n");
        assert!(!plan.contains("true"), "{plan}");
    }
    drop(connection);
    drop(db);
    std::fs::remove_file(&file).unwrap();
}
