//! A SEMI, ANTI or MARK join on equalities sends each key of its build side once: the results are those of the same
//! questions asked without such a join, for keys that repeat (each thread sends a key once), for keys that hardly
//! repeat (it stops leaving rows out), with NULL keys, null-safe keys, and on one thread and on eight.

use pintaildb::{Connection, Database};

fn text(connection: &mut Connection, sql: &str) -> String {
    let result = connection.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let mut out = String::new();
    for row in 0..result.row_count() {
        for column in 0..result.column_count() {
            out.push_str(
                &result
                    .value(column, row)
                    .try_to_string()
                    .unwrap_or_else(|_| "NULL".into()),
            );
            out.push('\t');
        }
        out.push('\n');
    }
    out
}

fn same(connection: &mut Connection, joined: &str, reference: &str) {
    let (joined_rows, reference_rows) = (text(connection, joined), text(connection, reference));
    assert_eq!(joined_rows, reference_rows, "{joined}\nagainst\n{reference}");
}

#[test]
fn semi_anti_mark_with_distinct_build_keys() {
    let database = Database::open_in_memory().unwrap();
    let mut connection = database.connect().unwrap();
    // `few`: 300,000 rows of 4,000 keys (a, b), every 1,000th NULL; `many`: 300,000 rows of 150,000 keys
    text(
        &mut connection,
        "CREATE TABLE few AS SELECT CASE WHEN i % 1000 = 7 THEN NULL ELSE i % 400 END AS a, (i % 10)::BIGINT AS b \
         FROM range(300000) t(i)",
    );
    text(
        &mut connection,
        "CREATE TABLE many AS SELECT CASE WHEN i % 1000 = 7 THEN NULL ELSE i % 150000 END AS a, (i % 10)::BIGINT AS b \
         FROM range(300000) t(i)",
    );
    text(
        &mut connection,
        "CREATE TABLE probe AS SELECT CASE WHEN i % 97 = 0 THEN NULL ELSE (i * 7) % 160000 END AS a, \
         (i % 13)::BIGINT AS b FROM range(20000) t(i)",
    );
    // `partial`: 40,000 rows of 300 keys, with a NULL in one column or the other now and then
    text(
        &mut connection,
        "CREATE TABLE partial AS SELECT CASE WHEN i % 501 = 3 THEN NULL ELSE i % 30 END AS a, \
         CASE WHEN i % 499 = 5 THEN NULL ELSE i % 10 END AS b FROM range(40000) t(i)",
    );
    text(
        &mut connection,
        "CREATE TABLE small AS SELECT CASE WHEN i % 17 = 0 THEN NULL ELSE i % 40 END AS a, \
         CASE WHEN i % 19 = 0 THEN NULL ELSE i % 12 END AS b FROM range(300) t(i)",
    );
    for threads in [1, 8] {
        text(&mut connection, &format!("SET threads = {threads}"));
        // a MARK join of two columns: NULL where no row matches but one compares as unknown in every column
        same(
            &mut connection,
            "SELECT m, count(*), sum(a), sum(b) FROM \
             (SELECT a, b, (a, b) IN (SELECT a, b FROM partial) AS m FROM small) GROUP BY m ORDER BY m",
            "SELECT m, count(*), sum(a), sum(b) FROM (SELECT a, b, CASE \
             WHEN EXISTS (SELECT 1 FROM partial r WHERE r.a = p.a AND r.b = p.b) THEN true \
             WHEN EXISTS (SELECT 1 FROM partial r WHERE (r.a IS NULL OR p.a IS NULL OR r.a = p.a) \
             AND (r.b IS NULL OR p.b IS NULL OR r.b = p.b)) THEN NULL ELSE false END AS m FROM small p) \
             GROUP BY m ORDER BY m",
        );
        for build in ["few", "many"] {
            // SEMI and ANTI against counting the matches
            let count = format!("(SELECT count(*) FROM {build} r WHERE r.a = p.a AND r.b = p.b)");
            same(
                &mut connection,
                &format!(
                    "SELECT count(*), sum(a), sum(b) FROM probe p \
                     WHERE EXISTS (SELECT 1 FROM {build} r WHERE r.a = p.a AND r.b = p.b)"
                ),
                &format!("SELECT count(*), sum(a), sum(b) FROM probe p WHERE {count} > 0"),
            );
            same(
                &mut connection,
                &format!(
                    "SELECT count(*), sum(a), sum(b) FROM probe p \
                     WHERE NOT EXISTS (SELECT 1 FROM {build} r WHERE r.a = p.a AND r.b = p.b)"
                ),
                &format!("SELECT count(*), sum(a), sum(b) FROM probe p WHERE {count} = 0"),
            );
            // MARK: IN gives NULL for a key without a match where the build side has a NULL
            let nulls = format!("(SELECT count(*) FROM {build} r WHERE r.a IS NULL)");
            same(
                &mut connection,
                &format!(
                    "SELECT m, count(*) FROM (SELECT a IN (SELECT a FROM {build}) AS m FROM probe) GROUP BY m ORDER BY m"
                ),
                &format!(
                    "SELECT m, count(*) FROM (SELECT CASE \
                     WHEN (SELECT count(*) FROM {build} r WHERE r.a = p.a) > 0 THEN true \
                     WHEN p.a IS NULL OR {nulls} > 0 THEN NULL ELSE false END AS m FROM probe p) \
                     GROUP BY m ORDER BY m"
                ),
            );
            // INTERSECT and EXCEPT, whose keys are null-safe, against grouping both sides
            same(
                &mut connection,
                &format!(
                    "SELECT count(*), count(a), sum(a), sum(b) FROM (SELECT a, b FROM probe INTERSECT SELECT a, b FROM {build})"
                ),
                &format!(
                    "SELECT count(*), count(a), sum(a), sum(b) FROM (SELECT a, b FROM \
                     (SELECT a, b, 1 AS side FROM probe UNION ALL SELECT a, b, 2 FROM {build}) \
                     GROUP BY a, b HAVING min(side) = 1 AND max(side) = 2)"
                ),
            );
            same(
                &mut connection,
                &format!(
                    "SELECT count(*), count(a), sum(a), sum(b) FROM (SELECT a, b FROM probe EXCEPT SELECT a, b FROM {build})"
                ),
                &format!(
                    "SELECT count(*), count(a), sum(a), sum(b) FROM (SELECT a, b FROM \
                     (SELECT a, b, 1 AS side FROM probe UNION ALL SELECT a, b, 2 FROM {build}) \
                     GROUP BY a, b HAVING max(side) = 1)"
                ),
            );
        }
    }
}
